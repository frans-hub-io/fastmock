//! Redaction of secrets in recorded and logged data, from the platform crate `franshub-redact`.
//! FastMock builds its redactor from `FASTMOCK_REDACT_HEADERS` and `FASTMOCK_REDACT_JSON_KEYS`
//! (defaults in [`crate::config::DEFAULT_REDACT_HEADERS`] and
//! [`crate::config::DEFAULT_REDACT_KEYS`]); the tests below pin its behaviour with those defaults.

pub use franshub_redact::{MASK, MAX_LITERALS, MIN_LITERAL_LEN, Redactor, truncate};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn r() -> Redactor {
        let h: Vec<String> = crate::config::DEFAULT_REDACT_HEADERS
            .split(',')
            .map(String::from)
            .collect();
        let k: Vec<String> = crate::config::DEFAULT_REDACT_KEYS
            .split(',')
            .map(String::from)
            .collect();
        Redactor::new(&h, &k)
    }

    #[test]
    fn masks_headers_keeping_scheme() {
        let out = r().headers([
            ("Authorization", "Bearer abc.def"),
            ("X-Callback-Token", "s3cr3t"),
            ("Accept", "a"),
            ("accept", "b"),
        ]);
        assert_eq!(out["authorization"], "Bearer ***");
        assert_eq!(out["x-callback-token"], "***");
        assert_eq!(out["accept"], "a, b");
    }

    #[test]
    fn masks_json_keys_but_not_lookalikes() {
        let body = json!({"password": "p", "nested": [{"Access-Token": "t", "message_token": "keep"}], "otp": 1234}).to_string();
        let out: Value =
            serde_json::from_str(&r().body(body.as_bytes(), Some("application/json"), 10_000))
                .unwrap();
        assert_eq!(
            out,
            json!({"password": "***", "nested": [{"Access-Token": "***", "message_token": "keep"}], "otp": "***"})
        );
    }

    #[test]
    fn masks_xml_multipart_broken_json_and_keeps_raw_text() {
        let r = r();
        assert_eq!(
            r.body(
                b"<s:Body><m:password>Hunter2</m:password><user>u</user><x token=\"t1\"/></s:Body>",
                Some("text/xml"),
                10_000
            ),
            "<s:Body><m:password>***</m:password><user>u</user><x token=\"***\"/></s:Body>"
        );
        assert_eq!(
            r.body(br#"{"password":"Hunter2json",}"#, None, 10_000),
            r#"{"password":"***",}"#
        );
        assert_eq!(
            r.body(br#" {"a": 1, "pin": 1234}"#, Some("text/plain"), 10_000),
            r#" {"a": 1, "pin": "***"}"#
        );
        let mp = "--b\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nHunter2mp\r\n--b\r\nContent-Disposition: form-data; name=\"user\"\r\n\r\nu\r\n--b--";
        let out = r.body(
            mp.as_bytes(),
            Some("multipart/form-data; boundary=b"),
            10_000,
        );
        assert!(
            !out.contains("Hunter2mp") && out.contains("\r\nu\r\n"),
            "{out}"
        );
        let cut = r.body(br#"{"password":"Hunter2-very-long-value"}"#, None, 20);
        assert!(!cut.contains("Hunter2"), "{cut}");
        assert_eq!(
            r.body(br#"{"secret": {"a": "b"}}"#, None, 10_000),
            r#"{"secret":"***"}"#
        );
    }

    #[test]
    fn registered_literals_are_masked_everywhere() {
        let r = r();
        assert!(r.register_literal("short").is_err());
        r.register_literal("Bearer s3cr3t-literal").unwrap();
        r.register_literal("s3cr3t-literal").unwrap();
        let h = r.headers([("X-Probe", "got Bearer s3cr3t-literal!"), ("Accept", "a")]);
        assert_eq!(h["x-probe"], "got ***!");
        assert_eq!(r.query("a=s3cr3t-literal&b=1"), "a=***&b=1");
        let body = format!("{}got=s3cr3t-literal", "x".repeat(30));
        let out = r.body(body.as_bytes(), Some("text/plain"), 40);
        assert!(!out.contains("s3cr3t"), "{out}");
        assert_eq!(
            r.body(
                br#"{"echo":"s3cr3t-literal"}"#,
                Some("application/json"),
                1000
            ),
            r#"{"echo":"***"}"#
        );
        assert_eq!(r.scrub("nothing here"), "nothing here");
    }

    #[test]
    fn masks_forms_queries_and_truncates() {
        assert_eq!(
            r().query("user=a&password=b&pass%77ord=c"),
            "user=a&password=***&pass%77ord=***"
        );
        assert_eq!(
            r().body(
                b"user=a&client_secret=x",
                Some("application/x-www-form-urlencoded"),
                100
            ),
            "user=a&client_secret=***"
        );
        let long = r().body("é".repeat(100).as_bytes(), Some("text/plain"), 11);
        assert!(long.starts_with("ééééé") && long.contains("truncated"));
        assert_eq!(r().body(&[0, 1, 2], None, 100), "[binary 3 bytes]");
    }
}
