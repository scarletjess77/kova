//! One share link or `kova://` link, and the header values read beside them.
#![no_main]

use kova_core::{clash, gen_xray, links, subscription};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let _ = links::from_app_link(text);
    let _ = links::b64_decode(text);
    let _ = subscription::parse_userinfo(text);
    let _ = subscription::decode_title(text);
    let Ok(node) = links::parse_link(text) else { return };
    let _ = clash::to_clash(&node);
    let _ = gen_xray::outbound(&node);
    if let Some(link) = links::to_link(&node) {
        let _ = links::parse_link(&link);
    }
});
