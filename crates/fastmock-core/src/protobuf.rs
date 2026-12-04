//! Guards around prost-reflect for descriptor sets and messages that come from users or the network:
//! the server and the fuzz targets go through the same functions.

use std::collections::{HashMap, HashSet};

use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, ReflectMessage};
use serde_json::Value;

/// Work prost-reflect may spend following `import public` while it adds a descriptor set. It walks the
/// public imports of every import again each time it meets a file it has already seen, so a cycle never
/// ends and densely interlinked files take exponential time.
pub const MAX_IMPORT_STEPS: usize = 1_000_000;

/// Nesting of that walk.
pub const MAX_IMPORT_DEPTH: usize = 64;

#[derive(Clone, PartialEq, Message)]
struct RawFile {
    #[prost(string, optional, tag = "1")]
    name: Option<String>,
    #[prost(string, repeated, tag = "3")]
    dependency: Vec<String>,
    #[prost(int32, repeated, packed = "false", tag = "10")]
    public_dependency: Vec<i32>,
}

#[derive(Clone, PartialEq, Message)]
struct RawSet {
    #[prost(message, repeated, tag = "1")]
    file: Vec<RawFile>,
}

struct Node {
    dependency: Vec<String>,
    public: HashSet<i32>,
    public_len: usize,
}

impl Node {
    fn new(dependency: Vec<String>, public: &[i32]) -> Self {
        Self {
            dependency,
            public: public.iter().copied().collect(),
            public_len: public.len(),
        }
    }
}

/// The files of the pool and of the set being added, the way prost-reflect resolves import names.
struct Imports<'a> {
    pool: &'a DescriptorPool,
    added: HashMap<String, usize>,
    ids: HashMap<String, usize>,
    nodes: Vec<Node>,
    steps: usize,
}

impl Imports<'_> {
    fn id(&mut self, name: &str) -> Option<usize> {
        if let Some(&i) = self.added.get(name).or_else(|| self.ids.get(name)) {
            return Some(i);
        }
        let f = self.pool.get_file_by_name(name)?;
        let raw = f.file_descriptor_proto();
        self.steps = self.steps.saturating_add(raw.dependency.len() + 1);
        self.nodes
            .push(Node::new(raw.dependency.clone(), &raw.public_dependency));
        let i = self.nodes.len() - 1;
        self.ids.insert(name.to_string(), i);
        Some(i)
    }

    fn step(&mut self, n: usize) -> Result<(), ()> {
        self.steps = self.steps.saturating_add(n);
        if self.steps > MAX_IMPORT_STEPS {
            Err(())
        } else {
            Ok(())
        }
    }

    /// Whether the first `count` files (those of the set being added) import each other in a cycle.
    fn cycle(&self, count: usize) -> bool {
        let mut state = vec![0u8; count];
        for start in 0..count {
            if state[start] != 0 {
                continue;
            }
            state[start] = 1;
            let mut stack = vec![(start, 0usize)];
            while let Some(&(file, i)) = stack.last() {
                let Some(name) = self.nodes[file].dependency.get(i) else {
                    state[file] = 2;
                    stack.pop();
                    continue;
                };
                if let Some(top) = stack.last_mut() {
                    top.1 += 1;
                }
                match self.added.get(name).map(|&d| (d, state[d])) {
                    Some((_, 1)) => return true,
                    Some((d, 0)) => {
                        state[d] = 1;
                        stack.push((d, 0));
                    }
                    _ => {}
                }
            }
        }
        false
    }

    /// Mirrors `ResolveVisitor::resolve_public_dependencies` of prost-reflect 0.16.
    fn public(&mut self, seen: &mut HashSet<usize>, file: usize, depth: usize) -> Result<(), ()> {
        if depth > MAX_IMPORT_DEPTH {
            return Err(());
        }
        for i in 0..self.nodes[file].dependency.len() {
            self.step(1)?;
            let name = self.nodes[file].dependency[i].clone();
            let Some(dep) = self.id(&name) else {
                continue;
            };
            self.step(self.nodes[file].public_len)?;
            let public = i32::try_from(i).is_ok_and(|i| self.nodes[file].public.contains(&i));
            if public && !seen.insert(dep) {
                self.public(seen, dep, depth + 1)?;
            }
        }
        Ok(())
    }
}

/// Checks that the files of `bytes` (a `FileDescriptorSet`) do not import each other in a cycle, which
/// protoc refuses too, and that prost-reflect can resolve their imports added to `pool` in bounded time
/// and stack.
pub fn check_imports(pool: &DescriptorPool, bytes: &[u8]) -> Result<(), String> {
    let set = RawSet::decode(bytes).map_err(|e| e.to_string())?;
    let mut g = Imports {
        pool,
        added: HashMap::new(),
        ids: HashMap::new(),
        nodes: Vec::new(),
        steps: 0,
    };
    let mut added = Vec::new();
    for f in set.file {
        let name = f.name.unwrap_or_default();
        if pool.get_file_by_name(&name).is_some() || g.added.contains_key(&name) {
            continue;
        }
        g.nodes.push(Node::new(f.dependency, &f.public_dependency));
        g.added.insert(name, g.nodes.len() - 1);
        added.push(g.nodes.len() - 1);
    }
    if g.cycle(added.len()) {
        return Err("the files import each other in a cycle".into());
    }
    let refuse = || "the files import each other publicly too densely".to_string();
    for file in added {
        let mut seen = HashSet::from([file]);
        for i in 0..g.nodes[file].dependency.len() {
            g.step(1).map_err(|_| refuse())?;
            let name = g.nodes[file].dependency[i].clone();
            if let Some(dep) = g.id(&name) {
                seen.insert(dep);
                g.public(&mut seen, dep, 0).map_err(|_| refuse())?;
            }
        }
    }
    Ok(())
}

/// Adds a `FileDescriptorSet` to a pool. Sets whose imports prost-reflect cannot resolve in bounded time
/// and stack are refused first, and a panic of prost-reflect while describing a malformed set is reported
/// as an invalid set.
pub fn add_descriptor_set(pool: &mut DescriptorPool, bytes: &[u8]) -> anyhow::Result<()> {
    check_imports(pool, bytes)
        .map_err(|e| anyhow::anyhow!("the descriptor set is malformed: {e}"))?;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool.decode_file_descriptor_set(bytes)
    })) {
        Ok(r) => r.map_err(anyhow::Error::from),
        Err(_) => Err(anyhow::anyhow!("the descriptor set is malformed")),
    }
}

/// `google.protobuf.Any` values nested in each other that a message may have. The JSON form decodes
/// the payload of every `Any` again, without the nesting limit of the first decode, so a deep chain
/// would overflow the stack.
pub const MAX_ANY_DEPTH: usize = 16;

/// Message nesting, counting the messages inside `Any` values. One decode stops at 100 levels, but every
/// `Any` payload is decoded on its own, and the JSON form of a few hundred levels overflows the 2 MiB
/// stack of a worker thread in a debug build.
pub const MAX_MESSAGE_DEPTH: usize = 128;

fn any_nesting_ok(msg: &DynamicMessage, any_depth: usize, depth: usize) -> bool {
    if depth > MAX_MESSAGE_DEPTH {
        return false;
    }
    let desc = msg.descriptor();
    if desc.full_name() == "google.protobuf.Any" {
        if any_depth >= MAX_ANY_DEPTH {
            return false;
        }
        let url = msg.get_field_by_name("type_url");
        let value = msg.get_field_by_name("value");
        let (Some(url), Some(value)) = (
            url.as_deref().and_then(|v| v.as_str()),
            value.as_deref().and_then(|v| v.as_bytes()),
        ) else {
            return true;
        };
        let name = url.rsplit('/').next().unwrap_or(url);
        return match desc.parent_pool().get_message_by_name(name) {
            Some(inner) => match DynamicMessage::decode(inner, value.clone()) {
                Ok(m) => any_nesting_ok(&m, any_depth + 1, depth + 1),
                Err(_) => true,
            },
            None => true,
        };
    }
    fn value_ok(v: &prost_reflect::Value, any_depth: usize, depth: usize) -> bool {
        match v {
            prost_reflect::Value::Message(m) => any_nesting_ok(m, any_depth, depth),
            prost_reflect::Value::List(l) => l.iter().all(|x| value_ok(x, any_depth, depth)),
            prost_reflect::Value::Map(m) => m.values().all(|x| value_ok(x, any_depth, depth)),
            _ => true,
        }
    }
    msg.fields().all(|(_, v)| value_ok(v, any_depth, depth + 1))
}

/// The JSON form of a decoded message, refused when messages nest deeper than [`MAX_MESSAGE_DEPTH`] or
/// `Any` values deeper than [`MAX_ANY_DEPTH`].
pub fn message_json(msg: &DynamicMessage) -> Result<Value, String> {
    if !any_nesting_ok(msg, 0, 0) {
        return Err(format!(
            "cannot decode {}: messages nest deeper than {MAX_MESSAGE_DEPTH} or google.protobuf.Any values nest deeper than {MAX_ANY_DEPTH}",
            msg.descriptor().full_name()
        ));
    }
    serde_json::to_value(msg).map_err(|e| e.to_string())
}

/// Nesting of the JSON a message is built from (objects and arrays). Parsed JSON stops at 128 levels,
/// but a template can put a parsed value inside a stub that is nested already.
pub const MAX_JSON_DEPTH: usize = 128;

fn json_depth_ok(v: &Value) -> bool {
    let mut todo = vec![(v, 1usize)];
    while let Some((v, depth)) = todo.pop() {
        match v {
            Value::Array(_) | Value::Object(_) if depth > MAX_JSON_DEPTH => return false,
            Value::Array(a) => todo.extend(a.iter().map(|c| (c, depth + 1))),
            Value::Object(o) => todo.extend(o.values().map(|c| (c, depth + 1))),
            _ => {}
        }
    }
    true
}

/// Builds a message of type `desc` from its JSON form, refused when the JSON nests deeper than
/// [`MAX_JSON_DEPTH`].
pub fn message_from_json(desc: MessageDescriptor, json: &Value) -> Result<DynamicMessage, String> {
    if !json_depth_ok(json) {
        return Err(format!(
            "the JSON nests deeper than {MAX_JSON_DEPTH} levels"
        ));
    }
    DynamicMessage::deserialize(desc, json).map_err(|e| e.to_string())
}

/// Values one message may decode into. A packed repeated field turns every byte into a value, and each
/// value costs far more memory decoded and as JSON than on the wire.
pub const MAX_DECODED_VALUES: usize = 1_000_000;

/// An upper bound of the values `payload` decodes into (fields, list items, map entries, nested
/// messages), read from the wire format without decoding it.
pub fn decoded_values(desc: &MessageDescriptor, payload: &[u8]) -> usize {
    fn walk(desc: &MessageDescriptor, mut buf: &[u8], depth: usize) -> usize {
        use prost::encoding::decode_varint;
        use prost_reflect::Kind;
        if depth > 100 {
            return usize::MAX;
        }
        let any = desc.full_name() == "google.protobuf.Any";
        let mut n = 1usize;
        while !buf.is_empty() {
            let Ok(key) = decode_varint(&mut buf) else {
                return n;
            };
            n = n.saturating_add(1);
            let number = (key >> 3) as u32;
            match key & 7 {
                0 => {
                    if decode_varint(&mut buf).is_err() {
                        return n;
                    }
                }
                1 | 5 => {
                    let w = if key & 7 == 1 { 8 } else { 4 };
                    if buf.len() < w {
                        return n;
                    }
                    buf = &buf[w..];
                }
                2 => {
                    let Ok(len) = decode_varint(&mut buf) else {
                        return n;
                    };
                    let Ok(len) = usize::try_from(len) else {
                        return n;
                    };
                    if buf.len() < len {
                        return n;
                    }
                    let (chunk, rest) = buf.split_at(len);
                    buf = rest;
                    if any && number == 2 {
                        n = n.saturating_add(chunk.len());
                        continue;
                    }
                    if let Some(f) = desc.get_field(number) {
                        match f.kind() {
                            Kind::Message(m) => n = n.saturating_add(walk(&m, chunk, depth + 1)),
                            Kind::String | Kind::Bytes => {}
                            _ if f.is_list() => n = n.saturating_add(chunk.len()),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        n
    }
    walk(desc, payload, 0)
}

/// Decodes `payload` as `desc` and returns its JSON form, within [`MAX_DECODED_VALUES`] and the nesting
/// limits.
pub fn decode_bounded(desc: MessageDescriptor, payload: &[u8]) -> Result<Value, String> {
    if decoded_values(&desc, payload) > MAX_DECODED_VALUES {
        return Err(format!(
            "cannot decode {}: the message holds more than {MAX_DECODED_VALUES} values",
            desc.full_name()
        ));
    }
    let name = desc.full_name().to_string();
    let msg =
        DynamicMessage::decode(desc, payload).map_err(|e| format!("cannot decode {name}: {e}"))?;
    message_json(&msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost_reflect::prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        field_descriptor_proto::{Label, Type},
    };
    use serde_json::json;

    fn set(files: Vec<FileDescriptorProto>) -> Vec<u8> {
        FileDescriptorSet { file: files }.encode_to_vec()
    }

    fn file(name: &str, deps: &[&str], public: &[i32]) -> FileDescriptorProto {
        FileDescriptorProto {
            name: Some(name.into()),
            dependency: deps.iter().map(|d| d.to_string()).collect(),
            public_dependency: public.to_vec(),
            ..Default::default()
        }
    }

    /// `n` files where each one imports all earlier files publicly.
    fn dense(prefix: &str, n: usize) -> Vec<FileDescriptorProto> {
        (0..n)
            .map(|i| FileDescriptorProto {
                name: Some(format!("{prefix}{i}.proto")),
                dependency: (0..i).rev().map(|j| format!("{prefix}{j}.proto")).collect(),
                public_dependency: (0..i as i32).collect(),
                ..Default::default()
            })
            .collect()
    }

    fn recursive_pool() -> DescriptorPool {
        let mut pool = DescriptorPool::new();
        let field =
            |name: &str, number: i32, ty: Type, type_name: Option<&str>| FieldDescriptorProto {
                name: Some(name.into()),
                number: Some(number),
                label: Some(Label::Optional as i32),
                r#type: Some(ty as i32),
                type_name: type_name.map(Into::into),
                json_name: Some(name.into()),
                ..Default::default()
            };
        let any = DescriptorPool::global()
            .get_file_by_name("google/protobuf/any.proto")
            .unwrap()
            .file_descriptor_proto()
            .clone();
        pool.add_file_descriptor_proto(any).unwrap();
        pool.add_file_descriptor_proto(FileDescriptorProto {
            name: Some("t.proto".into()),
            package: Some("t".into()),
            dependency: vec!["google/protobuf/any.proto".into()],
            message_type: vec![DescriptorProto {
                name: Some("Node".into()),
                field: vec![
                    field("child", 1, Type::Message, Some(".t.Node")),
                    field("any", 2, Type::Message, Some(".google.protobuf.Any")),
                    field("n", 3, Type::Int32, None),
                ],
                ..Default::default()
            }],
            syntax: Some("proto3".into()),
            ..Default::default()
        })
        .unwrap();
        pool
    }

    fn len_delimited(tag: u8, inner: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        prost::encoding::encode_varint(inner.len() as u64, out);
        out.extend_from_slice(inner);
    }

    /// A `t.Node` nested `levels` deep through `child`.
    fn nested(levels: usize) -> Vec<u8> {
        let mut v = vec![0x18, 0x01];
        for _ in 0..levels {
            let mut out = Vec::new();
            len_delimited(0x0a, &v, &mut out);
            v = out;
        }
        v
    }

    /// `t.Node` values nested 99 deep, wrapped in `Any`, `anys` times.
    fn nested_any_chain(anys: usize) -> Vec<u8> {
        let mut v = nested(98);
        for _ in 0..anys {
            let mut any = Vec::new();
            len_delimited(0x0a, b"type.googleapis.com/t.Node", &mut any);
            len_delimited(0x12, &v, &mut any);
            let mut node = Vec::new();
            len_delimited(0x12, &any, &mut node);
            v = node;
            for _ in 0..97 {
                let mut out = Vec::new();
                len_delimited(0x0a, &v, &mut out);
                v = out;
            }
        }
        v
    }

    /// Runs `f` on a thread with the stack of a tokio worker.
    fn on_worker_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    /// The input the `grpc_descriptor` fuzz target crashed on: a file without a name that imports
    /// itself publicly.
    const SELF_IMPORT: [u8; 6] = [0x0a, 0x04, 0x50, 0x00, 0x1a, 0x00];

    #[test]
    fn public_import_cycles_are_refused_before_prost_reflect() {
        for bytes in [
            SELF_IMPORT.to_vec(),
            set(vec![file("a.proto", &["a.proto"], &[0])]),
            set(vec![
                file("a.proto", &["b.proto"], &[0]),
                file("b.proto", &["c.proto"], &[0]),
                file("c.proto", &["a.proto"], &[0]),
            ]),
        ] {
            let e = on_worker_stack(move || {
                add_descriptor_set(&mut DescriptorPool::new(), &bytes).unwrap_err()
            });
            assert!(e.to_string().contains("in a cycle"), "{e}");
        }
    }

    #[test]
    fn densely_interlinked_public_imports_are_refused_quickly() {
        let started = std::time::Instant::now();
        let e = add_descriptor_set(&mut DescriptorPool::new(), &set(dense("f", 60))).unwrap_err();
        assert!(e.to_string().contains("too densely"), "{e}");
        let mut pool = DescriptorPool::new();
        add_descriptor_set(&mut pool, &set(dense("a", 12))).unwrap();
        let more: Vec<_> = dense("a", 40)
            .into_iter()
            .filter(|f| pool.get_file_by_name(f.name()).is_none())
            .collect();
        let e = add_descriptor_set(&mut pool, &set(more)).unwrap_err();
        assert!(e.to_string().contains("too densely"), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn ordinary_import_graphs_are_accepted() {
        let mut pool = DescriptorPool::new();
        add_descriptor_set(
            &mut pool,
            &set(vec![
                file("base.proto", &[], &[]),
                file("reexport.proto", &["base.proto"], &[0]),
                file("api.proto", &["reexport.proto", "base.proto"], &[]),
            ]),
        )
        .unwrap();
        add_descriptor_set(
            &mut pool,
            &set(vec![
                file("reexport.proto", &["base.proto"], &[0]),
                file("other.proto", &["reexport.proto"], &[0]),
            ]),
        )
        .unwrap();
        assert_eq!(pool.files().len(), 4);
        add_descriptor_set(&mut pool, &set(dense("d", 8))).unwrap();
        let e = add_descriptor_set(
            &mut pool,
            &set(vec![file("x.proto", &["missing.proto"], &[])]),
        )
        .unwrap_err();
        assert!(!e.to_string().contains("densely"), "{e}");
        assert!(
            add_descriptor_set(&mut pool, &[0x0a, 0x05, 0x4a, 0x80, 0x00, 0x62, 0x00]).is_err()
        );
    }

    #[test]
    fn message_nesting_is_bounded_on_a_worker_stack() {
        let pool = recursive_pool();
        let node = pool.get_message_by_name("t.Node").unwrap();
        let d = node.clone();
        let ok = on_worker_stack(move || decode_bounded(d, &nested(99)));
        assert!(ok.is_ok(), "{ok:?}");
        let d = node.clone();
        assert!(on_worker_stack(move || decode_bounded(d, &nested(150))).is_err());
        for anys in [1usize, 2, 4, 8] {
            let d = node.clone();
            let e =
                on_worker_stack(move || decode_bounded(d, &nested_any_chain(anys))).unwrap_err();
            assert!(
                e.contains(&format!("nest deeper than {MAX_MESSAGE_DEPTH}")),
                "{e}"
            );
        }
    }

    #[test]
    fn json_nesting_is_bounded_on_a_worker_stack() {
        let pool = recursive_pool();
        let node = pool.get_message_by_name("t.Node").unwrap();
        let wrap = |levels: usize| {
            let mut v = json!({"n": 1});
            for _ in 1..levels {
                let mut m = serde_json::Map::new();
                m.insert("child".into(), v);
                v = Value::Object(m);
            }
            v
        };
        let d = node.clone();
        let v = wrap(MAX_JSON_DEPTH);
        let ok = on_worker_stack(move || message_from_json(d, &v).map(|m| m.encode_to_vec().len()));
        assert!(ok.is_ok(), "{ok:?}");
        let d = node.clone();
        let v = wrap(100_000);
        let e = on_worker_stack(move || {
            let r = message_from_json(d, &v).map(|_| ());
            std::mem::forget(v);
            r
        })
        .unwrap_err();
        assert!(e.contains("deeper than 128"), "{e}");
        let mut list = json!(1);
        for _ in 0..=MAX_JSON_DEPTH {
            list = Value::Array(vec![list]);
        }
        assert!(!json_depth_ok(&list));
        assert!(json_depth_ok(&json!({"a": [1, {"b": 2}], "c": "d"})));
    }
}
