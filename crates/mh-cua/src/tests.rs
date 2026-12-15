use super::*;
use mh_core::json::Json;
use std::sync::atomic::AtomicBool;

const MOCK: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mock-cua-driver");

#[test]
fn settings() {
    for s in ["off", "none", ""] {
        assert!(is_off(s) && resolve(s).is_none() && driver(s).is_none());
    }
    assert_eq!(resolve("/x/cua-driver"), Some(PathBuf::from("/x/cua-driver")));
    let c = candidates();
    assert!(c.iter().all(|p| p.file_name().map(|n| n == EXE).unwrap_or(false)));
    if cfg!(target_os = "macos") {
        assert_eq!(c[0], PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver"));
    }
    assert_eq!(bundle_of(Path::new("/A/CuaDriver.app/Contents/MacOS/cua-driver")), Some(PathBuf::from("/A/CuaDriver.app")));
    assert_eq!(bundle_of(Path::new("/usr/local/bin/cua-driver")), None);
    match spec(Path::new("/x/cua-driver")) {
        Spec::Stdio { command, args, env } => {
            assert_eq!((command.as_str(), args), ("/x/cua-driver", vec!["mcp".to_string()]));
            assert_eq!(env, vec![("CUA_DRIVER_RS_TELEMETRY_ENABLED".to_string(), "false".to_string()), ("CUA_DRIVER_RS_UPDATE_CHECK".to_string(), "false".to_string())]);
        }
        s => panic!("{:?}", s),
    }
}

/// The driver registered as a host server: every `mh_mcp::session` has it, under `cua-driver-mcp`,
/// its tools callable; a configured server may not take its name.
#[test]
fn host_server_in_every_session() {
    register(MOCK);
    let s = mh_mcp::session("off", None, Vec::new());
    assert_eq!(s.list.len(), 1);
    let m = &s.list[0];
    assert_eq!(m.name, "cua-driver-mcp");
    // QUIET_ENV reached the driver process (the mock echoes it in its instructions)
    assert!(m.instructions.contains(r#""CUA_DRIVER_RS_TELEMETRY_ENABLED": "false", "CUA_DRIVER_RS_UPDATE_CHECK": "false""#), "{}", m.instructions);
    let names: Vec<String> = s.defs().into_iter().map(|d| d.name).collect();
    for t in ["mcp__cua-driver-mcp__get_screen_size", "mcp__cua-driver-mcp__click", "mcp__cua-driver-mcp__get_desktop_state", "read_mcp_resource"] {
        assert!(names.iter().any(|n| n == t), "{} in {:?}", t, names);
    }
    let (srv, raw) = s.tool("mcp__cua-driver-mcp__click").unwrap();
    assert_eq!(raw, "click");
    let no = AtomicBool::new(false);
    let r = srv.call(raw, Json::parse(r#"{"pid":42,"x":10,"y":20}"#).unwrap(), &no).unwrap();
    assert!(!r.is_error && r.text == "clicked pid 42 at (10, 20)", "{}", r.text);
    let r = srv.call_raw("get_screen_size", Json::obj(), &no).unwrap();
    assert_eq!(r.get("content").and_then(|c| c.as_arr()).map(|a| a.len()), Some(1));
    // a second session shares the one connection
    let s2 = mh_mcp::session("off", None, Vec::new());
    assert!(Arc::ptr_eq(&s.list[0], &s2.list[0]));
    // the name is reserved for the driver
    let dir = std::env::temp_dir().join(format!("mh-cua-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("mcp.json");
    std::fs::write(&conf, r#"{"mcpServers":{"cua-driver-mcp":{"command":"x"}}}"#).unwrap();
    let s3 = mh_mcp::session(conf.to_str().unwrap(), None, Vec::new());
    assert_eq!(s3.list.len(), 1);
    assert!(s3.failed.iter().any(|(_, e)| e.contains("cua-driver-mcp")), "{:?}", s3.failed);
    let _ = std::fs::remove_dir_all(&dir);
}
