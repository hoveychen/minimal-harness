//! dsh 0.2.1's tool set: the declared list (names, descriptions and schemas verbatim, assets/tools.json),
//! the dispatch and the parallel-safe set. The implementations live in `mh-tools`; the harness-only
//! tools (subagents, plan mode, goals, skills) and MCP are wired in here.

pub use mh_tools::{bash, check_args, fs, image, jobs, output, realpath, search, web, Output};
use mh_core::json::Json;
use mh_core::msg::ToolDef;
use mh_core::provider::Provider;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const TOOLS_JSON: &str = include_str!("../assets/tools.json");
pub fn defs() -> Vec<ToolDef> {
    let j = Json::parse(TOOLS_JSON).expect("embedded tools.json");
    let mut v: Vec<ToolDef> = j
        .as_arr()
        .unwrap()
        .iter()
        .map(|t| ToolDef { name: t.str("name").unwrap().to_string(), description: t.str("description").unwrap().to_string(), schema: t.get("input_schema").unwrap().clone() })
        .collect();
    if bash::NAME == "pwsh" {
        // Windows: dsh's pwsh tool in place of bash, the list still sorted by name
        for t in v.iter_mut() {
            if t.name == "bash" {
                *t = bash::pwsh_def(t);
            }
        }
        v.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    }
    v
}

/// The tool context of one dsh agent: the shared one (`mh_tools::Ctx`: directories, jobs, todos,
/// web) plus the dsh-only state its tools reach.
pub struct Ctx {
    pub base: mh_tools::Ctx,
    /// The model provider (subagents talk to the same one; web_search uses its search).
    pub llm: Arc<dyn Provider>,
    /// The conversation's MCP servers.
    pub mcp: Arc<mh_mcp::Servers>,
    /// This agent's place in its delegation tree (subagent tools).
    pub sub: Option<Arc<crate::subagent::Link>>,
    pub goal: Arc<Mutex<crate::goal::State>>,
    pub plan: Arc<crate::plan::Plan>,
}

impl std::ops::Deref for Ctx {
    type Target = mh_tools::Ctx;
    fn deref(&self) -> &mh_tools::Ctx {
        &self.base
    }
}

impl std::ops::DerefMut for Ctx {
    fn deref_mut(&mut self) -> &mut mh_tools::Ctx {
        &mut self.base
    }
}

impl Ctx {
    pub fn new(workdir: PathBuf, proxy: Option<String>, session_id: &str) -> Ctx {
        Ctx::with_llm(workdir, proxy, session_id, Arc::new(NoProvider))
    }

    pub fn with_llm(workdir: PathBuf, proxy: Option<String>, session_id: &str, llm: Arc<dyn Provider>) -> Ctx {
        Ctx { base: mh_tools::Ctx::new(workdir, proxy, session_id), llm, mcp: mh_mcp::Servers::none(), sub: None, goal: Default::default(), plan: Default::default() }
    }
}

/// A provider that is not there (tool tests): every request fails.
pub struct NoProvider;

impl Provider for NoProvider {
    fn model(&self) -> &str {
        ""
    }
    fn stream(&self, _: &mh_core::provider::Req, _: &mut dyn FnMut(mh_core::provider::Ev)) -> Result<mh_core::msg::Reply, String> {
        Err("no provider".into())
    }
}

fn err(m: String) -> Output {
    mh_tools::err(m)
}

pub enum Hook<'a> {
    Todos(&'a Json),
    /// exit_plan_mode opened a review of this plan.
    PlanReview(&'a str),
}

pub fn run(ctx: &Ctx, defs: &[ToolDef], name: &str, raw_args: &str, abort: &AtomicBool, hook: &mut dyn FnMut(Hook)) -> Output {
    if let (Some((m, raw)), true) = (ctx.mcp.tool(name), defs.iter().any(|d| d.name == name)) {
        // MCP servers validate their own arguments; their schemas use more JSON Schema than ours does.
        let args = Json::parse(raw_args).unwrap_or(Json::Str(raw_args.to_string()));
        if !args.is_obj() {
            return err("invalid arguments: \"arguments\" must be an object".into());
        }
        return match m.call(raw, args, abort) {
            Ok(r) if r.is_error => err(r.text),
            Ok(r) if r.parts.is_empty() => Output { text: mh_tools::spill_policy(ctx, name, r.text), is_error: false, parts: Vec::new() },
            Ok(r) => Output { text: r.text, is_error: false, parts: r.parts },
            Err(e) => err(e),
        };
    }
    let args = match check_args(defs, name, raw_args) {
        Ok(a) => a,
        Err(o) => return o,
    };
    if mh_mcp::RESOURCE_TOOLS.contains(&name) && !ctx.mcp.list.is_empty() {
        return match ctx.mcp.resource(name, &args, abort) {
            Ok(t) => Output { text: mh_tools::spill_policy(ctx, name, t), is_error: false, parts: Vec::new() },
            Err(e) => err(e),
        };
    }
    let r = match name {
        "bash" | "pwsh" if name == bash::NAME => bash::run(ctx, &args, abort),
        "read" => fs::read(ctx, &args),
        "write" => fs::write(ctx, &args),
        "edit" => fs::edit(ctx, &args),
        "glob" => search::glob(ctx, &args),
        "grep" => search::grep(ctx, &args),
        "web_fetch" => web::fetch(ctx, &args),
        "job_output" => jobs::job_output(ctx, &args, abort),
        "job_list" => jobs::job_list(ctx),
        "job_kill" => jobs::job_kill(ctx, &args),
        "todo_write" => mh_tools::todo_write(ctx, &args, &mut |t| hook(Hook::Todos(t))),
        "send_message" => crate::subagent::send_message(ctx, &args),
        "interrupt_agent" => crate::subagent::interrupt_agent(ctx, &args),
        "list_agents" => crate::subagent::list_agents(ctx, &args),
        "skill" => crate::skill::tool(&ctx.cwd(), args.str("name").unwrap_or("")),
        "read_image" => {
            return match image::read_image(ctx, &args) {
                Ok((text, parts)) => Output { text, is_error: false, parts },
                Err(e) => err(e),
            }
        }
        "web_search" => web::search(ctx, &args, abort),
        "working_directory" => mh_tools::working_directory(ctx, &args),
        "get_goal" | "create_goal" | "update_goal" => {
            let r = crate::goal::tool(&mut ctx.goal.lock().unwrap(), name, &args);
            r.map(|(text, wrap)| {
                if let Some(w) = wrap {
                    // dsh deferContext: a user message right after this step's tool results
                    ctx.jobs.push_message(vec![w]);
                }
                text
            })
        }
        "exit_plan_mode" => {
            let child = ctx.sub.as_ref().map(|l| l.parent.is_some()).unwrap_or(false);
            ctx.plan.exit_tool(args.str("plan").unwrap_or(""), child, abort, &mut |p| hook(Hook::PlanReview(p)))
        }
        _ => Err(format!("unknown tool \"{}\"", name)),
    };
    match r {
        Ok(text) => {
            let text = if name == "read" { text } else { mh_tools::spill_policy(ctx, name, text) };
            Output { text, is_error: false, parts: Vec::new() }
        }
        Err(e) => err(e),
    }
}

/// dsh `isConcurrencySafe`: calls that may run in a parallel pool (dsh's safe set: read,
/// read_image, web_fetch, web_search, subagent, subagent_fork).
pub fn concurrency_safe(name: &str) -> bool {
    matches!(name, "read" | "read_image" | "web_fetch" | "web_search" | "subagent" | "subagent_fork")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mh_tools::realpath;
    use std::path::Path;

    fn call(ctx: &Ctx, name: &str, args: &str) -> Output {
        run(ctx, &defs(), name, args, &AtomicBool::new(false), &mut |_| {})
    }

    #[test]
    fn working_directory_tool() {
        let base = std::env::temp_dir().join(format!("dongle-wd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub").join("deep")).unwrap();
        std::fs::write(base.join("sub").join("notes.txt"), "in sub\n").unwrap();
        let ws = realpath(&base);
        let sub = ws.join("sub");
        let q = |p: &Path| Json::Str(p.to_string_lossy().into_owned()).to_string();
        let ctx = Ctx::new(ws.clone(), None, "wd-test");

        // no cd: the current directory, absolute
        let o = call(&ctx, "working_directory", "{}");
        assert!(!o.is_error);
        assert_eq!(o.text, ws.to_string_lossy());
        assert!(ctx.jobs.take_notices().is_empty());

        // cd relative to the current directory; dsh's notice is queued
        let o = call(&ctx, "working_directory", r#"{"cd":"sub"}"#);
        assert_eq!((o.text.as_str(), o.is_error), (sub.to_string_lossy().as_ref(), false));
        assert_eq!(ctx.jobs.take_notices(), vec![vec![format!("The working directory changed from {} to {}.", q(&ws), q(&sub))]]);
        // relative paths follow it: resolve, read, bash
        assert_eq!(ctx.resolve("notes.txt"), sub.join("notes.txt"));
        assert_eq!(ctx.rel(&sub.join("notes.txt")), "notes.txt");
        let o = call(&ctx, "read", r#"{"file_path":"notes.txt"}"#);
        assert!(!o.is_error && o.text.contains("in sub"), "{}", o.text);
        let pwd = if cfg!(windows) { r#"{"command":"cd","description":"pwd"}"# } else { r#"{"command":"pwd -P","description":"pwd"}"# };
        let o = call(&ctx, "bash", pwd);
        assert!(o.text.contains(&*sub.to_string_lossy()), "{}", o.text);
        // the workspace itself does not move
        assert_eq!(ctx.workdir, ws);

        // the same directory again: no notice; "." and ".." work
        call(&ctx, "working_directory", r#"{"cd":"."}"#);
        assert!(ctx.jobs.take_notices().is_empty());
        assert_eq!(call(&ctx, "working_directory", r#"{"cd":"deep/.."}"#).text, sub.to_string_lossy());

        // errors (dsh's wording)
        let o = call(&ctx, "working_directory", r#"{"cd":"nope"}"#);
        assert!(o.is_error);
        assert!(o.text.contains(r#"working-directory: directory does not exist: "nope""#), "{}", o.text);
        assert!(call(&ctx, "working_directory", r#"{"cd":"notes.txt"}"#).is_error, "a file is not a directory");
        let o = call(&ctx, "working_directory", r#"{"cd":""}"#);
        assert!(o.is_error && o.text.contains("working-directory: cd must not be empty"), "{}", o.text);
        assert!(ctx.jobs.take_notices().is_empty());

        // the current directory disappears: back to the workspace, with dsh's notice
        let deep = sub.join("deep");
        call(&ctx, "working_directory", r#"{"cd":"deep"}"#);
        ctx.jobs.take_notices();
        std::fs::remove_dir_all(&deep).unwrap();
        assert_eq!(ctx.cwd(), ws);
        assert_eq!(ctx.jobs.take_notices(), vec![vec![format!("The working directory {} is unavailable. The working directory is now {}.", q(&deep), q(&ws))]]);
        // absolute cd
        let o = call(&ctx, "working_directory", &Json::obj().with("cd", sub.to_string_lossy().as_ref()).to_string());
        assert_eq!(o.text, sub.to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parallel_set() {
        for n in ["read", "read_image", "web_fetch", "web_search", "subagent", "subagent_fork"] {
            assert!(concurrency_safe(n), "{}", n);
        }
        assert!(!concurrency_safe("working_directory") && !concurrency_safe("bash"));
    }
}
