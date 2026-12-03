#![no_main]

use fastmock_core::StringMatcher;
use fastmock_core::matcher::CompiledString;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (spec, value) = text.split_once('\u{0}').unwrap_or((text, "value"));
    let matcher: StringMatcher = match serde_json::from_str(spec) {
        Ok(m) => m,
        Err(_) => StringMatcher {
            matches: Some(spec.to_string()),
            ..Default::default()
        },
    };
    if let Ok(c) = CompiledString::compile(&matcher) {
        let _ = c.matches(Some(value));
        let _ = c.matches_values(&[value, value]);
    }
});
