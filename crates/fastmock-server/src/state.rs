use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use fastmock_core::{Engine, SecretProvider, Stores};
use fastmock_store::PgStore;
use serde::Serialize;

use crate::auth::Authenticator;
use crate::config::Config;
use crate::redact::Redactor;

#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub struct PluginInfo {
    pub name: String,
    pub description: String,
    pub mount: String,
    pub admin: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub stores: Stores,
    pub engine: Arc<Engine>,
    pub auth: Arc<Authenticator>,
    pub redactor: Arc<Redactor>,
    pub plugins: Arc<Vec<PluginInfo>>,
    pub pg: Option<PgStore>,
    pub started: Instant,
    /// Random id of this process, new on every start.
    pub instance_id: Arc<str>,
    pub ready: Arc<AtomicBool>,
    pub http: reqwest::Client,
    /// The server-wide egress policy; calls made for a space or to templated destinations use
    /// `egress`.
    pub policy: Arc<crate::outbox::EgressPolicy>,
    /// Egress policies and HTTP clients per space egress list and for templated destinations.
    pub egress: Arc<crate::outbox::Egress>,
    /// The secrets stubs may sign callbacks with, per space.
    pub stub_secrets: Arc<StubSecrets>,
    pub chaos: Arc<crate::extras::ChaosCache>,
    pub kafka: Arc<crate::extras::KafkaHub>,
    /// Publishers of stub messages and async mocks: Kafka, MQTT and AMQP.
    pub brokers: Arc<crate::brokers::Brokers>,
    /// Message capture; `None` unless `FASTMOCK_CAPTURE_ENABLED=true`.
    pub capture: Option<Arc<crate::capture::CaptureService>>,
    pub grpc: Arc<crate::grpc::Registry>,
    /// Upstream TLS settings and the call budget of gRPC proxying.
    pub grpc_proxy: Arc<crate::grpc_proxy::GrpcProxy>,
    /// Memory for the data of open requests, calls and sessions.
    pub budget: fastmock_core::budget::Budget,
    pub journal_queue: Arc<JournalQueue>,
    pub scans: Arc<crate::scan_limit::ScanLimiter>,
    pub tokens: Arc<crate::tokens::TokenService>,
    pub oidc: Option<Arc<crate::oidc::Oidc>>,
    /// The mail module; `None` unless `FASTMOCK_MAIL_ENABLED=true`.
    pub mail: Option<Arc<fastmock_mail::MailService>>,
    /// Mail chaos rules and counters; present with the mail module.
    pub mail_chaos: Option<Arc<fastmock_mail::chaos::MailChaos>>,
    /// Seals mail webhook secrets at rest; present with the mail module.
    pub mail_sealer: Option<Arc<crate::mail_webhook_secrets::Sealer>>,
}

/// A free place in the journal's write queue.
pub type JournalSlot = tokio::sync::mpsc::OwnedPermit<fastmock_core::JournalEntry>;

/// Journal entries waiting to be written.
pub struct JournalQueue {
    pub tx: tokio::sync::mpsc::Sender<fastmock_core::JournalEntry>,
    /// Bytes of these entries.
    pub bytes: Arc<crate::limits::QueueBytes>,
}

impl AppState {
    /// A place for a journal entry, or `None` (counted) when the write queue is full.
    pub fn journal_slot(&self) -> Option<JournalSlot> {
        let slot = self.journal_queue.tx.clone().try_reserve_owned().ok();
        if slot.is_none() {
            metrics::counter!("fastmock_journal_dropped_total").increment(1);
        }
        slot
    }

    /// Queues an entry for writing, unless the entries waiting already hold too much.
    pub fn journal(&self, slot: JournalSlot, mut entry: fastmock_core::JournalEntry) {
        entry.bound_headers();
        if self.journal_queue.bytes.take(entry.weight()) {
            slot.send(entry);
        } else {
            metrics::counter!("fastmock_journal_dropped_total").increment(1);
        }
    }
}

/// The secrets stubs may sign callbacks with: those in `FASTMOCK_STUB_SECRETS`, bound to spaces by the
/// `stubSecrets` lists of the access file.
pub struct StubSecrets {
    pub inner: Arc<dyn SecretProvider>,
    pub allowed: Vec<String>,
    /// `stubSecrets` of each space that has the list.
    pub by_space: std::collections::HashMap<String, Vec<String>>,
}

impl StubSecrets {
    pub fn new(
        inner: Arc<dyn SecretProvider>,
        allowed: Vec<String>,
        access: &crate::access::AccessConfig,
    ) -> Self {
        let by_space = access
            .spaces()
            .filter_map(|s| Some((s.name.clone(), s.stub_secrets.clone()?)))
            .collect();
        Self {
            inner,
            allowed,
            by_space,
        }
    }

    /// Whether stubs of `space` (`None`: the global area) may use the secret: it is in
    /// `FASTMOCK_STUB_SECRETS`, and the space lists it in `stubSecrets`, or (without the list) no space
    /// reserves it. The global area may use every secret of `FASTMOCK_STUB_SECRETS`.
    pub fn available(&self, space: Option<&str>, name: &str) -> bool {
        if !self.allowed.iter().any(|a| a == name) {
            return false;
        }
        let Some(space) = space else {
            return true;
        };
        match self.by_space.get(space) {
            Some(list) => list.iter().any(|n| n == name),
            None => !self.by_space.values().any(|l| l.iter().any(|n| n == name)),
        }
    }
}

impl SecretProvider for StubSecrets {
    fn get(&self, name: &str) -> Option<String> {
        self.get_in(None, name)
    }

    fn get_in(&self, space: Option<&str>, name: &str) -> Option<String> {
        if self.available(space, name) {
            self.inner.get(name)
        } else {
            None
        }
    }
}

impl AppState {
    /// Neither an access file nor OIDC is configured: denials keep the bodies of earlier versions.
    pub fn legacy_setup(&self) -> bool {
        self.cfg.access_file.is_none() && self.oidc.is_none()
    }

    pub fn source_for(&self, path: &str) -> String {
        if self.mail.is_some()
            && (path == crate::mail_providers::PREFIX
                || path.starts_with(&format!("{}/", crate::mail_providers::PREFIX)))
        {
            return "mail".to_string();
        }
        for p in self.plugins.iter() {
            if path == p.mount || path.starts_with(&format!("{}/", p.mount)) {
                return p.name.clone();
            }
        }
        fastmock_core::engine::STUB_SOURCE.to_string()
    }
}

pub struct Secrets {
    dir: Option<PathBuf>,
}

impl Secrets {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self { dir }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
}

impl SecretProvider for Secrets {
    fn get(&self, name: &str) -> Option<String> {
        if !valid_name(name) {
            return None;
        }
        let env_name = format!(
            "FASTMOCK_SECRET_{}",
            name.to_ascii_uppercase().replace(['-', '.'], "_")
        );
        if let Ok(v) = std::env::var(env_name) {
            return Some(v);
        }
        let dir = self.dir.as_ref()?;
        std::fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| s.trim_end_matches(['\n', '\r']).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;

    impl SecretProvider for Fixed {
        fn get(&self, name: &str) -> Option<String> {
            Some(format!("value-of-{name}"))
        }
    }

    #[test]
    fn stub_secrets_are_bound_to_the_spaces_that_list_them() {
        let access = crate::access::AccessConfig::parse(
            "spaces:\n  - {name: payments, stubSecrets: [pay-key]}\n  - {name: billing, stubSecrets: []}\n  - {name: shop}\n",
        )
        .unwrap();
        let s = StubSecrets::new(
            Arc::new(Fixed),
            vec!["pay-key".into(), "shared-key".into()],
            &access,
        );
        assert!(s.get_in(Some("payments"), "pay-key").is_some());
        assert!(s.get_in(Some("payments"), "shared-key").is_none());
        assert!(s.get_in(Some("billing"), "shared-key").is_none());
        assert!(s.get_in(Some("shop"), "pay-key").is_none());
        assert!(s.get_in(Some("shop"), "shared-key").is_some());
        assert!(s.get_in(None, "pay-key").is_some());
        assert!(s.get_in(None, "unlisted").is_none());
        assert!(s.get_in(Some("payments"), "unlisted").is_none());
    }

    #[test]
    fn secrets_from_dir_reject_traversal() {
        let dir = std::env::temp_dir().join(format!("fm-secrets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hook-key"), "abc\n").unwrap();
        let s = Secrets::new(Some(dir.clone()));
        assert_eq!(s.get("hook-key").as_deref(), Some("abc"));
        assert_eq!(s.get("../hook-key"), None);
        assert_eq!(s.get(".hidden"), None);
        assert_eq!(s.get("missing"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
