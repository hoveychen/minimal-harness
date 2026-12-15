//! Background-job tests through the dsh tool registry (moved from dongle-agent tools/jobs.rs).

use crate::tools::{defs, run, Ctx};
use mh_core::json::Json;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn ctx() -> Ctx {
        let d = std::env::temp_dir().join(format!("dongle-jobs-test-{:x}", mh_core::util::rand64()));
        std::fs::create_dir_all(&d).unwrap();
        Ctx::new(d, None, "test")
    }

    fn call(c: &Ctx, name: &str, args: Json) -> String {
        let o = run(c, &defs(), name, &args.to_string(), &AtomicBool::new(false), &mut |_| {});
        o.text
    }

    fn bash(cmd: &str) -> Json {
        Json::obj().with("description", "test").with("command", cmd)
    }

    fn job_id(text: &str) -> String {
        let i = text.find("bash-").unwrap();
        text[i..i + 21].to_string()
    }

    #[test]
    fn foreground_timeout_promotes_to_job() {
        let c = ctx();
        let r = call(&c, "bash", bash("echo start; sleep 1; echo done").with("timeoutMs", 300u64));
        let id = job_id(&r);
        assert_eq!(id.len(), 21);
        assert!(id[5..].chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(
            r,
            format!("start\n[still running after 300ms; moved to background job {}]\nThe command keeps running in the background. You will be notified when it finishes; read newer output with job_output, stop it with job_kill.", id)
        );
        let o = call(&c, "job_output", Json::obj().with("job_id", id.as_str()).with("wait", true));
        assert_eq!(o, "done\n[status: completed, exit code: 0]");
        assert!(!c.jobs.has_notices(), "an awaited settlement gives no notice");
        assert_eq!(call(&c, "job_list", Json::obj()), format!("{} [bash] completed — echo start; sleep 1; echo done", id));
    }

    #[test]
    fn background_job_notice_and_consuming_reads() {
        let c = ctx();
        let r = call(&c, "bash", bash("sleep 0.3; echo hi; echo oops >&2; exit 3").with("run_in_background", true));
        let id = job_id(&r);
        assert_eq!(r, format!("started background job {}", id));
        let job = c.jobs.get(&id).unwrap();
        job.wait_inner(Duration::from_secs(5), None, false);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            c.jobs.take_notices(),
            vec![vec![format!("background job {} (bash: sleep 0.3; echo hi; echo oops >&2; exit 3) finished [status: completed, exit code: 3]. Read its output with job_output.", id)]]
        );
        assert_eq!(call(&c, "job_output", Json::obj().with("job_id", id.as_str())), "hi\n[stderr]\noops\n[status: completed, exit code: 3]");
        assert_eq!(call(&c, "job_output", Json::obj().with("job_id", id.as_str())), "(no new output)\n[status: completed, exit code: 3]");
    }

    #[test]
    fn job_kill_and_errors() {
        let c = ctx();
        let id = job_id(&call(&c, "bash", bash("sleep 30").with("run_in_background", true)));
        assert_eq!(call(&c, "job_output", Json::obj().with("job_id", id.as_str())), "(no new output)\n[status: running]");
        assert_eq!(call(&c, "job_kill", Json::obj().with("job_id", id.as_str())), format!("requested cancellation of job {}", id));
        c.jobs.get(&id).unwrap().wait_inner(Duration::from_secs(5), None, false);
        assert_eq!(call(&c, "job_kill", Json::obj().with("job_id", id.as_str())), format!("job {} had already finished [status: killed, signal: SIGTERM]", id));
        assert!(!c.jobs.has_notices(), "a model kill gives no notice");
        assert_eq!(call(&c, "job_output", Json::obj().with("job_id", "nope")), "Error: unknown job nope");
        assert_eq!(call(&c, "job_output", Json::obj().with("job_id", "")), "Error: invalid job_id: expected a non-empty string, got \"\"");
    }

    #[test]
    fn fast_foreground_is_not_a_job() {
        let c = ctx();
        assert_eq!(call(&c, "bash", bash("echo ok")), "ok\n");
        assert_eq!(call(&c, "bash", bash("exit 2")), "(no output)\n[exit code: 2]");
        assert_eq!(call(&c, "job_list", Json::obj()), "(no background jobs)");
    }
