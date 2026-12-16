//! Per-session repeat observations, independent of tool argument preparation.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const FIRE_COUNT: u64 = 3;
const ESCALATE_COUNT: u64 = 6;
const MIN_SPAN: Duration = Duration::from_secs(30);
pub(crate) const KEY_IDLE_EXPIRY: Duration = Duration::from_secs(10 * 60);
const SESSION_IDLE_EXPIRY: Duration = KEY_IDLE_EXPIRY;
const MAX_RECENT_CALLS_PER_SESSION: usize = 256;
const MAX_LIVE_KEYS_PER_SESSION: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatIntervention {
    pub tool: String,
    pub count: u64,
    pub span: Duration,
    pub outputs_identical: bool,
}

#[derive(Debug, Clone)]
pub struct RepeatObservation {
    pub tool: String,
    pub semantic_key: String,
    pub mutating: bool,
}

impl RepeatObservation {
    #[doc(hidden)]
    pub fn is_reset_only(&self) -> bool {
        self.mutating && !matches!(self.tool.as_str(), "bash" | "powershell")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RepeatKey {
    tool: String,
    input_hash: u64,
    codemode_run_id: Option<String>,
}

#[derive(Debug)]
struct RecentCall {
    key: RepeatKey,
    output: RepeatOutput,
    observed_at: Instant,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct RepeatOutput {
    pub text_hash: u64,
    pub attachment_hash: Option<u64>,
}

#[derive(Debug, Default)]
struct SessionRepeatState {
    calls: VecDeque<RecentCall>,
}

impl SessionRepeatState {
    fn latest_calls(&self) -> HashMap<RepeatKey, Instant> {
        let mut latest = HashMap::new();
        for call in &self.calls {
            latest.insert(call.key.clone(), call.observed_at);
        }
        latest
    }

    fn expire_idle_keys(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .latest_calls()
            .into_iter()
            .filter(|(_, last_seen)| now.saturating_duration_since(*last_seen) > KEY_IDLE_EXPIRY)
            .map(|(key, _)| key)
            .collect();
        if !expired.is_empty() {
            self.calls
                .retain(|call| !expired.iter().any(|key| key == &call.key));
        }
    }

    fn make_room_for_key(&mut self, key: &RepeatKey) {
        let latest = self.latest_calls();
        if latest.contains_key(key) || latest.len() < MAX_LIVE_KEYS_PER_SESSION {
            return;
        }
        let oldest = latest
            .into_iter()
            .min_by(|(left_key, left_seen), (right_key, right_seen)| {
                left_seen
                    .cmp(right_seen)
                    .then_with(|| left_key.tool.cmp(&right_key.tool))
                    .then_with(|| left_key.input_hash.cmp(&right_key.input_hash))
                    .then_with(|| left_key.codemode_run_id.cmp(&right_key.codemode_run_id))
            })
            .map(|(key, _)| key);
        if let Some(oldest) = oldest {
            self.calls.retain(|call| call.key != oldest);
        }
    }

    fn push_call(&mut self, call: RecentCall) {
        self.calls.push_back(call);
        while self.calls.len() > MAX_RECENT_CALLS_PER_SESSION {
            self.calls.pop_front();
        }
    }
}

#[derive(Debug, Default)]
pub struct RepeatBreaker {
    sessions: Mutex<HashMap<String, SessionRepeatState>>,
}

impl RepeatBreaker {
    pub fn observe(
        &self,
        session_id: &str,
        call: &RepeatObservation,
        output_hash: u64,
    ) -> Option<RepeatIntervention> {
        self.observe_at(session_id, call, output_hash, Instant::now())
    }

    #[doc(hidden)]
    pub fn observe_at(
        &self,
        session_id: &str,
        call: &RepeatObservation,
        output_hash: u64,
        now: Instant,
    ) -> Option<RepeatIntervention> {
        self.observe_output_at(
            session_id,
            call,
            RepeatOutput {
                text_hash: output_hash,
                attachment_hash: None,
            },
            None,
            now,
        )
    }

    #[doc(hidden)]
    pub fn observe_output_at(
        &self,
        session_id: &str,
        call: &RepeatObservation,
        output: RepeatOutput,
        codemode_run_id: Option<&str>,
        now: Instant,
    ) -> Option<RepeatIntervention> {
        let key = (!call.is_reset_only()).then(|| RepeatKey {
            tool: call.tool.clone(),
            input_hash: hash_value(&call.semantic_key),
            codemode_run_id: codemode_run_id.map(str::to_owned),
        });
        let mut sessions = self.sessions.lock();
        sessions.retain(|existing_id, state| {
            existing_id == session_id
                || state.calls.back().is_some_and(|last_call| {
                    now.saturating_duration_since(last_call.observed_at) <= SESSION_IDLE_EXPIRY
                })
        });
        let Some(key) = key else {
            sessions.remove(session_id);
            return None;
        };
        if call.mutating {
            if let Some(session) = sessions.get_mut(session_id) {
                // Task snapshots observe a background task, not the workspace.
                // Keep them and shell calls so interleaved polling is counted.
                session.calls.retain(|previous| {
                    matches!(
                        previous.key.tool.as_str(),
                        "bash" | "powershell" | "bash_status" | "bash_watch"
                    )
                });
            }
        }
        let session = sessions.entry(session_id.to_string()).or_default();
        session.expire_idle_keys(now);
        // A changed attachment is new material to read, even if the rendered
        // summary is unchanged. Restart just this read's repetition count.
        if call.tool == "read"
            && session
                .calls
                .iter()
                .rev()
                .find(|previous| previous.key == key)
                .is_some_and(|previous| previous.output.attachment_hash != output.attachment_hash)
        {
            session.calls.retain(|previous| previous.key != key);
        }
        session.make_room_for_key(&key);
        session.push_call(RecentCall {
            key: key.clone(),
            output,
            observed_at: now,
        });

        let mut matching = session.calls.iter().filter(|call| call.key == key);
        let first = matching
            .next()
            .expect("the call inserted above must remain in the bounded ring");
        let first_seen = first.observed_at;
        let first_output = first.output;
        let mut count = 1_u64;
        let mut outputs_identical = true;
        for call in matching {
            count = count.saturating_add(1);
            outputs_identical &= call.output == first_output;
        }

        let span = now.saturating_duration_since(first_seen);
        if count < FIRE_COUNT || span < MIN_SPAN {
            return None;
        }

        Some(RepeatIntervention {
            tool: call.tool.clone(),
            count,
            span,
            outputs_identical,
        })
    }

    pub fn clear_session(&self, session_id: &str) {
        self.sessions.lock().remove(session_id);
    }

    pub fn clear(&self) {
        self.sessions.lock().clear();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn session_call_counts(&self) -> HashMap<String, usize> {
        self.sessions
            .lock()
            .iter()
            .map(|(session, state)| (session.clone(), state.calls.len()))
            .collect()
    }
}

#[doc(hidden)]
pub fn hash_value(value: &impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub fn escalation_starts_at(count: u64) -> bool {
    count >= ESCALATE_COUNT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_the_owner_session_clears_run_scoped_repeat_keys() {
        let breaker = RepeatBreaker::default();
        let call = RepeatObservation {
            tool: "bash_status".into(),
            semantic_key: "task-1".into(),
            mutating: false,
        };
        let now = Instant::now();
        for run in [None, Some("run-1"), Some("run-2")] {
            assert!(breaker
                .observe_output_at("owner", &call, RepeatOutput::default(), run, now)
                .is_none());
        }
        assert_eq!(
            breaker.session_call_counts(),
            HashMap::from([("owner".into(), 3)])
        );
        breaker.clear_session("owner");
        assert!(breaker.session_call_counts().is_empty());
    }
}
