//! Loss-tolerant, bounded delivery of already-sanitized display snapshots.
//! A retry owns its first wire bytes; execution is never repeated for display.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cortexkit_role_tool_display::{
    canonical_body, validate_write, DisplayKind, DisplayLimits, DisplayWrite,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::Principal;

use super::display::counters::{count, Counter::*};

pub(in crate::subc) mod reads;
pub(crate) use reads::ReadCache;

pub const MAX_CALLS: usize = 64;
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) use crate::bash_background::frames::Identity;

#[derive(Clone)]
pub struct Entry {
    pub record_id: String,
    pub identity: Identity,
    pub kind: DisplayKind,
    pub body: Vec<u8>,
    pub frame: Vec<u8>,
    admitted: Instant,
    pub attempts: u8,
    pub next: Instant,
}

pub struct PreparedBatch {
    identity: Identity,
    pub writes: Vec<PreparedWrite>,
}

pub struct PreparedWrite {
    kind: DisplayKind,
    pub record_id: String,
    body: Vec<u8>,
    frame: Vec<u8>,
    arguments: Vec<u8>,
}

impl PreparedBatch {
    pub fn new(
        identity: Identity,
        snapshots: impl IntoIterator<Item = (DisplayKind, Value)>,
        limits: &DisplayLimits,
    ) -> Option<Self> {
        let writes: Vec<_> = snapshots
            .into_iter()
            .filter_map(|(kind, body)| PreparedWrite::new(&identity, kind, body, limits))
            .collect();
        (!writes.is_empty()).then_some(Self { identity, writes })
    }

    pub(super) fn contains_detail(&self) -> bool {
        self.writes
            .iter()
            .any(|write| write.kind == DisplayKind::Detail)
    }
}

impl PreparedWrite {
    fn new(
        identity: &Identity,
        kind: DisplayKind,
        body: Value,
        limits: &DisplayLimits,
    ) -> Option<Self> {
        let Value::Object(body) = body else {
            count(AdmitNotObject);
            return None;
        };
        let write = DisplayWrite::new(
            identity.runner.clone(),
            &identity.call_key,
            kind.clone(),
            &identity.schema_pin,
            body,
        );
        let Ok(body) = validate_write(&write, limits) else {
            count(AdmitInvalidWrite);
            return None;
        };
        let Ok(key) = cortexkit_role_tool_display::idempotency_key(
            &Principal::Reserved {
                module_id: "aft".into(),
            },
            &write,
        ) else {
            count(AdmitInvalidKey);
            return None;
        };
        let record_id = format!("{:x}", Sha256::digest(key));
        let Ok(arguments) = canonical_body(&super::records::object(json!(write))) else {
            count(AdmitArgumentsEncoding);
            return None;
        };
        let Ok(frame) = canonical_body(&super::records::object(
            json!({"name":"display.write","arguments": write}),
        )) else {
            count(AdmitFrameEncoding);
            return None;
        };
        if frame.len() >= 4 * 1024 * 1024 {
            count(AdmitFrameTooLarge);
            return None;
        }
        Some(Self {
            kind,
            record_id,
            body,
            frame,
            arguments,
        })
    }

    pub fn weight(&self) -> usize {
        self.frame.len().saturating_add(self.body.len())
    }
}

pub struct Outbox {
    pub entries: VecDeque<Entry>,
    pub bytes: usize,
    pub reads: ReadCache,
}

impl Outbox {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            reads: ReadCache::default(),
        }
    }

    #[cfg(feature = "test-hooks")]
    pub fn admit(
        &mut self,
        identity: Identity,
        kind: DisplayKind,
        body: Value,
        limits: &DisplayLimits,
        now: Instant,
    ) -> bool {
        PreparedBatch::new(identity, [(kind, body)], limits)
            .is_some_and(|batch| self.admit_batch(batch, now) != 0)
    }

    pub fn admit_batch(&mut self, batch: PreparedBatch, now: Instant) -> usize {
        let PreparedBatch { identity, writes } = batch;
        // The reply submits the record first. Keep each admission independent:
        // a rejected detail must not undo the record it would have accompanied.
        writes
            .into_iter()
            .map(|write| usize::from(self.admit_prepared(&identity, write, now)))
            .sum()
    }

    fn admit_prepared(&mut self, identity: &Identity, write: PreparedWrite, now: Instant) -> bool {
        if self.entries.iter().any(|entry| {
            entry.identity.runner == identity.runner
                && entry.identity.call_key == identity.call_key
                && entry.kind == write.kind
        }) {
            count(AdmitDuplicate);
            return false;
        }
        let calls: std::collections::HashSet<_> = self
            .entries
            .iter()
            .map(|entry| {
                (
                    serde_json::to_string(&entry.identity.runner).expect("principal"),
                    entry.identity.call_key.clone(),
                )
            })
            .collect();
        let this_call = (
            serde_json::to_string(&identity.runner).expect("principal"),
            identity.call_key.clone(),
        );
        if !calls.contains(&this_call) && calls.len() >= MAX_CALLS {
            count(AdmitCallCap);
            return false;
        }
        let weight = write.weight();
        // Shed queued details to make room for a record, not another detail.
        if write.kind != DisplayKind::Detail {
            while self.bytes.saturating_add(weight) > MAX_BYTES {
                let Some(index) = self
                    .entries
                    .iter()
                    .position(|e| e.kind == DisplayKind::Detail)
                else {
                    break;
                };
                let entry = self.entries.remove(index).unwrap();
                count(AdmitShedDetail);
                self.bytes -= entry.frame.len() + entry.body.len();
                self.reads.shed(&entry.record_id, now);
            }
        }
        if self.entries.len() >= MAX_CALLS * 3 {
            count(AdmitEntryCap);
            return false;
        }
        if self.bytes.saturating_add(weight) > MAX_BYTES {
            count(AdmitByteCap);
            return false;
        }
        self.bytes += weight;
        // Queue admission is the process-local commit point. Only committed
        // snapshots become readable or eligible for a bus wake.
        self.reads
            .insert(write.record_id.clone(), write.arguments, weight, now);
        self.entries.push_back(Entry {
            record_id: write.record_id,
            identity: identity.clone(),
            kind: write.kind,
            body: write.body,
            frame: write.frame,
            admitted: now,
            attempts: 0,
            next: now,
        });
        count(Admitted);
        true
    }

    pub fn pop_due(&mut self, now: Instant) -> Option<Entry> {
        let reads = &mut self.reads;
        self.entries.retain(|entry| {
            let keep = now.duration_since(entry.admitted) < EXPIRY && entry.attempts < 8;
            if !keep {
                count(if now.duration_since(entry.admitted) >= EXPIRY {
                    Expired
                } else {
                    AttemptsExhausted
                });
                self.bytes -= entry.frame.len() + entry.body.len();
                reads.push_finished(&entry.record_id, now);
            }
            keep
        });
        let index = self.entries.iter().position(|e| e.next <= now)?;
        let entry = self.entries.remove(index)?;
        self.bytes -= entry.frame.len() + entry.body.len();
        Some(entry)
    }

    pub fn next_wake_at(&self) -> Option<Instant> {
        self.entries
            .iter()
            .map(|entry| entry.next.min(entry.admitted + EXPIRY))
            .min()
    }

    pub fn retry(&mut self, mut entry: Entry, now: Instant) {
        entry.attempts += 1;
        if entry.attempts >= 8 || now.duration_since(entry.admitted) >= EXPIRY {
            count(if entry.attempts >= 8 {
                AttemptsExhausted
            } else {
                Expired
            });
            self.reads.push_finished(&entry.record_id, now);
            return;
        }
        let backoff = (250u64 << entry.attempts.saturating_sub(1)).min(30_000);
        // Stable bounded jitter avoids synchronization without changing payloads.
        let jitter = entry.body.len() as u64 % (backoff / 5 + 1);
        entry.next = now + Duration::from_millis(backoff + jitter);
        if self.bytes + entry.frame.len() + entry.body.len() <= MAX_BYTES
            && self.entries.len() < MAX_CALLS * 3
        {
            self.bytes += entry.frame.len() + entry.body.len();
            self.entries.push_back(entry);
            count(Retried);
        } else {
            count(RetryCapacity);
            self.reads.push_finished(&entry.record_id, now);
        }
    }
}

pub fn ceilings() -> DisplayLimits {
    DisplayLimits::new(
        16_384,
        crate::bash_background::frames::MAX_BASH_DETAIL_BYTES,
        16_384,
        0,
    )
}
