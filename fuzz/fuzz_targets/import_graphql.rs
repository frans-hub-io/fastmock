#![no_main]

use fastmock_core::graphql;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (sdl, query) = text.split_once('\u{0}').unwrap_or((text, "query { a }"));
    let _ = graphql::detect(sdl);
    let opts = graphql::ImportOptions {
        tag: "fuzz".into(),
        path: "/graphql".into(),
        ..Default::default()
    };
    let _ = graphql::import(sdl, &opts, None);
    let _ = graphql::root_fields(query, None);
    let _ = graphql::request_root_fields(query, None);
});
