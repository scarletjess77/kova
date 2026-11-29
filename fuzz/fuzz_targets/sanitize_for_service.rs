//! A config as the privileged service receives it: no panic, and nothing it must not
//! have in what the service accepts.
#![no_main]

#[allow(dead_code)]
#[path = "../../crates/kova-core/tests/common/invariants.rs"]
mod invariants;

use kova_core::gen_mihomo::{sanitize_for_service, sanitize_provider_for_service};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|raw: &str| {
    // A controller the service takes, after the input, so that most inputs get past
    // that check. One that gives either itself is tried on its own as well.
    let with_controller = format!("{raw}\nexternal-controller: 127.0.0.1:19097\nsecret: 0123456789abcdef0123456789abcdef\n");
    for config in [raw, with_controller.as_str()] {
        if let Ok(out) = sanitize_for_service(config) {
            invariants::for_service(&out);
        }
    }
    let _ = sanitize_provider_for_service(raw);
});
