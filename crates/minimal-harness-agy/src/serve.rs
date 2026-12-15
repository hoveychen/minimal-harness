//! `stdio` and `mcp`: the long-lived modes (crate `mh-headless`) on the agy-like harness.

use mh_core::json::Json;
use mh_core::rpc::Out;
use mh_core::session::Factory;
use mh_harness_agy::{Cfg, HARNESS};
use mh_headless::Host;
use std::sync::Arc;

pub fn run(mode: &str, cfg: Cfg) {
    let info = Json::obj().with("name", "minimal-harness-agy").with("version", env!("CARGO_PKG_VERSION")).with("harness", HARNESS).with("model", cfg.llm.model());
    let factory: Arc<Factory> = Arc::new(move |st, sink| mh_harness_agy::session::start(cfg.clone(), st, sink));
    let host = Host { info, factory };
    let out = Arc::new(Out::stdout());
    let input = std::io::stdin().lock();
    if mode == "mcp" {
        mh_headless::mcp::serve(host, input, out);
    } else {
        mh_headless::stdio::serve(host, input, out);
    }
}
