use apache_avro::Schema;
use fastmock_kafka::{decode_avro, limit_decode_allocation};
use std::sync::Once;

static INIT: Once = Once::new();

/// The decode allocation limit is process-wide and the first call fixes it, so every test in this binary sets it first.
fn init() {
    INIT.call_once(|| {
        assert_eq!(limit_decode_allocation(1024 * 1024), 1024 * 1024);
    });
}

fn varint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

fn zigzag(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

#[test]
fn tiny_messages_that_declare_huge_values_are_refused() {
    init();
    assert_eq!(
        limit_decode_allocation(16),
        1024 * 1024,
        "the first call wins"
    );

    for (schema, what) in [
        (r#"{"type":"string"}"#, "string"),
        (r#"{"type":"bytes"}"#, "bytes"),
        (r#"{"type":"array","items":"long"}"#, "array"),
        (r#"{"type":"map","values":"long"}"#, "map"),
    ] {
        let schema = Schema::parse_str(schema).unwrap();
        let mut body = vec![0, 0, 0, 0, 1];
        body.extend(varint(zigzag(100_000_000)));
        body.push(0);
        assert!(body.len() < 20);
        let e = format!("{:#}", decode_avro(&schema, &body).unwrap_err());
        assert!(e.contains("maximum allowed: 1048576"), "{what}: {e}");
    }

    let schema = Schema::parse_str(r#"{"type":"string"}"#).unwrap();
    let mut ok = vec![0, 0, 0, 0, 1];
    ok.extend(varint(zigzag(5)));
    ok.extend(b"hello");
    assert_eq!(
        decode_avro(&schema, &ok).unwrap(),
        serde_json::json!("hello")
    );
}

#[test]
fn arrays_of_zero_size_items_are_not_decoded() {
    init();
    let nested =
        Schema::parse_str(r#"{"type":"array","items":{"type":"array","items":"null"}}"#).unwrap();
    let mut body = vec![0, 0, 0, 0, 1];
    body.extend(varint(zigzag(18_000)));
    for _ in 0..18_000 {
        body.extend(varint(zigzag(18_000)));
        body.push(0);
    }
    body.push(0);
    let e = format!("{:#}", decode_avro(&nested, &body).unwrap_err());
    assert!(e.contains("take no bytes"), "{e}");
    for schema in [
        r#"{"type":"array","items":"null"}"#,
        r#"{"type":"record","name":"R","fields":[{"name":"a","type":{"type":"array","items":{"type":"fixed","name":"F","size":0}}}]}"#,
        r#"{"type":"record","name":"E","fields":[{"name":"x","type":{"type":"record","name":"Empty","fields":[]}},{"name":"xs","type":{"type":"array","items":"Empty"}}]}"#,
        r#"{"type":"map","values":{"type":"array","items":{"type":"record","name":"N","fields":[{"name":"n","type":"null"}]}}}"#,
        r#"["null",{"type":"array","items":"null"}]"#,
    ] {
        let s = Schema::parse_str(schema).unwrap();
        assert!(decode_avro(&s, &[0, 0, 0, 0, 1, 0]).is_err(), "{schema}");
    }
    for (schema, body, want) in [
        (
            r#"{"type":"array","items":"long"}"#,
            vec![0u8, 0, 0, 0, 1, 2, 2, 0],
            serde_json::json!([1]),
        ),
        (
            r#"{"type":"array","items":["null","long"]}"#,
            vec![0, 0, 0, 0, 1, 2, 0, 0],
            serde_json::json!([null]),
        ),
    ] {
        let s = Schema::parse_str(schema).unwrap();
        assert_eq!(decode_avro(&s, &body).unwrap(), want, "{schema}");
    }
}

#[test]
fn recursive_schemas_are_not_decoded() {
    init();
    let list = Schema::parse_str(
        r#"{"type":"record","name":"L","fields":[{"name":"next","type":["null","L"]}]}"#,
    )
    .unwrap();
    let mut body = vec![0, 0, 0, 0, 1];
    body.extend(std::iter::repeat_n(2u8, 200_000));
    body.push(0);
    let e = format!("{:#}", decode_avro(&list, &body).unwrap_err());
    assert!(e.contains("recursive"), "{e}");
    let tree = Schema::parse_str(
        r#"{"type":"record","name":"T","namespace":"x","fields":[{"name":"kids","type":{"type":"array","items":"x.T"}}]}"#,
    )
    .unwrap();
    assert!(decode_avro(&tree, &[0, 0, 0, 0, 1, 0]).is_err());
    let reused = Schema::parse_str(
        r#"{"type":"record","name":"P","fields":[{"name":"a","type":{"type":"record","name":"Q","fields":[{"name":"v","type":"long"}]}},{"name":"b","type":"Q"}]}"#,
    )
    .unwrap();
    assert_eq!(
        decode_avro(&reused, &[0, 0, 0, 0, 1, 2, 4]).unwrap(),
        serde_json::json!({"a": {"v": 1}, "b": {"v": 2}})
    );
}
