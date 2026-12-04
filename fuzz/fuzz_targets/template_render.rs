#![no_main]

use std::sync::LazyLock;

use fastmock_core::template::Templates;
use libfuzzer_sys::fuzz_target;
use serde_json::{Value, json};

static TEMPLATES: LazyLock<Templates> = LazyLock::new(Templates::new);

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let (tpl, body) = text.split_once('\u{0}').unwrap_or((text, "{\"a\":[1,2,3],\"b\":\"x\"}"));
    if TEMPLATES.validate(tpl).is_err() {
        return;
    }
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let ctx = json!({
        "request": {
            "method": "POST",
            "path": "/fuzz",
            "url": "/fuzz?q=1",
            "query": {"q": ["1"]},
            "headers": {"content-type": "application/json"},
            "body": body,
            "bodyJson": parsed,
            "pathSegments": ["fuzz"],
        },
        "state": {},
    });
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let _ = TEMPLATES.render(tpl, &ctx);
    std::panic::set_hook(hook);
});
