//! A whole Clash profile through the app's merge: no panic, and none of what Kova keeps
//! for itself in the result.
#![no_main]

#[allow(dead_code)]
#[path = "../../crates/kova-core/tests/common/invariants.rs"]
mod invariants;

use kova_core::RuntimeOptions;
use kova_core::gen_mihomo::merge_clash;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|raw: &str| {
    for allow_lan in [false, true] {
        let opts = RuntimeOptions { allow_lan, secret: "0123456789abcdef0123456789abcdef".into(), ..Default::default() };
        if let Ok(out) = merge_clash(raw, &opts) {
            invariants::merged(&out, allow_lan, opts.controller_port, &opts.secret);
        }
    }
});
