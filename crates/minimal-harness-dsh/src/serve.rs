//! `stdio` and `mcp`: the long-lived modes (crate `mh-headless`) on the dsh-like harness.

use crate::{Opts, HARNESS};
use mh_core::json::Json;
use mh_core::provider::Provider;
use mh_core::rpc::Out;
use mh_core::session::Factory;
use mh_headless::Host;
use std::sync::Arc;

pub fn run(mode: &str, o: Opts) {
    let llm: Arc<dyn Provider> = match crate::provider(&o) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("minimal-harness-dsh: {}", e);
            std::process::exit(2);
        }
    };
    let info = Json::obj().with("name", "minimal-harness-dsh").with("version", env!("CARGO_PKG_VERSION")).with("harness", HARNESS).with("model", llm.model());
    let cfg = o.cfg;
    let factory: Arc<Factory> = Arc::new(move |st, sink| mh_harness_dsh::session::start(cfg.clone(), llm.clone(), st, sink));
    let host = Host { info, factory };
    let out = Arc::new(Out::stdout());
    let input = std::io::stdin().lock();
    if mode == "mcp" {
        mh_headless::mcp::serve(host, input, out);
    } else {
        mh_headless::stdio::serve(host, input, out);
    }
}
