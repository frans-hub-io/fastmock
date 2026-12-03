#![no_main]

use fastmock_core::{asyncapi, har, microcks, mockserver, openapi, postman, wiremock};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(doc) = openapi::parse_document(text) else {
        return;
    };
    let opts = openapi::ImportOptions {
        tag: "fuzz".into(),
        validate_requests: true,
        path_prefix: String::new(),
    };
    let _ = openapi::import(&doc, &opts);
    let _ = wiremock::convert(&doc);
    let _ = mockserver::convert(&doc);
    let _ = postman::convert(&doc, &postman::PostmanOptions { tag: "fuzz".into() });
    let _ = har::convert(
        &doc,
        &har::HarOptions {
            tag: "fuzz".into(),
            ..Default::default()
        },
    );
    let _ = asyncapi::import(
        &doc,
        &asyncapi::AsyncImportOptions {
            tag: "fuzz".into(),
            frequency_ms: None,
            path_prefix: String::new(),
        },
    );
    let _ = microcks::parse_artifact_value(&doc);
});
