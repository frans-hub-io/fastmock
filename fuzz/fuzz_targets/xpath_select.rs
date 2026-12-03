#![no_main]

use fastmock_core::xml;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (expr, doc) = text.split_once('\u{0}').unwrap_or((text, "<a><b x=\"1\">t</b></a>"));
    if let Ok(xp) = xml::parse(expr) {
        let _ = xp.select(doc);
    }
    if let Ok(expected) = xml::compile_expected(expr, &[], true) {
        let _ = expected.matches(doc);
    }
});
