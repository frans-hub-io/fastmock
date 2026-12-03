#![no_main]

use fastmock_core::JsonPathDialect;
use fastmock_core::jsonpath::CompiledJsonPath;
use fastmock_core::request::parse_json_bounded;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&dialect, rest)) = data.split_first() else {
        return;
    };
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    let (expr, doc) = text.split_once('\u{0}').unwrap_or((text, "{\"a\":{\"b\":[1,{\"c\":2}]}}"));
    let dialect = if dialect & 1 == 0 {
        JsonPathDialect::Rfc9535
    } else {
        JsonPathDialect::Jayway
    };
    let Ok(path) = CompiledJsonPath::compile(expr, Some(dialect)) else {
        return;
    };
    if let Some(v) = parse_json_bounded(doc.as_bytes()) {
        let _ = path.query(&v);
    }
});
