use std::sync::OnceLock;

use bytes::{BufMut, Bytes, BytesMut};
use fastmock_server::auth::hash_token;
use fastmock_server::config::{Config, StorageKind};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, Value as PValue};
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto,
};
use serde_json::{Value, json};

const ADMIN: &str = "fm_admin_token_for_grpc_tests_0123456789";

fn prom() -> metrics_exporter_prometheus::PrometheusHandle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    static H: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| fastmock_server::telemetry::prometheus().unwrap())
        .clone()
}

fn field(name: &str, n: i32) -> FieldDescriptorProto {
    FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(n),
        label: Some(Label::Optional as i32),
        r#type: Some(Type::String as i32),
        json_name: Some(name.into()),
        ..Default::default()
    }
}

fn descriptor_set() -> Vec<u8> {
    let file = FileDescriptorProto {
        name: Some("demo.proto".into()),
        package: Some("demo".into()),
        syntax: Some("proto3".into()),
        message_type: vec![
            DescriptorProto {
                name: Some("HelloRequest".into()),
                field: vec![field("name", 1)],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("HelloReply".into()),
                field: vec![field("message", 1)],
                ..Default::default()
            },
        ],
        service: vec![ServiceDescriptorProto {
            name: Some("Greeter".into()),
            method: vec![MethodDescriptorProto {
                name: Some("SayHello".into()),
                input_type: Some(".demo.HelloRequest".into()),
                output_type: Some(".demo.HelloReply".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    FileDescriptorSet { file: vec![file] }.encode_to_vec()
}

fn frame(payload: &[u8]) -> Bytes {
    let mut b = BytesMut::new();
    b.put_u8(0);
    b.put_u32(payload.len() as u32);
    b.put_slice(payload);
    b.freeze()
}

#[tokio::test]
async fn unary_grpc_with_dynamic_descriptors() {
    let cfg = Config::for_tests(
        StorageKind::Memory,
        vec![format!("ops:admin:{}", hash_token(ADMIN))],
    );
    let (_app, data, admin, _p) = fastmock_server::build(cfg, prom()).await.unwrap();
    let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (daddr, aaddr) = (dl.local_addr().unwrap(), al.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(dl, data).await.unwrap() });
    tokio::spawn(async move { axum::serve(al, admin).await.unwrap() });
    let http = reqwest::Client::new();
    let fds = descriptor_set();
    let r: Value = http
        .put(format!("http://{aaddr}/__admin/grpc/descriptors/demo"))
        .bearer_auth(ADMIN)
        .body(fds.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["services"], json!(["demo.Greeter"]));
    assert_eq!(
        http.put(format!("http://{aaddr}/__admin/grpc/descriptors/bad"))
            .bearer_auth(ADMIN)
            .body("garbage")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    for stub in [
        json!({"priority": 1, "request": {"urlPath": "/demo.Greeter/SayHello", "body": [{"jsonPath": "$.name", "value": {"equalTo": "missing"}}]}, "response": {"headers": {"grpc-status": "5", "grpc-message": "користувача не знайдено"}}}),
        json!({"request": {"urlPath": "/demo.Greeter/SayHello"}, "response": {"jsonBody": {"message": "hi {{request.json.name}}"}}}),
    ] {
        assert_eq!(
            http.post(format!("http://{aaddr}/__admin/stubs"))
                .bearer_auth(ADMIN)
                .json(&stub)
                .send()
                .await
                .unwrap()
                .status(),
            201
        );
    }
    let pool = DescriptorPool::decode(&fds[..]).unwrap();
    let req_desc = pool.get_message_by_name("demo.HelloRequest").unwrap();
    let reply_desc = pool.get_message_by_name("demo.HelloReply").unwrap();
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .http2_only(true)
        .build_http();
    let call = |name: &str, path: &str| {
        let mut m = DynamicMessage::new(req_desc.clone());
        m.set_field_by_name("name", PValue::String(name.into()));
        let req = hyper::Request::post(format!("http://{daddr}{path}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Full::new(frame(&m.encode_to_vec())))
            .unwrap();
        let c = client.clone();
        async move {
            let resp = c.request(req).await.unwrap();
            assert_eq!(resp.headers()["content-type"], "application/grpc");
            let collected = resp.into_body().collect().await.unwrap();
            let trailers = collected.trailers().cloned().unwrap();
            (collected.to_bytes(), trailers)
        }
    };
    let (body, trailers) = call("Ann", "/demo.Greeter/SayHello").await;
    assert_eq!(trailers["grpc-status"], "0");
    let reply = DynamicMessage::decode(reply_desc.clone(), &body[5..]).unwrap();
    assert_eq!(
        reply.get_field_by_name("message").unwrap().as_str(),
        Some("hi Ann")
    );
    let (body, trailers) = call("missing", "/demo.Greeter/SayHello").await;
    assert!(body.is_empty());
    assert_eq!(trailers["grpc-status"], "5");
    assert!(
        trailers["grpc-message"]
            .to_str()
            .unwrap()
            .starts_with("%D0%BA"),
        "non-ASCII grpc-message is percent-encoded"
    );
    let (_, trailers) = call("x", "/demo.Greeter/Unknown").await;
    assert_eq!(trailers["grpc-status"], "12");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let j: Value = http
        .get(format!(
            "http://{aaddr}/__admin/requests?pathPrefix=/demo.Greeter/SayHello"
        ))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bodies: Vec<&str> = j["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["body"].as_str().unwrap())
        .collect();
    assert!(
        bodies.contains(&"{\"name\":\"Ann\"}"),
        "journal stores the decoded protobuf message: {bodies:?}"
    );
}

fn len_delimited(tag: u8, inner: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    prost::encoding::encode_varint(inner.len() as u64, &mut out);
    out.extend_from_slice(inner);
    out
}

/// `t.Node { Node child = 1; google.protobuf.Any any = 2; int32 n = 3; }` served by `t.Tree/Echo`.
fn recursive_descriptor_set() -> Vec<u8> {
    let msg = |name: &str, number: i32, type_name: &str| FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        label: Some(Label::Optional as i32),
        r#type: Some(Type::Message as i32),
        type_name: Some(type_name.into()),
        json_name: Some(name.into()),
        ..Default::default()
    };
    let any = prost_reflect::DescriptorPool::global()
        .get_file_by_name("google/protobuf/any.proto")
        .unwrap()
        .file_descriptor_proto()
        .clone();
    let file = FileDescriptorProto {
        name: Some("tree.proto".into()),
        package: Some("t".into()),
        syntax: Some("proto3".into()),
        dependency: vec!["google/protobuf/any.proto".into()],
        message_type: vec![DescriptorProto {
            name: Some("Node".into()),
            field: vec![
                msg("child", 1, ".t.Node"),
                msg("any", 2, ".google.protobuf.Any"),
                FieldDescriptorProto {
                    name: Some("n".into()),
                    number: Some(3),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Int32 as i32),
                    json_name: Some("n".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        service: vec![ServiceDescriptorProto {
            name: Some("Tree".into()),
            method: vec![MethodDescriptorProto {
                name: Some("Echo".into()),
                input_type: Some(".t.Node".into()),
                output_type: Some(".t.Node".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    FileDescriptorSet {
        file: vec![any, file],
    }
    .encode_to_vec()
}

/// A `t.Node` nested `levels` deep through `child`, wrapped in `Any` `anys` times.
fn nested_node(levels: usize, anys: usize) -> Vec<u8> {
    let mut v = vec![0x18, 0x01];
    for _ in 0..anys {
        for _ in 0..levels {
            v = len_delimited(0x0a, &v);
        }
        let mut any = len_delimited(0x0a, b"type.googleapis.com/t.Node");
        any.extend(len_delimited(0x12, &v));
        v = len_delimited(0x12, &any);
    }
    for _ in 0..levels {
        v = len_delimited(0x0a, &v);
    }
    v
}

#[tokio::test]
async fn descriptor_import_cycles_and_deep_messages_do_not_crash_the_server() {
    let cfg = Config::for_tests(
        StorageKind::Memory,
        vec![format!("ops:admin:{}", hash_token(ADMIN))],
    );
    let (_app, data, admin, _p) = fastmock_server::build(cfg, prom()).await.unwrap();
    let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (daddr, aaddr) = (dl.local_addr().unwrap(), al.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(dl, data).await.unwrap() });
    tokio::spawn(async move { axum::serve(al, admin).await.unwrap() });
    let http = reqwest::Client::new();
    let import = |name: &str, deps: &[&str]| FileDescriptorProto {
        name: Some(name.into()),
        dependency: deps.iter().map(|d| d.to_string()).collect(),
        public_dependency: (0..deps.len() as i32).collect(),
        ..Default::default()
    };
    let dense: Vec<_> = (0..48)
        .map(|i| FileDescriptorProto {
            name: Some(format!("d{i}.proto")),
            dependency: (0..i).rev().map(|j| format!("d{j}.proto")).collect(),
            public_dependency: (0..i).collect(),
            ..Default::default()
        })
        .collect();
    for (case, body) in [
        ("fuzz crash input", vec![0x0a, 0x04, 0x50, 0x00, 0x1a, 0x00]),
        (
            "public self-import",
            FileDescriptorSet {
                file: vec![import("a.proto", &["a.proto"])],
            }
            .encode_to_vec(),
        ),
        (
            "public import cycle",
            FileDescriptorSet {
                file: vec![
                    import("a.proto", &["b.proto"]),
                    import("b.proto", &["a.proto"]),
                ],
            }
            .encode_to_vec(),
        ),
        (
            "dense public imports",
            FileDescriptorSet { file: dense }.encode_to_vec(),
        ),
    ] {
        let r = http
            .put(format!("http://{aaddr}/__admin/grpc/descriptors/evil"))
            .bearer_auth(ADMIN)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{case}");
        let e: Value = r.json().await.unwrap();
        assert!(e.to_string().contains("import each other"), "{case}: {e}");
    }
    assert_eq!(
        http.put(format!("http://{aaddr}/__admin/grpc/descriptors/tree"))
            .bearer_auth(ADMIN)
            .body(recursive_descriptor_set())
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let mut deep_body = json!("{{json request.json}}");
    for _ in 0..100 {
        deep_body = json!({ "child": deep_body });
    }
    for stub in [
        json!({"priority": 1, "request": {"urlPath": "/t.Tree/Echo", "headers": {"x-deep": {"equalTo": "1"}}}, "response": {"jsonBody": deep_body}}),
        json!({"request": {"urlPath": "/t.Tree/Echo"}, "response": {"jsonBody": {"n": 7}}}),
    ] {
        let r = http
            .post(format!("http://{aaddr}/__admin/stubs"))
            .bearer_auth(ADMIN)
            .json(&stub)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    }
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .http2_only(true)
        .build_http();
    let call = |payload: Vec<u8>, deep: bool| {
        let mut req = hyper::Request::post(format!("http://{daddr}/t.Tree/Echo"))
            .header("content-type", "application/grpc")
            .header("te", "trailers");
        if deep {
            req = req.header("x-deep", "1");
        }
        let req = req.body(Full::new(frame(&payload))).unwrap();
        let c = client.clone();
        async move {
            let resp = c.request(req).await.unwrap();
            let collected = resp.into_body().collect().await.unwrap();
            let t = collected.trailers().cloned().unwrap();
            (
                t["grpc-status"].to_str().unwrap().to_string(),
                t.get("grpc-message")
                    .map(|m| m.to_str().unwrap().to_string())
                    .unwrap_or_default(),
            )
        }
    };
    assert_eq!(call(nested_node(90, 0), false).await.0, "0");
    for (case, payload) in [
        ("past the decode limit", nested_node(150, 0)),
        ("nested Any values", nested_node(90, 3)),
    ] {
        let (status, message) = call(payload, false).await;
        assert_ne!(status, "0", "{case}: {message}");
    }
    let (status, message) = call(nested_node(90, 0), true).await;
    assert_eq!(status, "13", "{message}");
    assert!(message.contains("deeper than 128"), "{message}");
    assert_eq!(call(nested_node(10, 0), false).await.0, "0");
}
