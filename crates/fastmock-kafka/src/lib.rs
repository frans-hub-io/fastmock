use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use apache_avro::Schema;
use apache_avro::types::Value as AvroValue;
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::{Client, ClientBuilder};
use rskafka::record::Record;
use serde_json::Value;
use tokio::sync::Mutex;

mod security;

pub use security::{
    BasicAuth, ClientCertFiles, KafkaSecurity, RegistryOptions, SaslMechanism, SaslSettings,
    SecurityProtocol, TlsFiles, client_tls_config, read_ca_bundle, read_client_cert,
};

pub fn murmur2(data: &[u8]) -> i32 {
    let seed: u32 = 0x9747_b28c;
    let m: u32 = 0x5bd1_e995;
    let r = 24;
    let len = data.len();
    let mut h: u32 = seed ^ (len as u32);
    let chunks = len / 4;
    for i in 0..chunks {
        let o = i * 4;
        let mut k = u32::from(data[o])
            | (u32::from(data[o + 1]) << 8)
            | (u32::from(data[o + 2]) << 16)
            | (u32::from(data[o + 3]) << 24);
        k = k.wrapping_mul(m);
        k ^= k >> r;
        k = k.wrapping_mul(m);
        h = h.wrapping_mul(m);
        h ^= k;
    }
    let tail = chunks * 4;
    let rem = len % 4;
    if rem == 3 {
        h ^= u32::from(data[tail + 2]) << 16;
    }
    if rem >= 2 {
        h ^= u32::from(data[tail + 1]) << 8;
    }
    if rem >= 1 {
        h ^= u32::from(data[tail]);
        h = h.wrapping_mul(m);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(m);
    h ^= h >> 15;
    h as i32
}

pub fn partition_for(key: Option<&[u8]>, partitions: i32) -> i32 {
    if partitions <= 1 {
        return 0;
    }
    match key {
        Some(k) => (murmur2(k) & 0x7fff_ffff) % partitions,
        None => rand::random_range(0..partitions),
    }
}

pub fn confluent_frame(schema_id: i32, avro: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(avro.len() + 5);
    v.push(0u8);
    v.extend_from_slice(&schema_id.to_be_bytes());
    v.extend_from_slice(avro);
    v
}

pub fn with_java_strings(schema: &Value) -> Value {
    match schema {
        Value::String(s) if s == "string" => {
            serde_json::json!({"type": "string", "avro.java.string": "String"})
        }
        Value::Array(a) => Value::Array(a.iter().map(with_java_strings).collect()),
        Value::Object(o) => {
            let mut m = serde_json::Map::new();
            for (k, v) in o {
                if k == "type" || k == "items" || k == "values" || k == "fields" {
                    m.insert(k.clone(), with_java_strings(v));
                } else {
                    m.insert(k.clone(), v.clone());
                }
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

type Names<'a> = std::collections::HashMap<apache_avro::schema::Name, &'a Schema>;

pub fn json_to_avro(schema: &Schema, v: &Value) -> anyhow::Result<AvroValue> {
    let resolved = apache_avro::schema::ResolvedSchema::try_from(schema)?;
    json_to_avro_in(schema, v, &mut Vec::new(), resolved.get_names())
}

fn unscaled(v: &Value, scale: usize) -> anyhow::Result<i128> {
    let text = match v {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        other => anyhow::bail!("{other} is not a decimal"),
    };
    let (neg, digits) = match text.strip_prefix('-') {
        Some(d) => (true, d.to_string()),
        None => (false, text.trim_start_matches('+').to_string()),
    };
    let (int, frac) = digits.split_once('.').unwrap_or((&digits, ""));
    if frac.len() > scale || !int.chars().chain(frac.chars()).all(|c| c.is_ascii_digit()) {
        anyhow::bail!("`{text}` does not fit decimal scale {scale}");
    }
    let s = format!("{int}{frac}{}", "0".repeat(scale - frac.len()));
    let n: i128 = s.trim_start_matches('0').parse().unwrap_or(0);
    Ok(if neg { -n } else { n })
}

fn twos_complement(n: i128, size: Option<usize>) -> anyhow::Result<Vec<u8>> {
    let full = n.to_be_bytes();
    let mut start = 0;
    while start < 15
        && ((full[start] == 0 && full[start + 1] & 0x80 == 0)
            || (full[start] == 0xff && full[start + 1] & 0x80 != 0))
    {
        start += 1;
    }
    let minimal = full[start..].to_vec();
    match size {
        None => Ok(minimal),
        Some(sz) if sz >= minimal.len() => {
            let pad = if n < 0 { 0xff } else { 0 };
            let mut out = vec![pad; sz - minimal.len()];
            out.extend(minimal);
            Ok(out)
        }
        Some(sz) => anyhow::bail!(
            "decimal needs {} bytes but the fixed size is {sz}",
            minimal.len()
        ),
    }
}

fn epoch(v: &Value, unit: i64) -> anyhow::Result<i64> {
    match v {
        Value::Number(n) => n.as_i64().context("not an integer timestamp"),
        Value::String(s) => {
            let t = chrono::DateTime::parse_from_rfc3339(s)
                .with_context(|| format!("`{s}` is not an RFC 3339 timestamp"))?;
            Ok(match unit {
                1_000 => t.timestamp_millis(),
                1_000_000 => t.timestamp_micros(),
                _ => t.timestamp_nanos_opt().context("timestamp out of range")?,
            })
        }
        other => anyhow::bail!("{other} is not a timestamp"),
    }
}

fn json_to_avro_in(
    schema: &Schema,
    v: &Value,
    path: &mut Vec<String>,
    names: &Names,
) -> anyhow::Result<AvroValue> {
    fn here(path: &[String]) -> String {
        if path.is_empty() {
            "$".to_string()
        } else {
            format!("$.{}", path.join("."))
        }
    }
    Ok(match (schema, v) {
        (Schema::Null, Value::Null) => AvroValue::Null,
        (Schema::Boolean, Value::Bool(b)) => AvroValue::Boolean(*b),
        (Schema::Int, Value::Number(n)) => AvroValue::Int(
            n.as_i64()
                .and_then(|x| i32::try_from(x).ok())
                .with_context(|| format!("{}: not an int", here(path)))?,
        ),
        (Schema::Long, Value::Number(n)) => AvroValue::Long(
            n.as_i64()
                .with_context(|| format!("{}: not a long", here(path)))?,
        ),
        (Schema::Float, Value::Number(n)) => {
            AvroValue::Float(n.as_f64().unwrap_or_default() as f32)
        }
        (Schema::Double, Value::Number(n)) => AvroValue::Double(n.as_f64().unwrap_or_default()),
        (Schema::String, Value::String(s)) => AvroValue::String(s.clone()),
        (Schema::Bytes, Value::String(s)) => AvroValue::Bytes(s.clone().into_bytes()),
        (Schema::Uuid(_), Value::String(s)) => AvroValue::String(s.clone()),
        (Schema::Enum(e), Value::String(s)) => {
            let i = e
                .symbols
                .iter()
                .position(|x| x == s)
                .with_context(|| format!("{}: `{s}` is not an enum symbol", here(path)))?;
            AvroValue::Enum(i as u32, s.clone())
        }
        (Schema::Array(a), Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, x) in items.iter().enumerate() {
                path.push(i.to_string());
                out.push(json_to_avro_in(&a.items, x, path, names)?);
                path.pop();
            }
            AvroValue::Array(out)
        }
        (Schema::Map(m), Value::Object(o)) => {
            let mut out = std::collections::HashMap::new();
            for (k, x) in o {
                path.push(k.clone());
                out.insert(k.clone(), json_to_avro_in(&m.types, x, path, names)?);
                path.pop();
            }
            AvroValue::Map(out)
        }
        (Schema::Record(r), Value::Object(o)) => {
            let mut fields = Vec::with_capacity(r.fields.len());
            for f in &r.fields {
                path.push(f.name.clone());
                let val = match o.get(&f.name) {
                    Some(x) => json_to_avro_in(&f.schema, x, path, names)?,
                    None => match &f.default {
                        Some(d) => json_to_avro_in(&f.schema, d, path, names)?,
                        None => anyhow::bail!("{}: required field is missing", here(path)),
                    },
                };
                path.pop();
                fields.push((f.name.clone(), val));
            }
            AvroValue::Record(fields)
        }
        (Schema::Union(u), x) => {
            for (i, variant) in u.variants().iter().enumerate() {
                if let Ok(val) = json_to_avro_in(variant, x, path, names) {
                    return Ok(AvroValue::Union(i as u32, Box::new(val)));
                }
            }
            anyhow::bail!("{}: value {x} matches no branch of the union", here(path))
        }
        (Schema::Ref { name }, x) => {
            let target = names
                .get(name)
                .with_context(|| format!("{}: unknown named type {name}", here(path)))?;
            json_to_avro_in(target, x, path, names)?
        }
        (Schema::Fixed(f), Value::String(s)) => {
            if s.len() != f.size {
                anyhow::bail!(
                    "{}: fixed {} needs {} bytes, got {}",
                    here(path),
                    f.name,
                    f.size,
                    s.len()
                );
            }
            AvroValue::Fixed(f.size, s.clone().into_bytes())
        }
        (Schema::Decimal(d), x) => {
            let n = unscaled(x, d.scale).with_context(|| here(path))?;
            let size = match &d.inner {
                apache_avro::schema::InnerDecimalSchema::Fixed(f) => Some(f.size),
                _ => {
                    let needed =
                        ((d.precision.get() as f64 * 10f64.log2() + 1.0) / 8.0).ceil() as usize;
                    Some(needed.max(twos_complement(n, None)?.len()))
                }
            };
            let bytes = twos_complement(n, size).with_context(|| here(path))?;
            AvroValue::Decimal(apache_avro::Decimal::new(bytes).with_context(|| here(path))?)
        }
        (Schema::Date, Value::String(s)) => {
            let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .with_context(|| format!("{}: `{s}` is not a date", here(path)))?;
            AvroValue::Date(
                (d - chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()).num_days() as i32,
            )
        }
        (Schema::Date, Value::Number(n)) => AvroValue::Date(
            n.as_i64()
                .and_then(|x| i32::try_from(x).ok())
                .with_context(|| here(path))?,
        ),
        (Schema::TimeMillis, Value::Number(n)) => AvroValue::TimeMillis(
            n.as_i64()
                .and_then(|x| i32::try_from(x).ok())
                .with_context(|| here(path))?,
        ),
        (Schema::TimeMicros, Value::Number(n)) => {
            AvroValue::TimeMicros(n.as_i64().with_context(|| here(path))?)
        }
        (Schema::TimestampMillis, x) => {
            AvroValue::TimestampMillis(epoch(x, 1_000).with_context(|| here(path))?)
        }
        (Schema::TimestampMicros, x) => {
            AvroValue::TimestampMicros(epoch(x, 1_000_000).with_context(|| here(path))?)
        }
        (Schema::TimestampNanos, x) => {
            AvroValue::TimestampNanos(epoch(x, 1_000_000_000).with_context(|| here(path))?)
        }
        (Schema::LocalTimestampMillis, x) => {
            AvroValue::LocalTimestampMillis(epoch(x, 1_000).with_context(|| here(path))?)
        }
        (Schema::LocalTimestampMicros, x) => {
            AvroValue::LocalTimestampMicros(epoch(x, 1_000_000).with_context(|| here(path))?)
        }
        (Schema::LocalTimestampNanos, x) => {
            AvroValue::LocalTimestampNanos(epoch(x, 1_000_000_000).with_context(|| here(path))?)
        }
        (s, x) => anyhow::bail!("{}: {x} does not fit Avro type {s:?}", here(path)),
    })
}

pub fn encode(schema: &Schema, value: AvroValue) -> anyhow::Result<Vec<u8>> {
    let resolved = value
        .resolve(schema)
        .context("value does not match the Avro schema")?;
    #[allow(deprecated)]
    let bytes = apache_avro::to_avro_datum(schema, resolved)?;
    Ok(bytes)
}

/// How long a failed schema lookup is answered from memory before the registry is asked again.
pub const SCHEMA_FAILURE_TTL: Duration = Duration::from_secs(30);
const SCHEMA_CACHE_ENTRIES: usize = 1024;

pub struct SchemaRegistry {
    base: String,
    http: reqwest::Client,
    auth: Option<BasicAuth>,
    cache: Mutex<HashMap<(String, [u8; 32]), i32>>,
    by_id: Mutex<HashMap<i32, Arc<Schema>>>,
    /// Schema ids whose lookup failed, with the time and the error, answered without a request until
    /// [`SCHEMA_FAILURE_TTL`] passes.
    failed: Mutex<HashMap<i32, (std::time::Instant, String)>>,
}

impl SchemaRegistry {
    pub fn new(base: &str) -> anyhow::Result<Self> {
        Self::with_options(base, &RegistryOptions::default())
    }

    pub fn with_options(base: &str, opts: &RegistryOptions) -> anyhow::Result<Self> {
        let base = base.trim_end_matches('/').to_string();
        if !base.starts_with("http://") && !base.starts_with("https://") {
            anyhow::bail!("schema registry URL must start with http:// or https://");
        }
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let from = attempt.previous().last();
                let same = from.is_some_and(|f| {
                    f.host_str() == attempt.url().host_str()
                        && (f.scheme() == attempt.url().scheme()
                            || attempt.url().scheme() == "https")
                });
                match same && attempt.previous().len() <= 3 {
                    true => attempt.follow(),
                    false => attempt.error("the schema registry redirects to another host"),
                }
            }));
        if let Some(ca) = &opts.ca_file {
            for c in read_ca_bundle(ca)? {
                http = http.add_root_certificate(reqwest::Certificate::from_der(c.as_ref())?);
            }
        }
        Ok(Self {
            base,
            http: http.build()?,
            auth: opts.auth.clone(),
            cache: Mutex::new(HashMap::new()),
            by_id: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
        })
    }

    /// The schema with this id, or the error of a recent failed lookup, without asking the registry;
    /// `None` when only the registry can answer.
    pub async fn cached(&self, id: i32) -> Option<Result<Arc<Schema>, String>> {
        if let Some(s) = self.by_id.lock().await.get(&id) {
            return Some(Ok(s.clone()));
        }
        let failed = self.failed.lock().await;
        match failed.get(&id) {
            Some((at, e)) if at.elapsed() < SCHEMA_FAILURE_TTL => Some(Err(e.clone())),
            _ => None,
        }
    }

    /// The Avro schema with this id (`GET /schemas/ids/{id}`), cached; a failure is cached for
    /// [`SCHEMA_FAILURE_TTL`]. Errors never contain the registry's response body.
    pub async fn schema(&self, id: i32) -> anyhow::Result<Arc<Schema>> {
        if let Some(r) = self.cached(id).await {
            return r.map_err(|e| anyhow::anyhow!("{e}"));
        }
        let r = self.fetch_schema(id).await;
        if let Err(e) = &r {
            let mut failed = self.failed.lock().await;
            if failed.len() >= SCHEMA_CACHE_ENTRIES {
                failed.retain(|_, (at, _)| at.elapsed() < SCHEMA_FAILURE_TTL);
                if failed.len() >= SCHEMA_CACHE_ENTRIES {
                    failed.clear();
                }
            }
            failed.insert(id, (std::time::Instant::now(), e.to_string()));
        }
        r
    }

    async fn fetch_schema(&self, id: i32) -> anyhow::Result<Arc<Schema>> {
        let mut req = self.http.get(format!("{}/schemas/ids/{id}", self.base));
        if let Some(a) = &self.auth {
            req = req.basic_auth(&a.username, Some(&a.password));
        }
        let resp = req.send().await.context("schema registry is unreachable")?;
        let status = resp.status();
        let body = registry_answer(resp).await?;
        if !status.is_success() {
            tracing::debug!(%status, schema_id = id, body = %body, "schema registry refused a schema lookup");
            anyhow::bail!("schema registry returned {status} for schema id {id}");
        }
        if let Some(t) = body.get("schemaType").and_then(Value::as_str)
            && !t.eq_ignore_ascii_case("AVRO")
        {
            anyhow::bail!("schema {id} is {t}, not Avro");
        }
        let text = body
            .get("schema")
            .and_then(Value::as_str)
            .context("schema registry response has no schema")?;
        let schema =
            Arc::new(Schema::parse_str(text).context("the registered schema is not valid Avro")?);
        let mut cache = self.by_id.lock().await;
        if cache.len() >= SCHEMA_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(id, schema.clone());
        Ok(schema)
    }

    pub async fn register(&self, subject: &str, schema: &str) -> anyhow::Result<i32> {
        use sha2::{Digest, Sha256};
        let url = self.versions_url(subject)?;
        let key = (
            subject.to_string(),
            <[u8; 32]>::from(Sha256::digest(schema.as_bytes())),
        );
        if let Some(id) = self.cache.lock().await.get(&key) {
            return Ok(*id);
        }
        let mut req = self
            .http
            .post(&url)
            .header("content-type", "application/vnd.schemaregistry.v1+json")
            .json(&serde_json::json!({"schema": schema}));
        if let Some(a) = &self.auth {
            req = req.basic_auth(&a.username, Some(&a.password));
        }
        let resp = req.send().await.context("schema registry is unreachable")?;
        let status = resp.status();
        let body = registry_answer(resp).await?;
        if !status.is_success() {
            tracing::debug!(%status, subject, body = %body, "schema registry refused a registration");
            anyhow::bail!("schema registry returned {status} for subject {subject}");
        }
        let id = body
            .get("id")
            .and_then(|v| v.as_i64())
            .context("schema registry response has no id")? as i32;
        let mut cache = self.cache.lock().await;
        if cache.len() >= SCHEMA_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, id);
        Ok(id)
    }

    /// `{base}/subjects/{subject}/versions`, checked to be exactly that path after the URL is parsed: a
    /// subject of `.` or `..` would otherwise be a dot segment that moves the request elsewhere.
    fn versions_url(&self, subject: &str) -> anyhow::Result<String> {
        let url = format!(
            "{}/subjects/{}/versions",
            self.base,
            escape_subject(subject)
        );
        let parsed = reqwest::Url::parse(&url).context("the registry URL is invalid")?;
        let expected = format!(
            "{}/subjects/{}/versions",
            reqwest::Url::parse(&self.base)
                .context("the registry URL is invalid")?
                .path()
                .trim_end_matches('/'),
            escape_subject(subject)
        );
        if subject.is_empty() || parsed.path() != expected {
            anyhow::bail!("the schema subject is not valid");
        }
        Ok(url)
    }

    /// Registrations remembered in memory (at most [`SCHEMA_CACHE_ENTRIES`]).
    #[doc(hidden)]
    pub async fn registered_entries(&self) -> usize {
        self.cache.lock().await.len()
    }
}

/// Limits what apache-avro allocates while decoding to `max_body_bytes` (at least 64 KiB), so a few bytes
/// that declare a huge string, bytes value or array fail instead of allocating. The limit is process-wide and
/// set once; the first call wins. Returns the limit in force.
pub fn limit_decode_allocation(max_body_bytes: usize) -> usize {
    apache_avro::util::max_allocation_bytes(max_body_bytes.max(64 * 1024))
}

/// Bytes one answer of the schema registry may have.
const MAX_REGISTRY_ANSWER: usize = 4 * 1024 * 1024;

/// The JSON body of a registry answer; `null` when it is not JSON.
async fn registry_answer(mut resp: reqwest::Response) -> anyhow::Result<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("reading the schema registry answer failed")?
    {
        if body.len() + chunk.len() > MAX_REGISTRY_ANSWER {
            anyhow::bail!("the schema registry answer is larger than {MAX_REGISTRY_ANSWER} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Percent-encodes everything but unreserved characters, so a subject (an MQTT topic, say) stays one path segment.
fn escape_subject(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The schema id of a Confluent-framed value (magic byte 0, then the id).
pub fn confluent_schema_id(bytes: &[u8]) -> Option<i32> {
    if bytes.len() > 5 && bytes[0] == 0 {
        Some(i32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]))
    } else {
        None
    }
}

/// Named types of a schema by full name, for resolving references.
fn named_types<'a>(s: &'a Schema, out: &mut HashMap<String, &'a Schema>, depth: usize) {
    if depth > 64 {
        return;
    }
    match s {
        Schema::Record(r) => {
            if out.insert(r.name.fullname(None), s).is_none() {
                for f in &r.fields {
                    named_types(&f.schema, out, depth + 1);
                }
            }
        }
        Schema::Fixed(f) => {
            out.insert(f.name.fullname(None), s);
        }
        Schema::Array(a) => named_types(&a.items, out, depth + 1),
        Schema::Map(m) => named_types(&m.types, out, depth + 1),
        Schema::Union(u) => u
            .variants()
            .iter()
            .for_each(|v| named_types(v, out, depth + 1)),
        _ => {}
    }
}

/// Whether a value of the schema can take zero bytes: `null`, a `fixed` of size 0, or a record
/// made only of such fields.
fn zero_size(s: &Schema, names: &HashMap<String, &Schema>, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match s {
        Schema::Null => true,
        Schema::Fixed(f) => f.size == 0,
        Schema::Record(r) => r
            .fields
            .iter()
            .all(|f| zero_size(&f.schema, names, depth + 1)),
        Schema::Ref { name } => names
            .get(&name.fullname(None))
            .is_some_and(|t| zero_size(t, names, depth + 1)),
        _ => false,
    }
}

/// Whether the schema has an array of zero-size items. Such an array may hold any number of items
/// in a few bytes, and nested ones multiply, so a small message could decode into gigabytes.
fn zero_size_items(
    s: &Schema,
    names: &HashMap<String, &Schema>,
    seen: &mut Vec<String>,
    depth: usize,
) -> bool {
    if depth > 64 {
        return true;
    }
    match s {
        Schema::Array(a) => {
            zero_size(&a.items, names, depth + 1)
                || zero_size_items(&a.items, names, seen, depth + 1)
        }
        Schema::Map(m) => zero_size_items(&m.types, names, seen, depth + 1),
        Schema::Union(u) => u
            .variants()
            .iter()
            .any(|v| zero_size_items(v, names, seen, depth + 1)),
        Schema::Record(r) => {
            let n = r.name.fullname(None);
            if seen.contains(&n) {
                return false;
            }
            seen.push(n);
            r.fields
                .iter()
                .any(|f| zero_size_items(&f.schema, names, seen, depth + 1))
        }
        Schema::Ref { name } => match names.get(&name.fullname(None)) {
            Some(t) => zero_size_items(t, names, seen, depth + 1),
            None => false,
        },
        _ => false,
    }
}

/// Whether a named type refers to itself. The decoder recurses once per nesting level without a
/// limit, so a small message of such a type could overflow the stack.
fn recursive(
    s: &Schema,
    names: &HashMap<String, &Schema>,
    path: &mut Vec<String>,
    depth: usize,
) -> bool {
    if depth > 64 {
        return true;
    }
    match s {
        Schema::Array(a) => recursive(&a.items, names, path, depth + 1),
        Schema::Map(m) => recursive(&m.types, names, path, depth + 1),
        Schema::Union(u) => u
            .variants()
            .iter()
            .any(|v| recursive(v, names, path, depth + 1)),
        Schema::Record(r) => {
            path.push(r.name.fullname(None));
            let found = r
                .fields
                .iter()
                .any(|f| recursive(&f.schema, names, path, depth + 1));
            path.pop();
            found
        }
        Schema::Ref { name } => {
            let n = name.fullname(None);
            if path.contains(&n) {
                return true;
            }
            match names.get(&n) {
                Some(t) => recursive(t, names, path, depth + 1),
                None => false,
            }
        }
        _ => false,
    }
}

pub fn decode_avro(schema: &Schema, bytes: &[u8]) -> anyhow::Result<Value> {
    let mut names = HashMap::new();
    named_types(schema, &mut names, 0);
    if recursive(schema, &names, &mut Vec::new(), 0) {
        anyhow::bail!("the schema is recursive, which FastMock does not decode");
    }
    if zero_size_items(schema, &names, &mut Vec::new(), 0) {
        anyhow::bail!(
            "the schema has an array of items that take no bytes (null, fixed of size 0 or such records), which FastMock does not decode"
        );
    }
    let body = if bytes.len() > 5 && bytes[0] == 0 {
        &bytes[5..]
    } else {
        bytes
    };
    #[allow(deprecated)]
    let v = apache_avro::from_avro_datum(schema, &mut &body[..], None)
        .context("the value is not valid Avro for the schema")?;
    apache_avro::from_value::<Value>(&v).context("the Avro value cannot be represented as JSON")
}

#[derive(Clone, Debug)]
pub struct ConsumedRecord {
    pub partition: i32,
    pub offset: i64,
    pub key: Option<Vec<u8>>,
    pub value: Option<Vec<u8>>,
    pub headers: BTreeMap<String, Vec<u8>>,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartFrom {
    Latest,
    Earliest,
}

pub struct TopicCursor {
    topic: String,
    positions: Vec<(Arc<PartitionClient>, i64)>,
}

#[derive(Clone, Debug, Default)]
pub struct KafkaSettings {
    pub bootstrap: Vec<String>,
    pub client_id: String,
    pub security: KafkaSecurity,
    /// Create missing topics on first publish instead of failing.
    pub create_topics: Option<TopicCreation>,
}

/// Settings for topics created on first publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopicCreation {
    pub partitions: i32,
    /// `-1` lets the broker apply `default.replication.factor`.
    pub replication: i16,
}

impl Default for TopicCreation {
    fn default() -> Self {
        Self {
            partitions: 1,
            replication: -1,
        }
    }
}

/// Topics one process creates on first publish; their names may come from templates.
const MAX_CREATED_TOPICS: usize = 1000;

pub struct KafkaPublisher {
    client: Client,
    create_topics: Option<TopicCreation>,
    created: AtomicUsize,
    partitions: Mutex<HashMap<String, i32>>,
    clients: Mutex<HashMap<(String, i32), Arc<PartitionClient>>>,
}

impl KafkaPublisher {
    pub async fn connect(s: &KafkaSettings) -> anyhow::Result<Self> {
        let b = s
            .security
            .apply(ClientBuilder::new(s.bootstrap.clone()).client_id(s.client_id.clone()))?;
        let client = tokio::time::timeout(Duration::from_secs(15), b.build())
            .await
            .context("connecting to Kafka timed out")??;
        Ok(Self {
            client,
            create_topics: s.create_topics,
            created: AtomicUsize::new(0),
            partitions: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        })
    }

    async fn partition_count(&self, topic: &str) -> anyhow::Result<i32> {
        if let Some(n) = self.partitions.lock().await.get(topic) {
            return Ok(*n);
        }
        let found = self
            .client
            .list_topics()
            .await?
            .into_iter()
            .find(|t| t.name == topic)
            .map(|t| t.partitions.len() as i32);
        let n = match (found, self.create_topics) {
            (Some(n), _) => n,
            (None, Some(c)) => {
                if self.created.load(Ordering::Relaxed) >= MAX_CREATED_TOPICS {
                    anyhow::bail!(
                        "Kafka topic {topic} does not exist and this process already created {MAX_CREATED_TOPICS} topics"
                    );
                }
                let n = self.create_topic(topic, c).await?;
                self.created.fetch_add(1, Ordering::Relaxed);
                n
            }
            (None, None) => anyhow::bail!(
                "Kafka topic {topic} does not exist (set FASTMOCK_KAFKA_CREATE_TOPICS=true to create it)"
            ),
        };
        self.partitions.lock().await.insert(topic.to_string(), n);
        Ok(n)
    }

    async fn create_topic(&self, topic: &str, c: TopicCreation) -> anyhow::Result<i32> {
        let controller = self.client.controller_client()?;
        match controller
            .create_topic(topic.to_string(), c.partitions, c.replication, 30_000)
            .await
        {
            Ok(()) => tracing::info!(
                topic,
                partitions = c.partitions,
                replication = c.replication,
                "created Kafka topic"
            ),
            Err(e) if e.to_string().contains("TopicAlreadyExists") => {}
            Err(e) => return Err(e).with_context(|| format!("creating Kafka topic {topic}")),
        }
        for _ in 0..20 {
            if let Some(t) = self
                .client
                .list_topics()
                .await?
                .into_iter()
                .find(|t| t.name == topic)
                && !t.partitions.is_empty()
            {
                return Ok(t.partitions.len() as i32);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("Kafka topic {topic} was created but its metadata did not appear")
    }

    async fn partition_client(
        &self,
        topic: &str,
        partition: i32,
    ) -> anyhow::Result<Arc<PartitionClient>> {
        let key = (topic.to_string(), partition);
        if let Some(c) = self.clients.lock().await.get(&key) {
            return Ok(c.clone());
        }
        let c = Arc::new(
            self.client
                .partition_client(topic.to_string(), partition, UnknownTopicHandling::Retry)
                .await?,
        );
        self.clients.lock().await.insert(key, c.clone());
        Ok(c)
    }

    pub async fn publish(
        &self,
        topic: &str,
        key: Option<Vec<u8>>,
        value: Vec<u8>,
        headers: BTreeMap<String, Vec<u8>>,
    ) -> anyhow::Result<(i32, i64)> {
        let n = self.partition_count(topic).await?;
        let p = partition_for(key.as_deref(), n);
        let pc = self.partition_client(topic, p).await?;
        let record = Record {
            key,
            value: Some(value),
            headers,
            timestamp: chrono::Utc::now(),
        };
        let res = pc.produce(vec![record], Compression::NoCompression).await?;
        Ok((p, res.first().copied().unwrap_or(-1)))
    }

    pub async fn cursor(&self, topic: &str, from: StartFrom) -> anyhow::Result<TopicCursor> {
        let n = self.partition_count(topic).await?;
        let mut positions = Vec::with_capacity(n as usize);
        for p in 0..n {
            let pc = self.partition_client(topic, p).await?;
            let at = match from {
                StartFrom::Latest => OffsetAt::Latest,
                StartFrom::Earliest => OffsetAt::Earliest,
            };
            let offset = pc.get_offset(at).await?;
            positions.push((pc, offset));
        }
        Ok(TopicCursor {
            topic: topic.to_string(),
            positions,
        })
    }

    pub async fn consume(
        &self,
        cursor: &mut TopicCursor,
        max_records: usize,
        max_record_bytes: i32,
        wait: Duration,
    ) -> anyhow::Result<Vec<ConsumedRecord>> {
        let deadline = tokio::time::Instant::now() + wait;
        let mut out = Vec::new();
        let per_poll =
            (wait.as_millis() as i32 / cursor.positions.len().max(1) as i32).clamp(10, 500);
        while out.len() < max_records && tokio::time::Instant::now() < deadline {
            for (pc, offset) in cursor.positions.iter_mut() {
                if out.len() >= max_records {
                    break;
                }
                let (records, _hwm) = pc
                    .fetch_records(*offset, 1..max_record_bytes.max(1024), per_poll)
                    .await
                    .with_context(|| format!("fetching from {}", cursor.topic))?;
                for r in records {
                    if r.offset < *offset {
                        continue;
                    }
                    if out.len() >= max_records {
                        break;
                    }
                    *offset = r.offset + 1;
                    out.push(ConsumedRecord {
                        partition: pc.partition(),
                        offset: r.offset,
                        key: r.record.key,
                        value: r.record.value,
                        headers: r.record.headers,
                        timestamp: r.record.timestamp,
                    });
                }
            }
        }
        Ok(out)
    }

    pub async fn ensure_topics(
        &self,
        topics: &[String],
        partitions: i32,
        replication: i16,
    ) -> anyhow::Result<Vec<String>> {
        let existing: Vec<String> = self
            .client
            .list_topics()
            .await?
            .into_iter()
            .map(|t| t.name)
            .collect();
        let controller = self.client.controller_client()?;
        let mut created = vec![];
        for t in topics {
            if existing.contains(t) {
                continue;
            }
            match controller
                .create_topic(t.clone(), partitions, replication, 30_000)
                .await
            {
                Ok(()) => created.push(t.clone()),
                Err(e) => tracing::warn!(topic = %t, error = %e, "creating Kafka topic failed"),
            }
        }
        Ok(created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_schema_lookups_are_cached_and_do_not_echo_the_body() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                h.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = c.read(&mut buf).await;
                    let body = r#"{"error_code":40403,"message":"internal registry detail"}"#;
                    let _ = c
                        .write_all(
                            format!(
                                "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        let r = SchemaRegistry::new(&format!("http://{addr}")).unwrap();
        let e1 = r.schema(7).await.unwrap_err().to_string();
        let e2 = r.schema(7).await.unwrap_err().to_string();
        assert!(e1.contains("404"), "{e1}");
        assert!(!e1.contains("internal registry detail"), "{e1}");
        assert_eq!(e1, e2);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the failure is answered from memory"
        );
        assert!(r.cached(7).await.unwrap().is_err());
        assert!(r.cached(8).await.is_none());
    }

    #[test]
    fn logical_types_and_named_references() {
        let schema = Schema::parse_str(r#"{"type":"record","name":"Order","namespace":"x","fields":[
            {"name":"at","type":{"type":"long","logicalType":"timestamp-millis"}},
            {"name":"day","type":{"type":"int","logicalType":"date"}},
            {"name":"amount","type":{"type":"bytes","logicalType":"decimal","precision":10,"scale":2}},
            {"name":"code","type":{"type":"fixed","name":"Code","size":3}},
            {"name":"again","type":"Code"}]}"#).unwrap();
        let v = json_to_avro(
            &schema,
            &serde_json::json!({"at": "2026-11-19T00:00:00Z", "day": "2026-11-19",
            "amount": "-12.5", "code": "abc", "again": "xyz"}),
        )
        .unwrap();
        let bytes = encode(&schema, v).unwrap();
        assert!(!bytes.is_empty());
        assert_eq!(twos_complement(-1250, None).unwrap(), vec![0xfb, 0x1e]);
        assert_eq!(twos_complement(128, Some(4)).unwrap(), vec![0, 0, 0, 0x80]);
    }

    #[test]
    #[allow(deprecated)]
    fn murmur2_matches_kafka() {
        assert_eq!(murmur2(b"21"), -973932308);
        assert_eq!(murmur2(b"foobar"), -790332482);
        assert_eq!(murmur2(b"a-little-bit-long-string"), -985981536);
        assert_eq!(murmur2(b"a-little-bit-longer-string"), -1486304829);
        assert_eq!(
            murmur2(b"lkjh234lh9fiuh90y23oiuhsafujhadof229phr9h19h89h8"),
            -58897971
        );
        assert_eq!(murmur2(b"abc"), 479470107);
    }

    #[test]
    #[allow(deprecated)]
    fn frames_and_schemas() {
        assert_eq!(confluent_frame(7, &[1, 2]), vec![0, 0, 0, 0, 7, 1, 2]);
        let s = serde_json::json!({"type": "record", "name": "Hexagon", "fields": [{"name": "h3Cell", "type": ["null", "string"], "default": null}]});
        let j = with_java_strings(&s);
        assert_eq!(
            j["fields"][0]["type"][1],
            serde_json::json!({"type": "string", "avro.java.string": "String"})
        );
        let schema = Schema::parse(j).unwrap();
        let v = AvroValue::Record(vec![(
            "h3Cell".into(),
            AvroValue::Union(1, Box::new(AvroValue::String("8a1f".into()))),
        )]);
        let bytes = encode(&schema, v).unwrap();
        assert_eq!(bytes, vec![2, 8, b'8', b'a', b'1', b'f']);
        let back = apache_avro::from_avro_datum(&schema, &mut &bytes[..], None).unwrap();
        assert!(matches!(back, AvroValue::Record(_)));
    }

    #[test]
    #[allow(deprecated)]
    fn json_values_follow_the_schema() {
        let schema = Schema::parse(
            serde_json::json!({"type": "record", "name": "E", "fields": [
            {"name": "msisdn", "type": "string"},
            {"name": "amount", "type": ["null", "long"], "default": null},
            {"name": "kind", "type": {"type": "enum", "name": "K", "symbols": ["A", "B"]}},
            {"name": "tags", "type": {"type": "array", "items": "string"}},
            {"name": "ratio", "type": "double"}]}),
        )
        .unwrap();
        let v = json_to_avro(&schema, &serde_json::json!({"msisdn": "380", "amount": 15, "kind": "B", "tags": ["x"], "ratio": 0.5})).unwrap();
        let bytes = encode(&schema, v).unwrap();
        let back = apache_avro::from_avro_datum(&schema, &mut &bytes[..], None).unwrap();
        assert_eq!(
            apache_avro::from_value::<serde_json::Value>(&back).unwrap(),
            serde_json::json!({"msisdn": "380", "amount": 15, "kind": "B", "tags": ["x"], "ratio": 0.5})
        );
        assert!(
            json_to_avro(&schema, &serde_json::json!({"amount": 1}))
                .unwrap_err()
                .to_string()
                .contains("$.msisdn")
        );
        let defaults = json_to_avro(
            &schema,
            &serde_json::json!({"msisdn": "1", "kind": "A", "tags": [], "ratio": 1}),
        )
        .unwrap();
        assert!(
            matches!(defaults, AvroValue::Record(ref f) if f[1].1 == AvroValue::Union(0, Box::new(AvroValue::Null)))
        );
    }

    #[test]
    fn subjects_stay_one_path_segment() {
        assert_eq!(escape_subject("orders.events-value"), "orders.events-value");
        assert_eq!(
            escape_subject("devices/d1/state-value"),
            "devices%2Fd1%2Fstate-value"
        );
        assert_eq!(escape_subject("../x y?"), "..%2Fx%20y%3F");
    }

    #[test]
    fn decodes_framed_and_raw_avro() {
        let schema = Schema::parse(serde_json::json!({"type": "record", "name": "E", "fields": [
            {"name": "id", "type": "long"}, {"name": "note", "type": ["null", "string"], "default": null}]}))
        .unwrap();
        let v = json_to_avro(&schema, &serde_json::json!({"id": 7, "note": "x"})).unwrap();
        let raw = encode(&schema, v).unwrap();
        let framed = confluent_frame(3, &raw);
        let expected = serde_json::json!({"id": 7, "note": "x"});
        assert_eq!(decode_avro(&schema, &framed).unwrap(), expected);
        assert_eq!(decode_avro(&schema, &raw).unwrap(), expected);
        assert_eq!(confluent_schema_id(&framed), Some(3));
        assert_eq!(confluent_schema_id(b"{}"), None);
        assert!(decode_avro(&schema, &[0, 0, 0, 0, 1, 0xff]).is_err());
    }

    #[test]
    fn partitions() {
        assert_eq!(partition_for(Some(b"21"), 1), 0);
        let p = partition_for(Some(b"21"), 12);
        assert_eq!(p, ((-973932308i32) & 0x7fffffff) % 12);
        for _ in 0..50 {
            assert!((0..3).contains(&partition_for(None, 3)));
        }
    }
}
