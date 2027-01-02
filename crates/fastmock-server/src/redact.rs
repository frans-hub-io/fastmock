//! Redaction of secrets in recorded, shown and logged data. [`Redactor`] is the one place that decides
//! which names and values are secret; the journal, the callbacks list, generated stubs, the masking of
//! stubs for viewers, the audit log, contract excerpts and logs all use it. It is built from
//! `FASTMOCK_REDACT_HEADERS` and `FASTMOCK_REDACT_JSON_KEYS` (defaults in
//! [`crate::config::DEFAULT_REDACT_HEADERS`] and [`crate::config::DEFAULT_REDACT_KEYS`]); registered
//! literal values come from the platform crate `franshub-redact`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use fastmock_core::{BodyMatcher, StringMatcher};
use regex::Regex;
use serde_json::Value;

pub use franshub_redact::{MASK, MAX_LITERALS, MIN_LITERAL_LEN, truncate};

/// Levels of data inside data (JSON text in a JSON string, a URL in a query parameter) that are masked.
const MAX_DEPTH: u8 = 4;
/// Longest text matcher that is rebuilt as a pattern around its masked values.
const MAX_PATTERN_BYTES: usize = 8 * 1024;
/// In `equalToJson`: the element must be present, with any value.
const ANY_VALUE: &str = "${json-unit.ignore}";

/// `Authorization` schemes that stay readable in front of a masked value.
const SCHEMES: &[&str] = &[
    "apikey",
    "aws4-hmac-sha256",
    "basic",
    "bearer",
    "digest",
    "dpop",
    "hmac",
    "hoba",
    "mutual",
    "negotiate",
    "ntlm",
    "oauth",
    "signature",
    "token",
];

/// Masks secrets in headers, URLs, queries and bodies.
pub struct Redactor {
    headers: HashSet<String>,
    keys: HashSet<String>,
    literals: franshub_redact::Redactor,
}

fn normalize(k: &str) -> String {
    k.chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

impl Redactor {
    /// A redactor for these header names and keys.
    pub fn new(headers: &[impl AsRef<str>], keys: &[impl AsRef<str>]) -> Self {
        Self {
            headers: headers
                .iter()
                .map(|h| h.as_ref().trim().to_ascii_lowercase())
                .collect(),
            keys: keys
                .iter()
                .map(|k| normalize(k.as_ref().trim()))
                .filter(|k| !k.is_empty())
                .collect(),
            literals: franshub_redact::Redactor::new(&[] as &[&str], &[] as &[&str]),
        }
    }

    /// Registers a secret value that is masked wherever it appears verbatim.
    pub fn register_literal(&self, value: &str) -> Result<(), String> {
        self.literals.register_literal(value)
    }

    /// Masks registered literals in text.
    pub fn scrub<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.literals.scrub(text)
    }

    /// Whether a header is masked: a configured name, `X-` and a sensitive key, or a name that contains
    /// a word for a credential, in any spelling (`X-Client-Secret`, `X-ClientSecret`).
    pub fn sensitive_header(&self, name: &str) -> bool {
        let h = name.trim().to_ascii_lowercase();
        if self.headers.contains(&h) || self.sensitive_key(h.strip_prefix("x-").unwrap_or(&h)) {
            return true;
        }
        let limit = h.starts_with("ratelimit-") || h.starts_with("x-ratelimit-");
        [
            "secret",
            "password",
            "passwd",
            "passphrase",
            "signature",
            "hmac",
            "credential",
            "authorization",
        ]
        .iter()
        .any(|w| h.contains(w))
            || (!limit && h.contains("token"))
            || h.split(['-', '_', '.'])
                .any(|p| matches!(p, "sig" | "key" | "keys" | "pwd"))
            || ["apikey", "accesskey", "privatekey", "secretkey", "authkey"]
                .iter()
                .any(|w| h.contains(w))
    }

    /// Whether a JSON key, query parameter or form field is masked. Each part of a nested name counts
    /// (`user[password]`, `user.password`).
    pub fn sensitive_key(&self, k: &str) -> bool {
        self.keys.contains(&normalize(k.trim()))
            || (k.contains(['[', '.', '/', ':', '$', '@'])
                && k.split(['[', ']', '.', '/', ':', '$', '@'])
                    .any(|p| !p.is_empty() && self.keys.contains(&normalize(p.trim()))))
    }

    /// A header value that may be stored or shown.
    pub fn header_value(&self, name: &str, value: &str) -> String {
        if self.sensitive_header(name) {
            return mask_auth(value);
        }
        let value = self.scrub(value);
        match name.trim().to_ascii_lowercase().as_str() {
            "location" | "content-location" | "referer" => self.url(&value),
            _ => self.mask_text(&value),
        }
    }

    /// Headers with lowercase names, sensitive values masked (keeping an auth scheme such as
    /// `Bearer`), secrets inside other values masked and repeated headers joined with `, `.
    pub fn headers<'a>(
        &self,
        headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> BTreeMap<String, String> {
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in headers {
            let v = self.header_value(k, v);
            out.entry(k.to_ascii_lowercase())
                .and_modify(|e| {
                    e.push_str(", ");
                    e.push_str(&v);
                })
                .or_insert(v);
        }
        out
    }

    /// A query string or form body with the values of sensitive parameters masked.
    pub fn query(&self, raw: &str) -> String {
        self.query_at(&self.scrub(raw), 0)
    }

    fn query_at(&self, raw: &str, depth: u8) -> String {
        let mut out = String::with_capacity(raw.len());
        for (i, p) in raw.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            match p.split_once('=') {
                Some((k, v)) => {
                    out.push_str(k);
                    out.push('=');
                    out.push_str(&self.param(k, v, depth));
                }
                None => out.push_str(p),
            }
        }
        out
    }

    /// The value of a parameter as it may be shown; a readable value may hold another URL or document.
    fn param<'a>(&self, name: &str, value: &'a str, depth: u8) -> Cow<'a, str> {
        if self.sensitive_key(&percent_decode(name)) {
            return Cow::Borrowed(MASK);
        }
        if !value.contains('%') {
            return self.mask_at(value, depth + 1);
        }
        let plain = percent_decode(value);
        match self.mask_at(&plain, depth + 1) {
            Cow::Borrowed(_) => Cow::Borrowed(value),
            Cow::Owned(masked) => Cow::Owned(
                url::form_urlencoded::byte_serialize(masked.as_bytes()).collect::<String>(),
            ),
        }
    }

    /// A path with registered literals and sensitive matrix parameters (`/a;token=x`) masked.
    pub fn path(&self, path: &str) -> String {
        let path = self.scrub(path);
        if !path.contains(';') {
            return path.into_owned();
        }
        path.split('/')
            .map(|seg| {
                seg.split(';')
                    .enumerate()
                    .map(|(i, p)| match p.split_once('=') {
                        Some((k, _)) if i > 0 && self.sensitive_key(&percent_decode(k)) => {
                            format!("{k}={MASK}")
                        }
                        _ => p.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(";")
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// A URL (or a template or relative form of one) with its user info and the sensitive parameters of
    /// its path, query and fragment masked.
    pub fn url(&self, url: &str) -> String {
        static USER_INFO: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^(\s*(?:[^/?#\s]*:)?//)[^/?#]*@").expect("static regex"));
        let url = self.scrub(url);
        // `#` also opens a template block; a URL with one is masked as if it had no fragment.
        let (rest, fragment) = match url.split_once('#') {
            Some((r, f)) if !url.contains("{{#") => (r, Some(f)),
            _ => (&*url, None),
        };
        let (base, query) = match rest.split_once('?') {
            Some((b, q)) => (b, Some(q)),
            None => (rest, None),
        };
        let base = USER_INFO.replace(base, |c: &regex::Captures| format!("{}{MASK}@", &c[1]));
        let mut out = self.path(&base);
        if let Some(q) = query {
            out.push('?');
            out.push_str(&self.query_at(q, 0));
        }
        if let Some(f) = fragment {
            out.push('#');
            match f.split_once('?') {
                Some((route, q)) => {
                    out.push_str(&self.query_at(route, 0));
                    out.push('?');
                    out.push_str(&self.query_at(q, 0));
                }
                None => out.push_str(&self.query_at(f, 0)),
            }
        }
        out
    }

    /// Masks the values of sensitive keys in a JSON value, at any depth, and secrets inside its strings.
    pub fn json(&self, v: &mut Value) {
        match v {
            Value::Object(m) => {
                for (k, x) in m.iter_mut() {
                    if self.sensitive_key(k) {
                        *x = Value::String(MASK.into());
                    } else {
                        self.json(x);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.json(x)),
            Value::String(s) => {
                if let Cow::Owned(masked) = self.mask_at(s, 1) {
                    *s = masked;
                }
            }
            _ => {}
        }
    }

    /// Masks secrets in text that may hold JSON, XML, multipart or form data or URLs, keeping the rest
    /// of the text as it is.
    pub fn mask_text(&self, text: &str) -> String {
        self.mask_at(text, 0).into_owned()
    }

    fn mask_at<'a>(&self, text: &'a str, depth: u8) -> Cow<'a, str> {
        static USER_INFO: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"\b([A-Za-z][A-Za-z0-9+.\-]*://)[^\s/?#"'<>\\]*@"#).expect("static regex")
        });
        if depth > MAX_DEPTH {
            return Cow::Borrowed(text);
        }
        if form_like(text) {
            return changed(text, self.query_at(text, depth));
        }
        let mut out = Cow::Borrowed(text);
        if text.contains('"') {
            step(&mut out, |t| self.json_text(t, depth));
        }
        if text.contains("isposition") || text.contains("ISPOSITION") {
            step(&mut out, |t| self.multipart_text(t));
        }
        if text.trim_start().starts_with('<') {
            step(&mut out, |t| self.xml_text(t));
        }
        if text.contains(':') && text.contains(['"', '\'']) {
            step(&mut out, |t| self.assignments(t));
        }
        if text.contains('=') {
            step(&mut out, |t| self.params(t, depth));
        }
        if text.contains("://") && text.contains('@') {
            step(&mut out, |t| match USER_INFO.is_match(t) {
                true => Some(
                    USER_INFO
                        .replace_all(t, |c: &regex::Captures| format!("{}{MASK}@", &c[1]))
                        .into_owned(),
                ),
                false => None,
            });
        }
        out
    }

    /// Masks `"key": value` pairs, whole objects and arrays included, in JSON that may be cut off or
    /// broken, and looks into strings that hold another document.
    fn json_text(&self, text: &str, depth: u8) -> Option<String> {
        let b = text.as_bytes();
        let mut out = String::new();
        let mut copied = 0;
        let mut i = 0;
        while let Some(start) = b[i..].iter().position(|c| *c == b'"').map(|n| n + i) {
            let (end, closed) = string_end(b, start);
            let next = skip_space(b, end);
            if closed && b.get(next) == Some(&b':') {
                let key = decode_string(&text[start..end]);
                let value = skip_space(b, next + 1);
                if self.sensitive_key(&key) {
                    let stop = value_end(b, value);
                    if stop > value && &text[value..stop] != "null" {
                        out.push_str(&text[copied..value]);
                        out.push_str(&format!("\"{MASK}\""));
                        copied = stop;
                    }
                    i = stop;
                } else {
                    i = value;
                }
                continue;
            }
            if closed && !matches!(b.get(next), None | Some(b',' | b'}' | b']')) {
                // Not a JSON string: the closing quote may open the next one.
                i = end - 1;
                continue;
            }
            let plain = decode_string(&text[start..end]);
            if let Cow::Owned(masked) = self.mask_at(&plain, depth + 1) {
                out.push_str(&text[copied..start]);
                out.push_str(&Value::String(masked).to_string());
                copied = end;
            }
            i = end;
        }
        if copied == 0 {
            return None;
        }
        out.push_str(&text[copied..]);
        Some(out)
    }

    /// Masks the content of multipart parts with a sensitive name.
    fn multipart_text(&self, text: &str) -> Option<String> {
        static PART: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(?i)content-disposition:[^\r\n]*\bname=(?:"([^"\r\n]{1,256})"|([^;\s"]{1,256}))[^\r\n]*\r?\n(?:[^\r\n]+\r?\n)*\r?\n"#,
            )
            .expect("static regex")
        });
        let mut out = String::new();
        let mut copied = 0;
        for c in PART.captures_iter(text) {
            let whole = c.get(0)?;
            let name = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
            if whole.start() < copied || !self.sensitive_key(name) {
                continue;
            }
            let rest = &text[whole.end()..];
            let len = [rest.find("\r\n--"), rest.find("\n--")]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(rest.len());
            out.push_str(&text[copied..whole.end()]);
            out.push_str(MASK);
            copied = whole.end() + len;
        }
        if copied == 0 {
            return None;
        }
        out.push_str(&text[copied..]);
        Some(out)
    }

    /// Masks sensitive XML attributes and the whole content of sensitive elements.
    fn xml_text(&self, text: &str) -> Option<String> {
        static TAG: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"<([A-Za-z_][\w.:\-]*)((?:\s(?:[^<>"']|"[^"]*"|'[^']*')*)?)>"#)
                .expect("static regex")
        });
        static ATTR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(\s([A-Za-z_][\w.:\-]*)\s*=\s*)("[^"]*"|'[^']*')"#).expect("static regex")
        });
        let mut out = String::new();
        let mut copied = 0;
        let mut at = 0;
        while let Some(c) = TAG.captures_at(text, at) {
            let whole = c.get(0)?;
            let (name, attrs) = (&c[1], &c[2]);
            at = whole.end();
            let shown = ATTR.replace_all(attrs, |a: &regex::Captures| {
                if self.sensitive_key(&a[2]) {
                    format!("{}\"{MASK}\"", &a[1])
                } else {
                    a[0].to_string()
                }
            });
            if *shown != *attrs {
                out.push_str(&text[copied..whole.start()]);
                out.push_str(&format!("<{name}{shown}>"));
                copied = whole.end();
            }
            if attrs.ends_with('/') || !self.sensitive_key(name) {
                continue;
            }
            let rest = &text[whole.end()..];
            let len = rest.find(&format!("</{name}")).unwrap_or(rest.len());
            if !rest[..len].trim().is_empty() {
                out.push_str(&text[copied..whole.end()]);
                out.push_str(MASK);
                copied = whole.end() + len;
            }
            at = whole.end() + len;
        }
        if copied == 0 {
            return None;
        }
        out.push_str(&text[copied..]);
        Some(out)
    }

    /// Masks quoted values of unquoted or single-quoted names (`login(password: "x")`).
    fn assignments(&self, text: &str) -> Option<String> {
        static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"(^|[\s,;({\['])([A-Za-z_][\w.\-]{0,127})('?\s*:\s*)("(?:[^"\\]|\\.)*"?|'(?:[^'\\]|\\.)*'?)"#,
            )
            .expect("static regex")
        });
        let mut hit = false;
        let out = ASSIGN.replace_all(text, |c: &regex::Captures| {
            if self.sensitive_key(&c[2]) {
                hit = true;
                let q = &c[4][..1];
                format!("{}{}{}{q}{MASK}{q}", &c[1], &c[2], &c[3])
            } else {
                c[0].to_string()
            }
        });
        let out = out.into_owned();
        hit.then_some(out)
    }

    /// Masks sensitive parameters of URLs inside text, and of `a=1;password=x` lists on one line.
    fn params(&self, text: &str, depth: u8) -> Option<String> {
        static PARAM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?:[?&#]|&amp;)([^\s=&?#;"'<>{}/\\,]{1,256})=((?:\{\{[^{}]*\}\}|[^&#\s"'<>\\])+)"#)
                .expect("static regex")
        });
        static LIST: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?:^|;)\s*([^\s=&?#;"'<>{}/\\,]{1,256})\s*=\s*([^;]+)"#)
                .expect("static regex")
        });
        let mut out = Cow::Borrowed(text);
        let replace = |re: &Regex, t: &str| {
            let mut r = String::new();
            let mut copied = 0;
            for c in re.captures_iter(t) {
                let (Some(k), Some(v)) = (c.get(1), c.get(2)) else {
                    continue;
                };
                if let Cow::Owned(masked) = self.param_changed(k.as_str(), v.as_str(), depth) {
                    r.push_str(&t[copied..v.start()]);
                    r.push_str(&masked);
                    copied = v.end();
                }
            }
            (copied > 0).then(|| {
                r.push_str(&t[copied..]);
                r
            })
        };
        step(&mut out, |t| replace(&PARAM, t));
        if text.contains(';') && !text.contains(['\n', '(', ')', '{', '}', '<', '>']) {
            step(&mut out, |t| replace(&LIST, t));
        }
        match out {
            Cow::Owned(s) => Some(s),
            Cow::Borrowed(_) => None,
        }
    }

    fn param_changed<'a>(&self, name: &str, value: &'a str, depth: u8) -> Cow<'a, str> {
        match self.param(name, value, depth) {
            Cow::Borrowed(v) if v != value => Cow::Owned(v.to_string()),
            other => other,
        }
    }

    /// A body as text for logs and storage: literals scrubbed, secrets masked, binary data summarised,
    /// and the result cut at `max` bytes.
    pub fn body(&self, body: &[u8], content_type: Option<&str>, max: usize) -> String {
        let ct = content_type.unwrap_or("").to_ascii_lowercase();
        let nul = body.iter().take(512).filter(|b| **b == 0).count();
        if nul > 0 && ((!ct.contains("json") && !ct.contains("text")) || nul > 64) {
            return format!("[binary {} bytes]", body.len());
        }
        let window = &body[..body.len().min(max.saturating_mul(2).saturating_add(4096))];
        let text = String::from_utf8_lossy(window);
        let text = self.scrub(&text);
        if ct.starts_with("application/x-www-form-urlencoded") || form_like(&text) {
            let cut = floor_char(&text, max.saturating_mul(2));
            let out = self.query_at(&text[..cut], 0);
            let left = body.len().saturating_sub(cut);
            return if out.len() <= max && left > 0 && body.len() > max {
                format!("{out}…[truncated {left} bytes]")
            } else {
                truncate(out, max)
            };
        }
        let cut = floor_char(&text, max);
        let masked = self.mask_at(&text[..cut], 0);
        if body.len() > max {
            format!(
                "{masked}…[truncated {} bytes]",
                body.len().saturating_sub(cut)
            )
        } else {
            masked.into_owned()
        }
    }

    /// Whether a value of a recorded exchange holds a secret or had one masked before.
    pub fn holds_secret(&self, text: &str) -> bool {
        text.contains(MASK)
            || matches!(self.scrub(text), Cow::Owned(_))
            || matches!(self.mask_at(text, 0), Cow::Owned(_))
    }

    /// The matcher of a recorded parameter or header: its value, or its presence when it is secret.
    pub fn recorded_value(&self, sensitive: bool, value: &str) -> StringMatcher {
        let secret = !value.is_empty() && (sensitive || self.holds_secret(value));
        StringMatcher {
            equal_to: (!secret).then(|| value.to_string()),
            matches: secret.then(|| match value.contains('\n') {
                true => "(?s).+".to_string(),
                false => ".+".to_string(),
            }),
            ..Default::default()
        }
    }

    /// The matcher of a recorded JSON value: sensitive keys are left out (further elements are then
    /// allowed) and other strings that hold a secret match any value.
    pub fn recorded_json(&self, mut v: Value) -> BodyMatcher {
        let removed = self.strip_sensitive(&mut v);
        let replaced = self.any_secret_string(&mut v);
        BodyMatcher {
            equal_to_json: Some(v),
            ignore_extra_elements: removed,
            enable_placeholders: replaced.then_some(true),
            ..Default::default()
        }
    }

    /// The matcher of a recorded text body: its text, or a pattern in which every masked value matches
    /// anything. `None` when it is too long for a pattern.
    pub fn recorded_text(&self, text: &str) -> Option<BodyMatcher> {
        if !self.holds_secret(text) {
            return Some(BodyMatcher {
                equal_to: Some(text.to_string()),
                ..Default::default()
            });
        }
        if text.len() > MAX_PATTERN_BYTES {
            return None;
        }
        let scrubbed = self.scrub(text);
        Some(BodyMatcher {
            matches: Some(any_masked(&self.mask_text(&scrubbed))),
            ..Default::default()
        })
    }

    /// Removes sensitive keys from a JSON value; returns whether any was removed.
    pub fn strip_sensitive(&self, v: &mut Value) -> bool {
        match v {
            Value::Object(m) => {
                let before = m.len();
                m.retain(|k, _| !self.sensitive_key(k));
                let mut removed = m.len() != before;
                for x in m.values_mut() {
                    removed |= self.strip_sensitive(x);
                }
                removed
            }
            Value::Array(a) => a
                .iter_mut()
                .fold(false, |acc, x| self.strip_sensitive(x) | acc),
            _ => false,
        }
    }

    fn any_secret_string(&self, v: &mut Value) -> bool {
        match v {
            Value::Object(m) => m
                .values_mut()
                .fold(false, |acc, x| self.any_secret_string(x) | acc),
            Value::Array(a) => a
                .iter_mut()
                .fold(false, |acc, x| self.any_secret_string(x) | acc),
            Value::String(s) if self.holds_secret(s) => {
                *s = ANY_VALUE.into();
                true
            }
            _ => false,
        }
    }
}

/// A pattern for text in which [`MASK`] stands for a value that was taken out.
pub fn any_masked(masked: &str) -> String {
    let parts: Vec<String> = masked.split(MASK).map(regex::escape).collect();
    format!("(?s)^{}$", parts.join(".*"))
}

fn step(text: &mut Cow<'_, str>, f: impl FnOnce(&str) -> Option<String>) {
    if let Some(new) = f(text) {
        *text = Cow::Owned(new);
    }
}

fn changed(text: &str, new: String) -> Cow<'_, str> {
    if new == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(new)
    }
}

/// Text that is a form body whatever its content type says: `name=value`, on one line and without
/// markup in the name.
fn form_like(text: &str) -> bool {
    static FORM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^[A-Za-z0-9_.%+\[\]$@\-]{1,256}=[^\r\n;<>{}()]*[\r\n]*$"#)
            .expect("static regex")
    });
    FORM.is_match(text)
}

fn floor_char(s: &str, max: usize) -> usize {
    let mut cut = s.len().min(max);
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

fn skip_space(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The index after the string that opens at `start`, and whether it is closed.
fn string_end(b: &[u8], start: usize) -> (usize, bool) {
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return (i + 1, true),
            _ => i += 1,
        }
    }
    (b.len(), false)
}

/// The index after the JSON value at `start`, or the end of text that is cut off.
fn value_end(b: &[u8], start: usize) -> usize {
    match b.get(start) {
        Some(b'"') => string_end(b, start).0,
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            let mut i = start;
            while i < b.len() {
                match b[i] {
                    b'"' => {
                        i = string_end(b, i).0;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            b.len()
        }
        _ => {
            let mut i = start;
            while i < b.len() && !matches!(b[i], b',' | b'}' | b']') && !b[i].is_ascii_whitespace()
            {
                i += 1;
            }
            i
        }
    }
}

/// The text of a quoted JSON string, which may be cut off.
fn decode_string(quoted: &str) -> Cow<'_, str> {
    let inner = quoted.strip_prefix('"').unwrap_or(quoted);
    if !inner.contains('\\') {
        return Cow::Borrowed(inner.strip_suffix('"').unwrap_or(inner));
    }
    if let Ok(s) = serde_json::from_str::<String>(quoted) {
        return Cow::Owned(s);
    }
    let mut cut = inner.len();
    for _ in 0..12 {
        if let Ok(s) = serde_json::from_str::<String>(&format!("\"{}\"", &inner[..cut])) {
            return Cow::Owned(s);
        }
        if cut == 0 {
            break;
        }
        cut = floor_char(inner, cut - 1);
    }
    Cow::Owned(inner.replace("\\\"", "\""))
}

fn mask_auth(v: &str) -> String {
    match v.split_once(' ') {
        Some((scheme, _)) if SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) => {
            format!("{scheme} {MASK}")
        }
        _ => MASK.to_string(),
    }
}

/// Form decoding: `%XX` and `+`.
fn percent_decode(s: &str) -> Cow<'_, str> {
    if !s.contains(['%', '+']) {
        return Cow::Borrowed(s);
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| s.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (_, Some(v)) => {
                out.push(v);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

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
            r#"{"secret": "***"}"#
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

    #[test]
    fn names_are_sensitive_in_every_spelling() {
        let r = r();
        for h in [
            "X-Client-Secret",
            "x-clientsecret",
            "X-Passwd",
            "x-userpassword",
            "X-AccessToken",
            "X-Pin",
            "X-OTP",
            "x-forwarded-authorization",
            "X-Request-Key",
            "x-accesskeyid",
            "Set-Cookie",
            "x-auth",
            "x_api_key",
        ] {
            assert!(r.sensitive_header(h), "{h}");
        }
        for h in [
            "accept",
            "content-type",
            "x-request-id",
            "x-monkey",
            "keep-alive",
            "x-tenant",
            "x-ratelimit-remaining-tokens",
            "traceparent",
            "x-auth-user-id",
        ] {
            assert!(!r.sensitive_header(h), "{h}");
        }
        for k in [
            "password",
            "user[password]",
            "a[b][clientSecret]",
            "user.password",
            "ns:token",
            "[token]",
        ] {
            assert!(r.sensitive_key(k), "{k}");
        }
        for k in ["message_token", "user[name]", "keyboard", "a.b", ""] {
            assert!(!r.sensitive_key(k), "{k}");
        }
    }

    #[test]
    fn masks_nested_form_fields_and_encoded_documents() {
        let r = r();
        assert_eq!(
            r.query("user[password]=p1&user%5Bsecret%5D=p2&user[name]=n&q=a+b%20c"),
            "user[password]=***&user%5Bsecret%5D=***&user[name]=n&q=a+b%20c"
        );
        let out = r.query("next=https%3A%2F%2Fapp.example.com%2Fcb%3Faccess_token%3Dabc123%26x%3D1&f=%7B%22password%22%3A%22abc123%22%7D");
        assert!(!out.contains("abc123"), "{out}");
        assert!(
            out.starts_with(
                "next=https%3A%2F%2Fapp.example.com%2Fcb%3Faccess_token%3D***%26x%3D1&f="
            ),
            "{out}"
        );
        for ct in [None, Some("text/plain")] {
            assert_eq!(
                r.body(b"grant_type=x&client_secret=a b", ct, 100),
                "grant_type=x&client_secret=***"
            );
        }
    }

    #[test]
    fn masks_urls() {
        let r = r();
        for (url, want) in [
            (
                "https://u:p@h.example.com/a?x=1",
                "https://***@h.example.com/a?x=1",
            ),
            ("//tok@h.example.com/a", "//***@h.example.com/a"),
            (
                "/cb?code=1&access_token=abc#x",
                "/cb?code=1&access_token=***#x",
            ),
            (
                "https://h.example.com/cb#access_token=abc&state=s",
                "https://h.example.com/cb#access_token=***&state=s",
            ),
            (
                "https://h.example.com/#/r?token=abc&a=1",
                "https://h.example.com/#/r?token=***&a=1",
            ),
            (
                "https://h.example.com/p;token=abc;v=1/q",
                "https://h.example.com/p;token=***;v=1/q",
            ),
            (
                "https://h.example.com/@scope/pkg",
                "https://h.example.com/@scope/pkg",
            ),
            (
                "http://h.example.com/{{request.path}}?id={{request.query.id}}",
                "http://h.example.com/{{request.path}}?id={{request.query.id}}",
            ),
        ] {
            assert_eq!(r.url(url), want);
        }
        let h = r.headers([
            (
                "Location",
                "https://app.example.com/cb#id_token=abc&state=1",
            ),
            (
                "Link",
                "<https://u:abc@h.example.com/x?token=abc>; rel=next",
            ),
            ("X-Db", "Host=db;Password=abc;Port=1"),
            ("X-ClientSecret", "abc def"),
            ("X-Note", "a=1; b=2"),
        ]);
        assert_eq!(
            h["location"],
            "https://app.example.com/cb#id_token=***&state=1"
        );
        assert_eq!(
            h["link"],
            "<https://***@h.example.com/x?token=***>; rel=next"
        );
        assert_eq!(h["x-db"], "Host=db;Password=***;Port=1");
        assert_eq!(h["x-clientsecret"], "***");
        assert_eq!(h["x-note"], "a=1; b=2");
    }

    #[test]
    fn masks_documents_inside_documents() {
        let r = r();
        for body in [
            r#"{"inner":"{\"password\":\"abc123\",\"a\":1}"}"#,
            r#"{"url":"https://h.example.com/x?token=abc123&a=1"}"#,
            r#"{"dsn":"postgres://fm:abc123@db.example.com/fm"}"#,
            r#"{"query":"mutation { login(user: \"u\", password: \"abc123\") }"}"#,
            r#"{"pass\u0077ord":"abc123"}"#,
            r#"{"user.password":"abc123"}"#,
            r#"{"secret":["abc123",{"b":"abc123"}],"z":1}"#,
            r#"5" tall {"password":"abc123"}"#,
            "{'password': 'abc123'}",
            "<a><password><![CDATA[abc123]]></password></a>",
            "<a><password><v>abc123</v></password><b/></a>",
            "<a href=\"/x?token=abc123\">x</a>",
        ] {
            let out = r.body(body.as_bytes(), None, 10_000);
            assert!(
                !out.contains("abc123") && out.contains(MASK),
                "{body} -> {out}"
            );
        }
        let mp = "--b\r\nContent-Disposition: form-data; name=\"user[password]\"\r\nContent-Type: text/plain\r\n\r\nabc123\r\nabc123\r\n--b\r\nContent-Disposition: form-data; name=u\r\n\r\nu\r\n--b--";
        let out = r.body(
            mp.as_bytes(),
            Some("multipart/form-data; boundary=b"),
            10_000,
        );
        assert!(
            !out.contains("abc123") && out.contains("\r\nu\r\n"),
            "{out}"
        );
        for cut in 0..60 {
            let body = r#"{"a":{"secret":{"v":"abc123"}},"s":"{\"token\":\"abc123\"}"}"#;
            let out = r.body(body.as_bytes(), None, cut);
            assert!(!out.contains("abc1"), "{cut}: {out}");
        }
    }

    #[test]
    fn ordinary_text_stays_as_it_is() {
        let r = r();
        for t in [
            "",
            "hello",
            r#"{"a": 1, "b": [true, null, "x\ny"], "password": null}"#,
            "var key=e.key;if(a){b(c)}",
            "a < b && c == d",
            "<p class=\"x\">mail me@example.com</p>",
            "say \"hi\" to {{request.path}}",
            "https://h.example.com/a?b=1&c=%7B%7D",
        ] {
            assert_eq!(r.mask_text(t), t);
            assert!(!r.holds_secret(t), "{t}");
        }
    }

    #[test]
    fn recorded_matchers_hold_no_secret_and_still_match() {
        let r = r();
        let q = r.recorded_value(true, "abc");
        assert_eq!((q.equal_to, q.matches.as_deref()), (None, Some(".+")));
        assert_eq!(r.recorded_value(true, "").equal_to.as_deref(), Some(""));
        assert_eq!(r.recorded_value(false, "x").equal_to.as_deref(), Some("x"));
        assert!(
            r.recorded_value(false, "https://h/?token=abc")
                .matches
                .is_some()
        );
        let j = r.recorded_json(json!({"a": 1, "password": "p", "u": "https://h/?token=abc"}));
        assert_eq!(
            j.equal_to_json,
            Some(json!({"a": 1, "u": "${json-unit.ignore}"}))
        );
        assert!(j.ignore_extra_elements && j.enable_placeholders == Some(true));
        let text = "<a><password>abc</password><b>1</b></a>";
        let m = r.recorded_text(text).unwrap().matches.unwrap();
        assert!(!m.contains("abc"), "{m}");
        let re = Regex::new(&m).unwrap();
        assert!(re.is_match(text) && !re.is_match("<a><password>abc</password><b>2</b></a>"));
        assert!(
            r.recorded_text(&format!("<password>{}", "x".repeat(9000)))
                .is_none()
        );
    }
}
