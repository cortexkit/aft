//! Usage reported by paid provider HTTP requests. No admission or pricing.

use serde::Serialize;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::net::Ipv4Addr;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Host;

pub const METHOD: &str = "spend.event.ingest";
pub const MODULE_ID: &str = "astrocyte";

mod projects;
mod queue;
pub use projects::{background_owner, track_project, ProjectStamp};
use queue::Queue;
pub use queue::{start, Reporter};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod testing;

thread_local! {
    static OWNER: RefCell<Owner> = RefCell::new(Owner::default());
}

pub fn current_owner() -> Owner {
    OWNER.with(|owner| owner.borrow().clone())
}

pub struct OwnerGuard(Owner, PhantomData<Rc<()>>);

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        OWNER.with(|owner| owner.replace(std::mem::take(&mut self.0)));
    }
}

/// Scope attribution to synchronous work on this thread. Callers wrapping a
/// worker handoff must capture the owner and reinstall it on the worker.
pub fn enter_owner(owner: Owner) -> OwnerGuard {
    OwnerGuard(OWNER.with(|slot| slot.replace(owner)), PhantomData)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Owner {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

impl Owner {
    pub fn from_stamp(stamp: Option<&subc_protocol::scope::ScopeStamp>) -> Self {
        let Some(stamp) = stamp else {
            return Self::default();
        };
        Self {
            agent_id: stamp
                .attributes
                .agent_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned(),
            project_id: stamp
                .project_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .cloned(),
        }
    }

    fn is_empty(&self) -> bool {
        self.agent_id.is_none() && self.project_id.is_none()
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkClass {
    Embedding,
    Rerank,
}

#[derive(Debug, Serialize)]
pub struct Event {
    #[serde(skip_serializing_if = "Option::is_none")]
    account_ref: Option<String>,
    /// The vault credential id of the key that paid for the call. The
    /// Spending Tracker prices the call from this credential (the part before
    /// the first `:` names the sign-in method). Absent when the key did not
    /// come from the vault, such as a key read from an environment variable.
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_selection: Option<String>,
    measurements: [Measurement; 1],
    model: String,
    occurred_at_ms: u64,
    #[serde(skip_serializing_if = "Owner::is_empty")]
    owner: Owner,
    producer: &'static str,
    producer_ref: String,
    provider: String,
    work_class: WorkClass,
}

#[derive(Debug, Serialize)]
struct Measurement {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    quantity_exponent: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quantity_units: Option<i64>,
    role: &'static str,
    source: &'static str,
    unit: &'static str,
}

#[derive(Clone, Debug)]
pub struct Provider {
    name: String,
    model: String,
    account_ref: Option<String>,
    work_class: WorkClass,
}

/// Prepared before one provider send; never reused for a second HTTP request.
pub struct Attempt {
    queue: Arc<Queue>,
    event: Event,
}

impl Attempt {
    pub fn mark_send_time(&mut self) {
        self.event.occurred_at_ms = epoch_ms();
    }

    pub fn report(mut self, tokens: Option<i64>) {
        if let Some(tokens) = tokens.filter(|&tokens| tokens >= 0) {
            self.event.measurements[0].quantity_units = Some(tokens);
            self.event.measurements[0].quantity_exponent = Some(0);
        }
        self.queue.push(self.event);
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Reqwest distinguishes explicit build/connect failures but can't tell us
/// whether an overall request timeout expired before or after transmission.
/// Treat ambiguous outcomes as usage without a quantity, never as spend.
pub fn outcome_unknown(error: &reqwest::Error) -> bool {
    !error.is_connect() && !error.is_builder()
}

fn is_local_host(host: Host<&str>) -> bool {
    fn is_local_v4(ip: Ipv4Addr) -> bool {
        ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
    }

    match host {
        Host::Domain(domain) => {
            // A fully qualified spelling such as host.local. is still local.
            let domain = domain.trim_end_matches('.');
            domain == "localhost" || domain.ends_with(".localhost") || domain.ends_with(".local")
        }
        Host::Ipv4(ip) => is_local_v4(ip),
        Host::Ipv6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip.to_ipv4_mapped().is_some_and(is_local_v4)
        }
    }
}

impl Provider {
    /// `account_ref` is the vault credential id of the key the provider is
    /// called with, or `None` when the key does not come from the vault.
    pub fn from_endpoint(
        endpoint: &url::Url,
        model: &str,
        account_ref: Option<&str>,
        work_class: WorkClass,
    ) -> Option<Self> {
        if is_local_host(endpoint.host()?) {
            return None;
        }
        let name = match endpoint.host_str()? {
            "api.openai.com" => "openai",
            "api.voyageai.com" => "voyage",
            "api.cohere.com" | "api.cohere.ai" => "cohere",
            "openrouter.ai" => "openrouter",
            host => host,
        };
        Some(Self {
            name: name.into(),
            model: model.into(),
            account_ref: account_ref.map(str::to_owned),
            work_class,
        })
    }

    pub fn prepare(&self, owner: Owner) -> Option<Attempt> {
        let queue = queue::current()?;
        let event = self.begin(owner)?;
        Some(Attempt { queue, event })
    }

    fn begin(&self, owner: Owner) -> Option<Event> {
        static NONCE: OnceLock<Option<u128>> = OnceLock::new();
        static NEXT_REF: AtomicU64 = AtomicU64::new(0);
        let nonce = NONCE
            .get_or_init(|| {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).ok()?;
                Some(u128::from_ne_bytes(bytes))
            })
            .as_ref()?;
        let sequence = NEXT_REF.fetch_add(1, Ordering::Relaxed);
        Some(Event {
            producer: "aft",
            producer_ref: format!("aft:{nonce:032x}-{sequence:x}"),
            occurred_at_ms: epoch_ms(),
            provider: self.name.clone(),
            model: self.model.clone(),
            account_ref: self.account_ref.clone(),
            // The account reference is the vault credential id of the
            // configured key, which is exactly what the auth selection names.
            auth_selection: self.account_ref.clone(),
            work_class: self.work_class,
            owner,
            measurements: [Measurement {
                role: "input",
                unit: "token",
                kind: "billed",
                source: "provider",
                quantity_units: None,
                quantity_exponent: None,
            }],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_usage_excludes_local_endpoint_hosts() {
        for host in [
            "localhost",
            "localhost.",
            "worker.localhost",
            "lm-studio.local",
            "LLAMA.local.",
            "127.0.0.1",
            "127.2.3.4",
            "[::1]", // Loopback
            "10.5.0.1",
            "172.16.0.1",
            "192.168.3.5",
            "[fc00::1]",
            "[fd01::1]", // Private
            "169.254.2.1",
            "[fe80::1]",
            "[febf::1]", // Link-local
            "0.0.0.0",
            "[::]", // Unspecified
            "[::ffff:127.0.0.1]",
            "[::ffff:192.168.3.5]",
            "[::ffff:169.254.2.1]",
            "[::ffff:0.0.0.0]",
        ] {
            let endpoint = url::Url::parse(&format!("http://{host}:1234/v1")).unwrap();
            for class in [WorkClass::Embedding, WorkClass::Rerank] {
                assert!(
                    Provider::from_endpoint(&endpoint, "model", None, class).is_none(),
                    "{host}"
                );
            }
        }
    }

    #[test]
    fn spend_usage_keeps_public_endpoint_hosts() {
        for (host, provider) in [
            ("api.openai.com", "openai"),
            ("localhost.example.com", "localhost.example.com"),
            ("api.local.example.com", "api.local.example.com"),
            ("172.32.0.1", "172.32.0.1"),
            ("[2001:4860::1]", "[2001:4860::1]"),
            ("[::ffff:8.8.8.8]", "[::ffff:808:808]"),
        ] {
            let endpoint = url::Url::parse(&format!("https://{host}/v1")).unwrap();
            let metadata =
                Provider::from_endpoint(&endpoint, "model", None, WorkClass::Embedding).unwrap();
            assert_eq!(metadata.name, provider, "{host}");
        }
    }
}
