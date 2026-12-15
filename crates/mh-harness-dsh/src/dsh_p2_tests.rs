//! Verbatim checks of every model-facing text added for subagents, plan mode, goals and skills
//! against dsh 0.2.1-rc.2's real request bodies (ref/dsh-capture-p2, workspace path -> /WS).
//! The whole-request comparison per conversation is tools/compare_sessions.py.

use crate::agent::Agent;
use crate::config::Config;
use crate::json::Json;
use crate::llm::{Block, Msg, Stop};
use crate::{goal, plan, skill, subagent, tools};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

macro_rules! cap {
    ($p:literal) => {
        Json::parse(include_str!(concat!("../ref/dsh-capture-p2/", $p))).unwrap()
    };
}

fn msgs(b: &Json) -> &Vec<Json> {
    b.get("messages").unwrap().as_arr().unwrap()
}

/// Text blocks of message `i` (negative from the end).
fn texts(b: &Json, i: isize) -> Vec<String> {
    let m = msgs(b);
    let m = &m[if i < 0 { (m.len() as isize + i) as usize } else { i as usize }];
    m.get("content").unwrap().as_arr().unwrap().iter().filter(|c| c.str("type") == Some("text")).map(|c| c.str("text").unwrap().to_string()).collect()
}

/// Tool results of the last message: (text, is_error).
fn results(b: &Json) -> Vec<(String, bool)> {
    results_at(b, -1)
}

fn results_at(b: &Json, i: isize) -> Vec<(String, bool)> {
    let ms = msgs(b);
    let m = &ms[(ms.len() as isize + i) as usize];
    m.get("content")
        .unwrap()
        .as_arr()
        .unwrap()
        .iter()
        .filter(|c| c.str("type") == Some("tool_result"))
        .map(|c| (c.get("content").unwrap().as_arr().unwrap().iter().map(|x| x.str("text").unwrap_or("")).collect::<String>(), c.get("is_error") == Some(&Json::Bool(true))))
        .collect()
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> &'a str {
    let i = s.find(a).unwrap() + a.len();
    &s[i..i + s[i..].find(b).unwrap()]
}

fn agent(workdir: &str) -> Agent {
    let (mut cfg, _) = Config::load(&[]).unwrap();
    cfg.workdir = workdir.into();
    cfg.proxy = None;
    cfg.model = "deepseek-flash".into();
    // no MCP: the driver and the server pool are process-wide and would leak between tests
    Agent::with_mcp(cfg, "session-test", std::sync::Arc::new(crate::mcp::Servers::default()))
}

fn out(r: Result<String, String>) -> (String, bool) {
    let o = tools::output(r);
    (o.text, o.is_error)
}

/// dsh's runtime context minus the paragraphs dongle-agent never sends (no sandbox, no approvals).
fn without_policy(rc: &str) -> String {
    rc.split("\n\n").filter(|p| !p.starts_with("Current DSH file policy:") && !p.starts_with("Approval policy:") && !p.starts_with("Approval prompts are disabled") && !p.starts_with("You are a delegated subagent:")).collect::<Vec<_>>().join("\n\n")
}

#[test]
fn subagent_child_first_message() {
    for b in [cap!("sub/req04.json"), cap!("fork/req04.json")] {
        let t = texts(&b, 0);
        let parent = between(&t[1], "Your parent agent id is \"", "\"");
        assert_eq!(subagent::return_guidance(parent), t[1]);
        let mut a = agent("/WS");
        let tree = subagent::Tree::new();
        a.ctx.sub = Some(Arc::new(subagent::Link { id: "c".into(), depth: 1, tree: Arc::downgrade(&tree), inbox: a.ctx.jobs.clone(), parent: Some((parent.into(), Default::default())) }));
        assert_eq!(a.runtime_context(), without_policy(&t[2]));
    }
    // fork: the seed is the parent's completed turns, then [prompt, guidance, child context]
    let f = cap!("fork2/req06.json");
    let p = cap!("fork2/req05.json");
    assert_eq!(&msgs(&f)[..4], &msgs(&p)[..4]);
    assert_eq!(texts(&f, 4)[0], "FORK-2: double-check the line count.");
    let id = subagent::uuid4();
    assert!(id.len() == 36 && id.as_bytes()[14] == b'4' && b"89ab".contains(&id.as_bytes()[19]), "{}", id);
    let started = &results(&cap!("sub/req03.json"))[0].0;
    assert_eq!(started.len(), "started subagent ".len() + 36);
}

#[test]
fn subagent_settlements_and_controls() {
    for (b, closing) in [(cap!("sub/req06.json"), "The word is hello. "), (cap!("sub/req09.json"), "First line is alpha. "), (cap!("fork2/req07.json"), "Confirmed: two lines. ")] {
        let t = texts(&b, -1);
        let child = between(&t[0], "Background subagent ", " ");
        let ours = subagent::settlement_message(child, &[Msg::Assistant(vec![Block::Reasoning { text: "x".into(), sig: None }, Block::Text(closing.into())])], Some(Stop::End), &Ok(()));
        assert_eq!(ours, t);
    }
    let none = subagent::settlement_message("c", &[Msg::Assistant(vec![Block::ToolCall { id: "1".into(), name: "read".into(), args: "{}".into() }])], Some(Stop::ToolUse), &Ok(()));
    assert_eq!(none, ["Background subagent c finished and will do no further work unless you send it more.", "It left no closing message."]);
    assert_eq!(subagent::settlement_message("c", &[], None, &Err(crate::llm::ABORTED.into()))[0], "Background subagent c was stopped before it finished.");

    let b = cap!("fork/req06.json");
    let t = texts(&b, -1);
    let child = between(&t[0], "Agent ", " ");
    assert_eq!(subagent::agent_message(child, "interim: reviewing a.txt"), t[..2]);
    // the parent's tool results: list_agents (children, descendants), send_message and
    // interrupt_agent to an unknown id
    let r = results(&b);
    let parent = between(&r[1].0, "parent=", " ");
    assert_eq!(r[0].0, subagent::list_line(child, "running", None, "Review notes"));
    assert_eq!(r[1].0, subagent::list_line(child, "running", Some((parent, 1)), "Review notes"));
    let a = agent("/WS");
    let tree = subagent::Tree::new();
    let mut a2 = a;
    tree.attach_root(&mut a2);
    let ctx = &a2.ctx;
    assert_eq!(r[2], out(subagent::send_message(ctx, &Json::obj().with("agent_id", "nope").with("message", "x"))));
    assert_eq!(r[3], out(subagent::interrupt_agent(ctx, &Json::obj().with("agent_id", "nope"))));
    assert_eq!(out(subagent::list_agents(ctx, &Json::obj())).0, "(no subagents)");
    // a child's send_message to its parent: receipt, and the parent's inbox message
    let r = results(&cap!("fork/req05.json"));
    let pid = r[0].0.strip_prefix("message delivered to agent ").unwrap().to_string();
    let mut c = agent("/WS");
    let pinbox: Arc<tools::jobs::Jobs> = Default::default();
    c.ctx.sub = Some(Arc::new(subagent::Link { id: child.into(), depth: 1, tree: Arc::downgrade(&tree), inbox: c.ctx.jobs.clone(), parent: Some((pid.clone(), pinbox.clone())) }));
    assert_eq!(r[0], out(subagent::send_message(&c.ctx, &Json::obj().with("agent_id", pid.as_str()).with("message", "interim: reviewing a.txt"))));
    assert_eq!(pinbox.take_notices(), vec![subagent::agent_message(child, "interim: reviewing a.txt")]);
    // depth limit (a child cannot delegate again)
    let cfg = c.cfg.clone();
    assert_eq!(out(subagent::delegate(&c.ctx, &cfg, ("", &[]), false, &Json::obj().with("description", "d").with("prompt", "p"))), ("Error: subagent depth 2 exceeds maxDepth 1".into(), true));
}

fn captured_goal(b: &Json, i: usize) -> goal::Goal {
    let j = Json::parse(&results(b)[i].0).unwrap();
    let g = j.get("goal").unwrap();
    goal::Goal {
        id: g.str("id").unwrap().into(),
        revision: g.num("revision").unwrap() as u64,
        objective: g.str("objective").unwrap().into(),
        phase: "active",
        rounds_started: g.num("roundsStarted").unwrap() as u64,
        max_rounds: g.num("maxGoalRounds").unwrap() as u64,
        blocked: None,
        armed: true,
    }
}

#[test]
fn goal_texts() {
    let b = cap!("goal2/req03.json");
    let g = captured_goal(&b, 0);
    assert_eq!(goal::value(Some(&g)), results(&b)[0].0);
    // round 1 prompt, and in the round: get_goal plus a refused pause
    let mut st = goal::State { goal: Some(g.clone()), ..Default::default() };
    assert_eq!(st.next_round().unwrap(), texts(&cap!("goal2/req04.json"), -1)[0]);
    let b = cap!("goal2/req05.json");
    let r = results(&b);
    assert_eq!((goal::tool(&mut st, "get_goal", &Json::obj()).unwrap().0, false), r[0]);
    assert_eq!(out(goal::tool(&mut st, "update_goal", &Json::obj().with("goal_id", "nope").with("revision", 1u64).with("action", "pause")).map(|x| x.0)), r[1]);
    // round 2: complete -> result and the wrap-up queued after it
    st.next_round().unwrap();
    let b = cap!("goal2/req08.json");
    let (res, wrap) = goal::tool(&mut st, "update_goal", &Json::obj().with("goal_id", g.id.as_str()).with("revision", 1u64).with("action", "complete")).unwrap();
    assert_eq!(res, results(&b)[0].0);
    assert_eq!(wrap.unwrap(), texts(&b, -1)[0]);
}

/// dsh's system prompt minus the paragraph of the one tool dongle-agent does not ship (workflow).
fn without_absent_tools(s: &str) -> String {
    s.split("\n\n").filter(|p| !p.starts_with("Use the workflow tool ONLY")).collect::<Vec<_>>().join("\n\n")
}

#[test]
fn plan_texts() {
    let a = agent("/WS");
    let b = cap!("plan/req03.json");
    let top = without_absent_tools(b.str("system").unwrap());
    assert_eq!(a.system, top);
    assert_eq!(a.render_system(false), top);
    // entering between turns: the narration, the steered message, then the new full prompt as
    // an in-history system message
    assert_eq!(texts(&b, 2), [plan::NARRATE_ON, "PLAN-TASK: plan changing a.txt"]);
    let sys = msgs(&b).last().unwrap();
    assert_eq!(sys.str("role"), Some("system"));
    assert_eq!(without_absent_tools(&texts(&b, -1)[0]), a.render_system(true));
    assert!(a.render_system(true).contains("do not proceed with implementation.\n\n\nCheck the [exit code: N]"));
    // after approval the plain prompt comes back the same way
    let b6 = cap!("plan/req06.json");
    assert_eq!(without_absent_tools(&texts(&b6, -1)[0]), a.render_system(false));
    // review answers
    let p = Arc::new(plan::Plan::default());
    p.st.lock().unwrap().logged = true;
    p.answerer.store(true, std::sync::atomic::Ordering::SeqCst);
    let ask = |a: plan::Answer| {
        let p2 = p.clone();
        let h = std::thread::spawn(move || {
            while p2.reviewing().is_none() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            p2.answer(a);
        });
        let r = p.exit_tool("# Plan A\n\n1. x", false, &AtomicBool::new(false), &mut |_| {});
        h.join().unwrap();
        out(r)
    };
    assert_eq!(ask(plan::Answer::Keep("use gamma instead".into())), results(&cap!("plan/req05.json"))[0]);
    let approved = results_at(&b6, -2);
    assert_eq!(ask(plan::Answer::Approve), *approved.last().unwrap());
    assert_eq!(p.on_step(), None, "approval leaves plan mode without a narration");
    assert!(!p.active());
    assert_eq!(out(p.exit_tool("# x", false, &AtomicBool::new(false), &mut |_| {})).0, "Error: exit_plan_mode is only available in plan mode");
}

#[test]
fn skill_texts() {
    let d = std::env::temp_dir().join(format!("dongle-skill-test-{:x}", crate::agent::rand64()));
    let sk = d.join(".agents/skills/greet");
    std::fs::create_dir_all(&sk).unwrap();
    std::fs::create_dir_all(d.join(".git")).unwrap();
    std::fs::write(sk.join("SKILL.md"), include_str!("../ref/dsh-capture-p2/skill/SKILL.md")).unwrap();
    let ws = d.to_string_lossy().to_string();
    let fix = |s: &str| s.replace("/WS", &ws);
    let skills: Vec<_> = skill::discover(&d).into_iter().filter(|s| s.base.starts_with(&d)).collect();
    let b = cap!("skill/req01.json");
    assert_eq!(skill::catalog_message(&skill::catalog_entries(&skills), false), texts(&b, 0)[2]);
    let r = results(&cap!("skill/req03.json"));
    assert_eq!((fix(&r[0].0), r[0].1), out(skill::tool(&d, "greet")));
    assert_eq!(r[1], out(skill::tool(&d, "nope")));
    let t = texts(&cap!("skill-slash/req01.json"), 0);
    assert_eq!(fix(&t[3]), skill::skill_content(&skills[0]).unwrap());
    assert_eq!(skill::gestures(&[&t[0]]), ["greet"]);
}
