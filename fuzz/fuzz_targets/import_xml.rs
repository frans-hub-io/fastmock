#![no_main]

use fastmock_core::{microcks, soap};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let opts = soap::ImportOptions {
        tag: "fuzz".into(),
        ..Default::default()
    };
    let _ = soap::detect_wsdl(text);
    let _ = soap::detect_soapui(text);
    let _ = soap::import_wsdl(text, &opts);
    let _ = soap::import_soapui(text, &opts);
    let _ = microcks::detect(text);
    let _ = microcks::parse_artifact(text);
});
