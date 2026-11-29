//! A downloaded subscription, in any of its formats, and the configs made from it.
#![no_main]

use kova_core::compat::{CorePreference, plan};
use kova_core::gen_mihomo::{Bridges, from_nodes};
use kova_core::gen_xray::{self, Selection};
use kova_core::{RuntimeOptions, subscription};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &str| {
    let Ok(parsed) = subscription::parse(body) else { return };
    let opts = RuntimeOptions { anti_dpi: true, ..Default::default() };
    let _ = from_nodes(&parsed.nodes, &plan(&parsed.nodes, CorePreference::Auto), &Bridges::new(), &opts);
    let _ = gen_xray::full(&parsed.nodes, &Selection::Auto, &opts);
});
