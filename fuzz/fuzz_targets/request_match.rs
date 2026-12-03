#![no_main]

use bytes::Bytes;
use fastmock_core::matcher::CompiledStub;
use fastmock_core::{CapturedRequest, Stub};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(3, |b| *b == 0);
    let (Some(stub), Some(ct)) = (parts.next(), parts.next()) else {
        return;
    };
    let body = parts.next().unwrap_or_default();
    let Ok(stub) = serde_json::from_slice::<Stub>(stub) else {
        return;
    };
    let Ok(compiled) = CompiledStub::compile(&stub) else {
        return;
    };
    let ct = String::from_utf8_lossy(ct).into_owned();
    let req = CapturedRequest::new(
        "POST",
        "/fuzz/a%2Fb",
        Some("a=1&b=%zz&c"),
        vec![
            ("Content-Type".into(), ct),
            ("Cookie".into(), "s=1; t=2".into()),
            ("Authorization".into(), "Basic dXNlcjpwYXNz".into()),
        ],
        Bytes::copy_from_slice(body),
    );
    let json = req.json().cloned();
    let _ = compiled.match_request(&req, json.as_ref());
    let _ = compiled.near_miss(&req, json.as_ref());
});
