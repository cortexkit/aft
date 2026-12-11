//! Usage reported by paid provider HTTP requests. No admission or pricing.

use serde::Serialize;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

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
    charge_basis: &'static str,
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

impl Provider {
    pub fn from_endpoint(
        endpoint: &url::Url,
        model: &str,
        account_ref: Option<&str>,
        work_class: WorkClass,
    ) -> Option<Self> {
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
            charge_basis: "metered_api",
            occurred_at_ms: epoch_ms(),
            provider: self.name.clone(),
            model: self.model.clone(),
            account_ref: self.account_ref.clone(),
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
