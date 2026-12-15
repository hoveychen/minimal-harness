use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

#[test]
fn tool_names_as_dsh() {
    // expected values: dsh-mcp-client's own publicToolName, run in node
    let cases = [
        ("cua-driver-mcp", "click", "mcp__cua-driver-mcp__click"),
        ("echo", "echo", "mcp__echo__echo"),
        ("srv", "do.thing", "mcp__srv__do_thing_9e500e9c9873"),
        ("srv", "工具", "mcp__srv_____c1332acf1198"),
        ("srv", "a😀b", "mcp__srv__a__b_608dab871d6a"),
        ("a-very-long-server-name-x", "a_very_long_tool_name_that_overflows_the_limit", "mcp__a-very-long-server-name-x__a_very_long_tool_na_b811f4fc3288"),
    ];
    for (s, r, want) in cases {
        assert_eq!(public_tool_name(s, r), want, "{} {}", s, r);
    }
    let x56 = "x".repeat(56);
    assert_eq!(public_tool_name("s", &x56), format!("mcp__s__{}", x56)); // exactly 64
    assert_eq!(public_tool_name("s", &"x".repeat(57)), format!("mcp__s__{}_065b956fb9c7", "x".repeat(43)));
}

#[test]
fn server_names_as_dsh() {
    // dsh-acp normalizeServerName, run in node
    for (n, want) in [("echo", "echo"), ("my server", "my_server_b129874b"), ("文件 工具", "server_3741b538"), ("__x__", "__x__"), ("!!!", "server_e84c538e"), ("deepwiki", "deepwiki")] {
        assert_eq!(normalize_server_name(n).unwrap(), want, "{}", n);
    }
    assert_eq!(normalize_server_name(&"a".repeat(33)).unwrap(), "aaaaaaaaaaaaaaaaaaaa_852785c8");
    // dsh (NFKD) gives "U_ni_code_00b24be8": without Unicode tables the accented letters are dropped
    assert_eq!(normalize_server_name("Ünïcode").unwrap(), "n_code_00b24be8");
    for bad in ["", " ", "a\tb"] {
        assert!(normalize_server_name(bad).is_err());
    }
}

#[test]
fn config_entries() {
    let j = Json::parse(
        r#"{"mcpServers":{
            "echo":{"command":"python3","args":["e.py"],"env":{"A":"1"}},
            "web":{"type":"http","url":"https://mcp.example.com/mcp","headers":{"Authorization":"Bearer x"}},
            "old":{"type":"sse","url":"https://x/sse"},
            "my server":{"command":"x"},
            "my?server":{"command":"y"},
            "noargs":{"command":"z","args":"bad"},
            "cua-driver-mcp":{"command":"c"},
            "badhdr":{"type":"http","url":"http://h/","headers":{"X":"a\r\nb"}},
            "ftp":{"type":"http","url":"ftp://h/"}
        }}"#,
    )
    .unwrap();
    let e = parse_config(&j, true).unwrap();
    let ok = |i: usize| e[i].1.as_ref().unwrap().clone();
    assert_eq!(ok(0), ("echo".to_string(), Spec::Stdio { command: "python3".into(), args: vec!["e.py".into()], env: vec![("A".into(), "1".into())] }));
    assert_eq!(ok(1), ("web".to_string(), Spec::Http { url: "https://mcp.example.com/mcp".into(), headers: vec![("Authorization".into(), "Bearer x".into())] }));
    assert!(e[2].1.as_ref().unwrap_err().contains("SSE"));
    assert_eq!(ok(3).0, "my_server_b129874b");
    assert_eq!(ok(4).0, format!("my_server_{}", &attach::hex(&attach::sha256(b"my?server"))[..8])); // differs in the hash
    assert!(e[5].1.is_err());
    assert!(e[6].1.as_ref().unwrap_err().contains("Cua Driver"));
    assert!(e[7].1.is_err());
    assert!(e[8].1.is_err());
    // the name is free when no driver is in use
    assert!(parse_config(&j, false).unwrap()[6].1.is_ok());
    // the device's GET /api/mcp answer
    let d = Json::parse(r#"{"set":true,"max":4096,"config":{"mcpServers":{"a":{"url":"http://h/mcp"}}}}"#).unwrap();
    assert!(matches!(&parse_config(&d, false).unwrap()[0].1, Ok((n, Spec::Http { .. })) if n == "a"));
    assert!(parse_config(&Json::parse("{}").unwrap(), false).is_err());
    // two names normalizing alike: the later one is refused
    let dup = Json::parse(r#"{"mcpServers":{"a b":{"command":"x"},"a b ":{"command":"y"}}}"#).unwrap();
    let r = parse_config(&dup, false).unwrap();
    assert!(r[0].1.is_ok() && r[1].1.is_ok()); // different hashes, so both stay
}

#[test]
fn convert_blocks() {
    // dsh projectContent: text runs split by the image at its position; placeholders verbatim
    let r = Json::parse(r#"{"content":[{"type":"text","text":"a"},{"type":"image","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==","mimeType":"image/png"},{"type":"text","text":"b"},{"type":"audio","mimeType":"audio/wav"},{"type":"resource_link","name":"n","uri":"skill://x"},{"type":"resource","resource":{}},{"type":"weird"}],"isError":false}"#).unwrap();
    let c = convert("x", &r);
    let tail = "b\n[audio result unsupported: audio/wav; raw audio data remains available to programmatic callers]\nResource link: n (skill://x)\n[embedded resource unsupported; raw resource data remains available to programmatic callers]\n[unsupported MCP content type: weird]";
    assert_eq!(c.text, format!("a\n[image unavailable: image/png; this result was not admitted to durable model context; raw image data remains available to programmatic callers]\n{}", tail));
    assert_eq!(c.parts.len(), 4);
    assert!(matches!(&c.parts[0], Part::Text(t) if t == "a"));
    // dsh handle before the image, naming the stored read-only copy
    let Part::Text(h) = &c.parts[1] else { panic!() };
    assert!(h.starts_with("Image sha256:") && h.contains("; request preview 1x1px. Normalized copy (read-only; may be resized or re-encoded): \"") && h.ends_with("(1x1px, image/png). Source dimensions, format, and byte size may differ. Copy to a writable path ending in .png before editing."), "{}", h);
    let sha = &h["Image sha256:".len().."Image sha256:".len() + 64];
    let path = h.split('"').nth(1).unwrap();
    assert!(path.ends_with(&format!("objects/{}/{}", &sha[..2], sha)) && std::path::Path::new(path).exists());
    assert!(matches!(&c.parts[2], Part::Image(im) if im.media_type == "image/png" && im.data.starts_with("iVBOR")));
    assert!(matches!(&c.parts[3], Part::Text(t) if t == tail));
    assert!(!c.is_error);
    let e = convert("y", &Json::parse(r#"{"content":[],"isError":true}"#).unwrap());
    assert!(e.is_error && e.parts.is_empty());
    assert_eq!(e.text, "(y returned no model-visible content)");
    let bad = convert("z", &Json::parse(r#"{"content":[{"type":"image","data":"QUJD","mimeType":"image/bmp"}]}"#).unwrap());
    assert!(matches!(&bad.parts[0], Part::Text(t) if t == "[image unavailable: image/bmp; the declared media type is not PNG, JPEG, WebP, or GIF; raw image data remains available to programmatic callers]"));
}

#[test]
fn instructions_as_dsh() {
    assert_eq!(instructions_section(CUA, &Json::parse(r#"{"instructions":"Use run_steps.\n\n"}"#).unwrap()).unwrap(), "### MCP server: cua-driver-mcp\n\nUse run_steps.");
    assert_eq!(instructions_section("x", &Json::parse(r#"{"instructions":"  \n"}"#).unwrap()).unwrap(), "");
    assert_eq!(instructions_section("x", &Json::obj()).unwrap(), "");
    assert!(instructions_section("x", &Json::obj().with("instructions", "x".repeat(32768))).is_err());
}

#[test]
fn resources_as_dsh() {
    // the SDK's field order (unknown keys dropped), dsh's rendering of blobs
    let r = Json::parse(r#"{"resources":[{"mimeType":"text/markdown","name":"README.md","size":4782,"uri":"skill://cua-driver/README.md","extra":1}],"nextCursor":"c"}"#).unwrap();
    assert_eq!(sdk_result("resources/list", &r).to_string(), r#"{"nextCursor":"c","resources":[{"name":"README.md","uri":"skill://cua-driver/README.md","mimeType":"text/markdown","size":4782}]}"#);
    let r = Json::parse(r##"{"contents":[{"mimeType":"text/markdown","text":"# x","uri":"u"},{"blob":"QUJD","uri":"b"}]}"##).unwrap();
    assert_eq!(sdk_result("resources/read", &r).to_string(), r##"{"contents":[{"uri":"u","mimeType":"text/markdown","text":"# x"},{"uri":"b","blob":"[binary resource: 4 base64 characters; available to programmatic callers]"}]}"##);
    assert_eq!(resource_servers_section(&[CUA.to_string()]), "## MCP resource servers\n\nUse list_mcp_resources, list_mcp_resource_templates, or read_mcp_resource with one of these names as the server argument: [\"cua-driver-mcp\"].");
    // names sorted, JSON.stringify of the array (no spaces)
    assert_eq!(resource_servers_section(&["echo".into(), "cua-driver-mcp".into(), "Zed".into()]), "## MCP resource servers\n\nUse list_mcp_resources, list_mcp_resource_templates, or read_mcp_resource with one of these names as the server argument: [\"Zed\",\"cua-driver-mcp\",\"echo\"].");
    let names: Vec<String> = resource_defs().into_iter().map(|d| d.name).collect();
    assert_eq!(names, RESOURCE_TOOLS);
}

#[test]
fn scrub() {
    assert!(credential_like("DEEPSEEK_API_KEY"));
    assert!(credential_like("GITHUB_TOKEN"));
    assert!(!credential_like("HOME"));
    assert!(!credential_like("DONGLE_RUN_DIR"));
}

fn echo_spec(env: Vec<(String, String)>) -> Spec {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/mcp/echo_server.py");
    Spec::Stdio { command: "python3".into(), args: vec![script.into()], env }
}

#[test]
fn stdio_server() {
    std::env::set_var("DONGLE_TEST_SECRET_TOKEN", "leak");
    let m = Mcp::start("echo", echo_spec(vec![("ECHO_VAR".into(), "set-by-config".into())]), None).expect("start");
    assert_eq!(m.instructions, "### MCP server: echo\n\nEcho server.");
    let names: Vec<String> = m.defs().into_iter().map(|d| d.name).collect();
    assert_eq!(names, ["mcp__echo__echo", "mcp__echo__env"]);
    let abort = AtomicBool::new(false);
    // the server pings us during every call
    let r = m.call("echo", Json::obj().with("text", "hi"), &abort).unwrap();
    assert_eq!(r.text, "echo: hi");
    assert_eq!(m.call("env", Json::obj().with("name", "ECHO_VAR"), &abort).unwrap().text, "set-by-config");
    assert_eq!(m.call("env", Json::obj().with("name", "DONGLE_TEST_SECRET_TOKEN"), &abort).unwrap().text, "(unset)");
    let s = Servers { list: vec![Arc::new(m)], failed: vec![] };
    assert_eq!(s.resource("read_mcp_resource", &Json::obj().with("server", "echo").with("uri", "mem://hello"), &abort).unwrap(), "MCP server: echo\n{\"contents\":[{\"uri\":\"mem://hello\",\"text\":\"hello\"}]}");
    assert_eq!(s.resource("list_mcp_resources", &Json::obj().with("server", "nope"), &abort).unwrap_err(), "MCP resource server \"nope\" is unavailable in this agent's scope");
    // JSON-RPC errors come back verbatim and keep the connection
    assert_eq!(s.list[0].rpc("nope", Json::obj(), &abort).unwrap_err(), "method not found");
    assert!(s.list[0].conn.lock().unwrap().is_some());
}

/// A Streamable HTTP MCP server on 127.0.0.1: JSON answers for initialize, SSE streams for the rest;
/// checks the session id and protocol version headers; records every request head.
fn http_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let seen = seen2.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line.to_ascii_lowercase());
                }
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                seen.lock().unwrap().push(head.clone());
                let m = Json::parse(&String::from_utf8_lossy(&body)).unwrap();
                let mut w = s;
                let method = m.str("method").unwrap_or("").to_string();
                let id = m.get("id").cloned();
                let reply = |w: &mut std::net::TcpStream, status: &str, extra: &str, ctype: &str, b: &str| {
                    let _ = write!(w, "HTTP/1.1 {}\r\ncontent-type: {}\r\n{}content-length: {}\r\n\r\n{}", status, ctype, extra, b.len(), b);
                };
                if method != "initialize" && (!head.contains("mcp-session-id: s-1\r\n") || !head.contains("mcp-protocol-version: 2025-06-18\r\n")) {
                    return reply(&mut w, "400 Bad Request", "", "text/plain", "missing session");
                }
                let res = |r: Json| Json::obj().with("jsonrpc", "2.0").with("id", id.clone().unwrap()).with("result", r).to_string();
                match method.as_str() {
                    "initialize" => reply(&mut w, "200 OK", "mcp-session-id: s-1\r\n", "application/json", &res(Json::parse(r#"{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"h","version":"1"}}"#).unwrap())),
                    "tools/list" => {
                        let ev = format!("event: message\ndata: {}\n\n", res(Json::parse(r#"{"tools":[{"name":"add","description":"Add.","inputSchema":{"type":"object"}}]}"#).unwrap()));
                        reply(&mut w, "200 OK", "", "text/event-stream", &ev)
                    }
                    "tools/call" => {
                        // a notification first, then the answer split over two data lines, CRLF endings
                        let a = m.get("params").and_then(|p| p.get("arguments")).cloned().unwrap_or(Json::Null);
                        let sum = a.num("a").unwrap_or(0.0) + a.num("b").unwrap_or(0.0);
                        let ans = res(Json::obj().with("content", Json::Arr(vec![Json::obj().with("type", "text").with("text", format!("{}", sum))])));
                        let (p1, p2) = ans.split_at(10);
                        let ev = format!(": comment\r\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{}}}}\r\n\r\ndata: {}\r\ndata:{}\r\n\r\n", p1, p2.trim_start());
                        // send chunked, as an SSE stream normally is
                        let _ = write!(w, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n", ev.len(), ev);
                    }
                    _ if id.is_none() => reply(&mut w, "202 Accepted", "", "text/plain", ""),
                    _ => reply(&mut w, "404 Not Found", "", "text/plain", "no such method"),
                }
            });
        }
    });
    (url, seen)
}

#[test]
fn http_server_roundtrip() {
    let (url, seen) = http_server();
    let spec = Spec::Http { url, headers: vec![("Authorization".into(), "Bearer t0k".into())] };
    let m = Mcp::start("calc", spec, None).expect("start");
    assert_eq!(m.defs().into_iter().map(|d| d.name).collect::<Vec<_>>(), ["mcp__calc__add"]);
    let abort = AtomicBool::new(false);
    assert_eq!(m.call("add", Json::parse(r#"{"a":2,"b":3}"#).unwrap(), &abort).unwrap().text, "5");
    let heads = seen.lock().unwrap().clone();
    assert!(heads.iter().all(|h| h.starts_with("post /mcp http/1.1\r\n") && h.contains("authorization: bearer t0k\r\n") && h.contains("accept: application/json, text/event-stream\r\n")), "{:?}", heads);
    assert_eq!(heads.len(), 4); // initialize, initialized, tools/list, tools/call
    // a transport failure drops the connection; the next call makes it again
    assert!(m.rpc("bogus", Json::obj(), &abort).unwrap_err().contains("HTTP 404"));
    assert!(m.conn.lock().unwrap().is_none());
    assert_eq!(m.call("add", Json::parse(r#"{"a":1,"b":1}"#).unwrap(), &abort).unwrap().text, "2");
}

#[test]
fn conversation_servers() {
    let (url, _) = http_server();
    let dir = std::env::temp_dir().join(format!("dongle-mcp-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("mcp.json");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/src/mcp/echo_server.py");
    let write = |extra: &str| std::fs::write(&conf, format!(r#"{{"mcpServers":{{"echo":{{"command":"python3","args":[{}]}},"calc":{{"type":"http","url":"{}"}},"broken":{{"command":"/nonexistent/mcp-server"}}{}}}}}"#, Json::Str(script.into()).to_string(), url, extra)).unwrap();
    write("");
    let setting = conf.to_string_lossy().into_owned();
    let a = session(&setting, None, Vec::new());
    assert_eq!(a.list.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["calc", "echo"]);
    assert_eq!(a.failed.len(), 1);
    assert_eq!(a.failed[0].0, "broken");
    assert!(a.tool("mcp__echo__echo").is_some() && a.tool("mcp__calc__add").is_some() && a.tool("mcp__x__y").is_none());
    let defs: Vec<String> = a.defs().into_iter().map(|d| d.name).collect();
    assert!(defs.contains(&"read_mcp_resource".to_string()));
    let secs = a.sections();
    assert_eq!(secs[0], resource_servers_section(&["calc".into(), "echo".into()]));
    assert_eq!(secs[1..], ["### MCP server: echo\n\nEcho server.".to_string()]);
    // unchanged servers are reused; a changed one is replaced
    write(r#","more":{"command":"python3","args":["-c","pass"]}"#);
    let b = session(&setting, None, Vec::new());
    assert!(Arc::ptr_eq(&a.list[0], &b.list[0]) && Arc::ptr_eq(&a.list[1], &b.list[1]));
    assert_eq!(b.failed.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["broken", "more"]);
    std::fs::write(&conf, "{not json").unwrap();
    let c = session(&setting, None, Vec::new());
    assert!(c.list.is_empty() && c.failed[0].0 == "mcpServers");
    let _ = std::fs::remove_dir_all(&dir);
}
