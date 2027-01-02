use std::collections::{BTreeMap, BTreeSet};

use crate::crd::FastMockSpec;

pub const ALLOW_MOUNT_LABEL: &str = "fastmock.franshub.io/allow-mount";

/// On a Secret: the spec fields that may use it, separated by commas; absent means every field.
pub const ALLOWED_FIELDS: &str = "fastmock.franshub.io/allowed-fields";

/// On a Secret: the OIDC issuers its client secret may be sent to, separated by commas; absent means
/// every issuer.
pub const ALLOWED_ISSUERS: &str = "fastmock.franshub.io/allowed-issuers";

const DENIED_ENV: &[&str] = &[
    "FASTMOCK_AUTH_DISABLED",
    "FASTMOCK_ADMIN_TOKENS",
    "FASTMOCK_ADMIN_TOKENS_FILE",
    "FASTMOCK_ACCESS_FILE",
    "FASTMOCK_SECRETS_DIR",
    "FASTMOCK_CALLBACK_DENIED_CIDRS",
    "FASTMOCK_CALLBACK_OPEN_BUILTIN_CIDRS",
    "FASTMOCK_CALLBACK_ALLOWED_HOSTS",
    "FASTMOCK_ADMIN_ALLOWED_ORIGINS",
    "FASTMOCK_DATABASE_URL",
    "FASTMOCK_VALKEY_URL",
    "FASTMOCK_VALKEY_PREFIX",
    "FASTMOCK_STORAGE",
    "FASTMOCK_LISTEN",
    "FASTMOCK_ADMIN_LISTEN",
    "FASTMOCK_MAIL_ENABLED",
    "FASTMOCK_MAIL_SMTP_LISTEN",
    "FASTMOCK_MAIL_SMTPS_LISTEN",
    "FASTMOCK_MAIL_IMAP_LISTEN",
    "FASTMOCK_MAIL_IMAPS_LISTEN",
    "FASTMOCK_MAIL_POP3_LISTEN",
    "FASTMOCK_MAIL_POP3S_LISTEN",
    "FASTMOCK_MAIL_TLS_CERT_FILE",
    "FASTMOCK_MAIL_TLS_KEY_FILE",
    "FASTMOCK_MAIL_SMTP_USERS",
    "FASTMOCK_CONTRACT_SECRETS",
    "FASTMOCK_REDACT_HEADERS",
    "FASTMOCK_REDACT_JSON_KEYS",
    "FASTMOCK_OUTBOUND_CA_FILE",
    "FASTMOCK_CAPTURE_SOURCES_FILE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

const DENIED_ENV_PREFIXES: &[&str] = &[
    "FASTMOCK_SECRET_",
    "FASTMOCK_OIDC_",
    "FASTMOCK_TLS_",
    "FASTMOCK_DATABASE_SSL_",
    "LD_",
];

/// Certificate, key and CA files of outgoing TLS connections (`FASTMOCK_<CLIENT>_TLS_*_FILE`).
fn tls_file(key: &str) -> bool {
    key.starts_with("FASTMOCK_")
        && ["_TLS_CERT_FILE", "_TLS_KEY_FILE", "_TLS_CA_FILE"]
            .iter()
            .any(|s| key.ends_with(s))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePolicy {
    pub default_image: String,
    pub allowed_prefixes: Vec<String>,
}

impl ImagePolicy {
    pub fn new(default_image: &str, allowed_prefixes: &str) -> Self {
        let default_image = default_image.trim().to_string();
        let mut allowed: Vec<String> = allowed_prefixes
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
        if allowed.is_empty() && !default_image.is_empty() {
            allowed.push(repository(&default_image).to_string());
        }
        Self {
            default_image,
            allowed_prefixes: allowed,
        }
    }

    pub fn resolve(&self, requested: &str) -> Result<String, String> {
        let image = requested.trim();
        let image = if image.is_empty() {
            self.default_image.as_str()
        } else {
            image
        };
        if image.is_empty() {
            return Err("spec.image is empty and the operator has no default server image".into());
        }
        if self
            .allowed_prefixes
            .iter()
            .any(|p| image_matches(image, p))
        {
            Ok(image.to_string())
        } else {
            Err(format!(
                "image {image} is not allowed; allowed prefixes: {}",
                self.allowed_prefixes.join(", ")
            ))
        }
    }
}

pub fn repository(image: &str) -> &str {
    let no_digest = image.split('@').next().unwrap_or(image);
    let last_slash = no_digest.rfind('/').map_or(0, |i| i + 1);
    match no_digest[last_slash..].rfind(':') {
        Some(i) => &no_digest[..last_slash + i],
        None => no_digest,
    }
}

/// Whether `image` is allowed by `prefix`. A prefix ending in `/` allows every repository below that path;
/// any other prefix is one repository and allows only its tags and digests.
pub fn image_matches(image: &str, prefix: &str) -> bool {
    if prefix.is_empty() || image.chars().any(char::is_whitespace) {
        return false;
    }
    if image == prefix {
        return true;
    }
    let Some(rest) = image.strip_prefix(prefix) else {
        return false;
    };
    if prefix.ends_with('/') {
        return true;
    }
    if rest.contains('/') {
        return false;
    }
    prefix.ends_with([':', '@']) || rest.starts_with([':', '@'])
}

pub fn denied_env_keys(env: &BTreeMap<String, String>) -> Vec<String> {
    env.keys()
        .filter(|k| {
            let u = k.trim().to_ascii_uppercase();
            DENIED_ENV.contains(&u.as_str())
                || DENIED_ENV_PREFIXES.iter().any(|p| u.starts_with(p))
                || tls_file(&u)
        })
        .cloned()
        .collect()
}

pub fn referenced_secrets(spec: &FastMockSpec) -> Vec<(String, String)> {
    let mut out = vec![];
    if let Some(s) = &spec.secrets_secret {
        out.push(("secretsSecret".to_string(), s.clone()));
    }
    if let Some(r) = &spec.storage.database {
        out.push(("storage.database".to_string(), r.name.clone()));
    }
    if let Some(r) = &spec.storage.valkey {
        out.push(("storage.valkey".to_string(), r.name.clone()));
    }
    if let Some(r) = &spec.admin_tokens_secret {
        out.push(("adminTokensSecret".to_string(), r.name.clone()));
    }
    if let Some(o) = &spec.oidc {
        out.push((
            "oidc.clientSecretRef".to_string(),
            o.client_secret_ref.name.clone(),
        ));
    }
    if let Some(m) = spec.mail_on() {
        if let Some(r) = &m.tls_secret_ref {
            out.push(("mail.tlsSecretRef".to_string(), r.name.clone()));
        }
        if let Some(r) = &m.users_secret_ref {
            out.push(("mail.usersSecretRef".to_string(), r.name.clone()));
        }
    }
    for s in &spec.image_pull_secrets {
        out.push(("imagePullSecrets".to_string(), s.clone()));
    }
    let mut seen = BTreeSet::new();
    out.retain(|r| seen.insert(r.clone()));
    out
}

/// Reads a boolean operator setting (`true`/`false`, default false).
pub fn bool_env(name: &str) -> anyhow::Result<bool> {
    parse_bool(name, std::env::var(name).ok().as_deref())
}

fn parse_bool(name: &str, v: Option<&str>) -> anyhow::Result<bool> {
    match v.map(str::trim) {
        None | Some("") | Some("false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => anyhow::bail!("{name} must be true or false, got {other}"),
    }
}

/// Mount opt-in of a referenced Secret or ConfigMap: the label `fastmock.franshub.io/allow-mount: "true"`.
pub fn secret_allowed(labels: Option<&BTreeMap<String, String>>) -> bool {
    labels
        .and_then(|l| l.get(ALLOW_MOUNT_LABEL))
        .is_some_and(|v| v == "true")
}

/// Why the annotations of a labelled Secret do not allow `field` of `spec` to use it.
pub fn use_problem(
    annotations: Option<&BTreeMap<String, String>>,
    field: &str,
    spec: &FastMockSpec,
) -> Option<String> {
    let listed = |key: &str, wanted: &str| {
        annotations.and_then(|a| a.get(key)).is_none_or(|v| {
            v.split(',')
                .any(|x| x.trim().trim_end_matches('/') == wanted.trim_end_matches('/'))
        })
    };
    if !listed(ALLOWED_FIELDS, field) {
        return Some(format!(
            "its annotation {ALLOWED_FIELDS} does not list {field}"
        ));
    }
    let issuer = spec.oidc.as_ref().map_or("", |o| o.issuer.trim());
    if field == "oidc.clientSecretRef" && !listed(ALLOWED_ISSUERS, issuer) {
        return Some(format!(
            "its annotation {ALLOWED_ISSUERS} does not list {issuer}"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{SecretKeyRef, StorageSpec};

    #[test]
    fn repository_strips_tag_and_digest() {
        assert_eq!(repository("fastmock:0.1.0"), "fastmock");
        assert_eq!(
            repository("registry.example.com:5000/team/fastmock:1"),
            "registry.example.com:5000/team/fastmock"
        );
        assert_eq!(
            repository("registry.example.com/fastmock@sha256:abc"),
            "registry.example.com/fastmock"
        );
        assert_eq!(
            repository("registry.example.com:5000/fastmock"),
            "registry.example.com:5000/fastmock"
        );
    }

    #[test]
    fn image_prefix_respects_boundaries() {
        let p = "registry.example.com/fastmock";
        assert!(image_matches("registry.example.com/fastmock:1.0", p));
        assert!(image_matches("registry.example.com/fastmock@sha256:ab", p));
        assert!(image_matches("registry.example.com/fastmock", p));
        assert!(!image_matches("registry.example.com/fastmock-evil:1", p));
        assert!(!image_matches("registry.example.com/fastmockx", p));
        assert!(!image_matches("evil.example.com/fastmock:1", p));
        assert!(image_matches(
            "registry.example.com/any:1",
            "registry.example.com/"
        ));
        assert!(!image_matches("anything:1", ""));
    }

    #[test]
    fn repository_prefix_does_not_allow_other_repositories_or_ports() {
        assert!(image_matches("fastmock:1", "fastmock"));
        assert!(image_matches("fastmock@sha256:ab", "fastmock"));
        assert!(!image_matches("fastmock/evil:1", "fastmock"));
        assert!(!image_matches("fastmock:5000/evil:1", "fastmock"));
        assert!(!image_matches(
            "registry.example.com/fastmock/sub:1",
            "registry.example.com/fastmock"
        ));
        assert!(!image_matches(
            "registry.example.com:5000/fastmock:1",
            "registry.example.com"
        ));
        assert!(!image_matches(
            "registry.example.com/fastmock:1",
            "registry.example.com"
        ));
        assert!(image_matches(
            "registry.example.com/team/fastmock:1",
            "registry.example.com/team/"
        ));
        assert!(!image_matches(
            "registry.example.com:5000/team/fastmock:1",
            "registry.example.com/"
        ));
        assert!(image_matches("fastmock:2", "fastmock:"));
        assert!(!image_matches("fastmock:5000/evil", "fastmock:"));
        let p = ImagePolicy::new("fastmock:1", "");
        assert_eq!(p.allowed_prefixes, vec!["fastmock"]);
        assert!(p.resolve("fastmock/evil:1").is_err());
        assert!(p.resolve("fastmock:2").is_ok());
    }

    #[test]
    fn policy_defaults_to_repository_of_default_image() {
        let p = ImagePolicy::new("registry.example.com/fastmock:0.2.0", " ");
        assert_eq!(p.allowed_prefixes, vec!["registry.example.com/fastmock"]);
        assert_eq!(
            p.resolve("").unwrap(),
            "registry.example.com/fastmock:0.2.0"
        );
        assert_eq!(
            p.resolve("registry.example.com/fastmock:0.3.0").unwrap(),
            "registry.example.com/fastmock:0.3.0"
        );
        assert!(p.resolve("docker.io/library/busybox:1").is_err());
        let p = ImagePolicy::new(
            "fastmock:1",
            "registry.example.com/a, registry.example.com/b/,",
        );
        assert_eq!(p.allowed_prefixes.len(), 2);
        assert!(p.resolve("registry.example.com/b/x:1").is_ok());
        assert!(p.resolve("fastmock:1").is_err());
        assert!(ImagePolicy::new("", "").resolve("").is_err());
    }

    #[test]
    fn env_filter_rejects_security_relevant_keys() {
        let env = BTreeMap::from([
            ("FASTMOCK_AUTH_DISABLED".to_string(), "true".to_string()),
            ("fastmock_admin_tokens".to_string(), "x".to_string()),
            ("FASTMOCK_SECRET_DB".to_string(), "x".to_string()),
            ("FASTMOCK_VALKEY_PREFIX".to_string(), "other:".to_string()),
            ("LD_PRELOAD".to_string(), "/x.so".to_string()),
            ("FASTMOCK_MAX_DELAY".to_string(), "5s".to_string()),
            ("FASTMOCK_PLUGIN_RCS_URL".to_string(), "x".to_string()),
            (
                "Fastmock_Access_File".to_string(),
                "/tmp/a.yaml".to_string(),
            ),
            ("FASTMOCK_OIDC_ISSUER".to_string(), "https://x".to_string()),
            ("RUST_LOG".to_string(), "debug".to_string()),
            ("FASTMOCK_MAIL_SMTP_USERS".to_string(), "a:b".to_string()),
            ("FASTMOCK_MAIL_MAX_RECIPIENTS".to_string(), "10".to_string()),
        ]);
        let denied = denied_env_keys(&env);
        assert_eq!(
            denied,
            vec![
                "FASTMOCK_AUTH_DISABLED",
                "FASTMOCK_MAIL_SMTP_USERS",
                "FASTMOCK_OIDC_ISSUER",
                "FASTMOCK_SECRET_DB",
                "FASTMOCK_VALKEY_PREFIX",
                "Fastmock_Access_File",
                "LD_PRELOAD",
                "fastmock_admin_tokens"
            ]
        );
    }

    #[test]
    fn env_filter_rejects_settings_that_weaken_the_server() {
        let denied: Vec<&str> = vec![
            "FASTMOCK_CONTRACT_SECRETS",
            "FASTMOCK_REDACT_HEADERS",
            "fastmock_redact_json_keys",
            "FASTMOCK_OUTBOUND_CA_FILE",
            "FASTMOCK_TLS_CLIENT_AUTH",
            "FASTMOCK_TLS_CLIENT_CA_FILE",
            "FASTMOCK_TLS_CERT_FILE",
            "FASTMOCK_TLS_KEY_FILE",
            "FASTMOCK_KAFKA_TLS_CA_FILE",
            "FASTMOCK_KAFKA_TLS_CERT_FILE",
            "FASTMOCK_MQTT_TLS_KEY_FILE",
            "FASTMOCK_AMQP_TLS_CA_FILE",
            "FASTMOCK_VALKEY_TLS_CERT_FILE",
            "FASTMOCK_DATABASE_SSL_MODE",
            "FASTMOCK_DATABASE_SSL_ROOT_CERT",
            "FASTMOCK_CAPTURE_SOURCES_FILE",
            "FASTMOCK_SECRETS_DIR",
            "FASTMOCK_SECRET_MAIL_WEBHOOK_KEY",
            "HTTP_PROXY",
            "https_proxy",
            "All_Proxy",
            "no_proxy",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ];
        let allowed = [
            "FASTMOCK_STUB_SECRETS",
            "FASTMOCK_JOURNAL_RETENTION",
            "FASTMOCK_KAFKA_BOOTSTRAP",
            "FASTMOCK_KAFKA_SECURITY_PROTOCOL",
            "FASTMOCK_CAPTURE_SOURCES",
            "FASTMOCK_DATABASE_MIGRATE",
            "FASTMOCK_MAX_BODY_BYTES",
            "RUST_LOG",
        ];
        let env: BTreeMap<String, String> = denied
            .iter()
            .chain(allowed.iter())
            .map(|k| (k.to_string(), "x".to_string()))
            .collect();
        let mut want: Vec<String> = denied.iter().map(|k| k.to_string()).collect();
        want.sort();
        assert_eq!(denied_env_keys(&env), want);
    }

    #[test]
    fn referenced_secrets_are_collected_once() {
        let spec = FastMockSpec {
            secrets_secret: Some("payments-secrets".into()),
            storage: StorageSpec {
                mode: "postgres".into(),
                database: Some(SecretKeyRef {
                    name: "db".into(),
                    key: "url".into(),
                }),
                valkey: Some(SecretKeyRef {
                    name: "db".into(),
                    key: "valkey".into(),
                }),
                valkey_prefix: None,
            },
            admin_tokens_secret: Some(crate::crd::TokensSecretRef {
                name: "tokens".into(),
                key: "tokens".into(),
            }),
            image_pull_secrets: vec!["pull".into()],
            oidc: Some(crate::crd::OidcSpec {
                client_secret_ref: crate::crd::OidcSecretRef {
                    name: "sso".into(),
                    key: "client-secret".into(),
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let names: Vec<String> = referenced_secrets(&spec)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(
            names,
            vec!["payments-secrets", "db", "db", "tokens", "sso", "pull"]
        );
    }

    #[test]
    fn mail_secrets_are_referenced_only_while_mail_is_on() {
        let mut spec: FastMockSpec = serde_json::from_value(serde_json::json!({
            "mail": {
                "enabled": true,
                "tlsSecretRef": {"name": "mail-tls"},
                "usersSecretRef": {"name": "mail-users"}
            }
        }))
        .unwrap();
        assert_eq!(
            referenced_secrets(&spec),
            vec![
                ("mail.tlsSecretRef".to_string(), "mail-tls".to_string()),
                ("mail.usersSecretRef".to_string(), "mail-users".to_string())
            ]
        );
        spec.mail.as_mut().unwrap().enabled = false;
        assert!(referenced_secrets(&spec).is_empty());
    }

    #[test]
    fn secrets_can_name_their_fields_and_issuers() {
        let spec: FastMockSpec = serde_json::from_value(serde_json::json!({
            "oidc": {
                "issuer": "https://login.example.com/",
                "clientId": "fastmock",
                "clientSecretRef": {"name": "sso"},
                "redirectUrl": "https://mock.example.com/__admin/auth/callback"
            }
        }))
        .unwrap();
        let oidc = "oidc.clientSecretRef";
        let notes = |key: &str, v: &str| BTreeMap::from([(key.to_string(), v.to_string())]);
        assert!(use_problem(None, oidc, &spec).is_none());
        assert!(use_problem(Some(&BTreeMap::new()), "secretsSecret", &spec).is_none());
        let fields = notes(ALLOWED_FIELDS, "storage.database, oidc.clientSecretRef");
        assert!(use_problem(Some(&fields), oidc, &spec).is_none());
        assert!(use_problem(Some(&fields), "secretsSecret", &spec).is_some());
        assert!(use_problem(Some(&notes(ALLOWED_FIELDS, "")), oidc, &spec).is_some());
        let issuer = notes(ALLOWED_ISSUERS, "https://login.example.com");
        assert!(use_problem(Some(&issuer), oidc, &spec).is_none());
        let other = notes(ALLOWED_ISSUERS, "https://sso.example.com");
        assert!(use_problem(Some(&other), oidc, &spec).is_some());
        assert!(use_problem(Some(&other), "storage.database", &spec).is_none());
    }

    #[test]
    fn booleans() {
        assert!(!parse_bool("X", None).unwrap());
        assert!(!parse_bool("X", Some("false")).unwrap());
        assert!(parse_bool("X", Some("true")).unwrap());
        assert!(parse_bool("X", Some("yes")).is_err());
    }

    #[test]
    fn secret_label_opt_in() {
        assert!(!secret_allowed(None));
        let mut l = BTreeMap::new();
        assert!(!secret_allowed(Some(&l)));
        l.insert(ALLOW_MOUNT_LABEL.to_string(), "false".to_string());
        assert!(!secret_allowed(Some(&l)));
        l.insert(ALLOW_MOUNT_LABEL.to_string(), "true".to_string());
        assert!(secret_allowed(Some(&l)));
    }
}
