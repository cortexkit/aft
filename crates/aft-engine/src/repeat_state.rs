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
const MAX_SETTLED_ASK_TOKENS_PER_SESSION: usize = 256;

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
}

#[derive(Debug)]
struct PendingPermissionAsk {
    token: String,
    key: RepeatKey,
    created_at: Instant,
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
    /// In-flight permission asks awaiting either an approved retry (which
    /// consumes the token and records the real response) or a terminal refusal
    /// (`settle_permission_denial_at`). Stored apart from `calls` so:
    /// - Pending asks never inflate completed repeat counts or trigger
    ///   `outputs_identical` drift against sibling finished calls.
    /// - Unrelated workspace mutations / session clears / read-attachment
    ///   resets never drop an in-flight ask before its retry or denial arrives.
    pending_asks: VecDeque<PendingPermissionAsk>,
    /// Bounded FIFO of ask tokens already finalized (via approved completion
    /// or `settle_permission_denial_at`) so replayed retries or duplicate
    /// denial settlements cannot double-count a single logical call.
    settled_ask_tokens: VecDeque<String>,
}

impl SessionRepeatState {
    fn is_token_settled(&self, token: &str) -> bool {
        self.settled_ask_tokens.iter().any(|seen| seen == token)
    }

    fn record_settled_token(&mut self, token: String) {
        if self.is_token_settled(&token) {
            return;
        }
        self.settled_ask_tokens.push_back(token);
        while self.settled_ask_tokens.len() > MAX_SETTLED_ASK_TOKENS_PER_SESSION {
            self.settled_ask_tokens.pop_front();
        }
    }

    fn expire_pending_asks(&mut self, now: Instant) {
        self.pending_asks
            .retain(|ask| now.saturating_duration_since(ask.created_at) <= KEY_IDLE_EXPIRY);
    }

    fn push_pending_ask(&mut self, ask: PendingPermissionAsk) {
        self.pending_asks.push_back(ask);
        while self.pending_asks.len() > MAX_RECENT_CALLS_PER_SESSION {
            self.pending_asks.pop_front();
        }
    }

    fn last_activity_at(&self) -> Option<Instant> {
        let last_call = self.calls.back().map(|call| call.observed_at);
        let last_ask = self.pending_asks.back().map(|ask| ask.created_at);
        match (last_call, last_ask) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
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
            now,
        )
    }

    #[doc(hidden)]
    pub fn observe_output_at(
        &self,
        session_id: &str,
        call: &RepeatObservation,
        output: RepeatOutput,
        now: Instant,
    ) -> Option<RepeatIntervention> {
        self.observe_output_with_permission_at(
            session_id,
            call,
            output,
            false,
            None,
            String::new,
            now,
        )
        .0
    }

    /// Observe a call with permission-negotiation awareness:
    ///
    /// - `permission_ask`: this response is a permission/approval ask
    ///   (`permission_required`, `access_ask_required`, `sandbox_escape_required`).
    ///   An ask is stored provisionally under an engine-owned token without
    ///   hashing its prompt text as tool output and never emits a reminder.
    /// - `retry_ask_token`: identifies the exact pending ask that this retry
    ///   continues. Only when `(session, key, token)` matches an existing
    ///   provisional slot is that slot replaced in place (and its token reused
    ///   on a multi-round ask); an unmatched or forged token never hijacks
    ///   another call's slot and never becomes the returned token.
    /// - When `permission_ask` is `false`, real tool outputs are compared
    ///   against non-provisional entries only, so an unmatched provisional ask
    ///   never makes identical real outputs look like they changed.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn observe_output_with_permission_at(
        &self,
        session_id: &str,
        call: &RepeatObservation,
        output: RepeatOutput,
        permission_ask: bool,
        retry_ask_token: Option<&str>,
        mint_ask_token: impl FnOnce() -> String,
        now: Instant,
    ) -> (Option<RepeatIntervention>, Option<String>) {
        let key = (!call.is_reset_only()).then(|| RepeatKey {
            tool: call.tool.clone(),
            input_hash: hash_value(&call.semantic_key),
        });
        let mut sessions = self.sessions.lock();
        sessions.retain(|existing_id, state| {
            existing_id == session_id
                || state
                    .last_activity_at()
                    .is_some_and(|last| now.saturating_duration_since(last) <= SESSION_IDLE_EXPIRY)
        });
        let Some(key) = key else {
            if !permission_ask {
                // Completed non-shell mutations clear completed read history
                // while preserving any concurrent in-flight permission asks so
                // their retries/denials still match cleanly.
                if let Some(session) = sessions.get_mut(session_id) {
                    session.calls.clear();
                    if session.pending_asks.is_empty() && session.settled_ask_tokens.is_empty() {
                        sessions.remove(session_id);
                    }
                }
            }
            return (None, None);
        };
        if call.mutating && !permission_ask {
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
        session.expire_pending_asks(now);

        // If a retry replays an ask token that was already settled (for
        // example, raced with a terminal denial or duplicated on retry), do not
        // double-count this logical call.
        if let Some(token) = retry_ask_token {
            if session.is_token_settled(token) {
                return (None, permission_ask.then(|| token.to_string()));
            }
        }

        // Consume only the exact in-flight permission ask that this retry
        // answers, keyed by both `key` and `token`.
        let matched_token = retry_ask_token.and_then(|token| {
            let index = session
                .pending_asks
                .iter()
                .rposition(|ask| ask.key == key && ask.token == token)?;
            session.pending_asks.remove(index);
            Some(token.to_string())
        });

        if permission_ask {
            // Retire the previous round's token before issuing a fresh token
            // for this prompt so a stale denial or late response from an
            // earlier round can never settle the newer prompt.
            if let Some(previous_token) = matched_token {
                session.record_settled_token(previous_token);
            }
            let assigned = mint_ask_token();
            session.push_pending_ask(PendingPermissionAsk {
                token: assigned.clone(),
                key,
                created_at: now,
            });
            // Never emit a repeat reminder on an intermediate permission ask:
            // hosts parse asks as permission prompts and discard ask text on
            // denial. Terminal denials are settled explicitly via
            // `settle_permission_denial_at`.
            return (None, Some(assigned));
        }

        if let Some(token) = matched_token {
            session.record_settled_token(token);
        }

        // A changed attachment is new material to read, even if the rendered
        // summary is unchanged. Restart just this read's completed repetition
        // history (pending asks live separately and are naturally preserved).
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

        (
            evaluate_repeat_intervention(session, &key, &call.tool, now),
            None,
        )
    }

    /// Finalize a permission ask that the host or daemon terminated with a
    /// refusal (user denied, policy denied, no permission UI, or negotiation
    /// stalled).
    ///
    /// Requires a live pending ask slot matching `ask_token` in `session_id`.
    /// Settling the same token twice is a no-op, and unknown/forged tokens
    /// never fabricate repeat-breaker observations.
    #[doc(hidden)]
    pub fn settle_permission_denial_at(
        &self,
        session_id: &str,
        ask_token: &str,
        output: RepeatOutput,
        now: Instant,
    ) -> Option<RepeatIntervention> {
        if ask_token.is_empty() {
            return None;
        }
        let mut sessions = self.sessions.lock();
        sessions.retain(|existing_id, state| {
            existing_id == session_id
                || state
                    .last_activity_at()
                    .is_some_and(|last| now.saturating_duration_since(last) <= SESSION_IDLE_EXPIRY)
        });
        let session = sessions.get_mut(session_id)?;
        session.expire_idle_keys(now);
        session.expire_pending_asks(now);
        if session.is_token_settled(ask_token) {
            return None;
        }

        let index = session
            .pending_asks
            .iter()
            .rposition(|ask| ask.token == ask_token)?;
        let entry = session.pending_asks.remove(index)?;
        let key = entry.key;
        let tool = key.tool.clone();
        session.record_settled_token(ask_token.to_string());

        session.make_room_for_key(&key);
        session.push_call(RecentCall {
            key: key.clone(),
            output,
            observed_at: now,
        });

        evaluate_repeat_intervention(session, &key, &tool, now)
    }

    /// Clear completed repeat observations for `session_id` (e.g. after a
    /// shell command or partial batch mutation changed workspace files) while
    /// preserving unrelated in-flight `pending_asks` and `settled_ask_tokens`
    /// so any concurrent permission retry or terminal denial still resolves
    /// cleanly.
    ///
    /// When `call` and `retire_ask_token` are provided (e.g. an approved shell
    /// command that changed files finished after an ask), retire only a pending
    /// ask whose `(key, token)` matches that call and record its token as
    /// settled so a late denial cannot record a phantom refusal for a call that
    /// already finished — without ever retiring or settling another call's ask.
    pub fn clear_completed_history_and_retire_ask(
        &self,
        session_id: &str,
        call: Option<&RepeatObservation>,
        retire_ask_token: Option<&str>,
    ) {
        let retire_key = call
            .filter(|call| !call.is_reset_only())
            .map(|call| RepeatKey {
                tool: call.tool.clone(),
                input_hash: hash_value(&call.semantic_key),
            });
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get_mut(session_id) {
            session.calls.clear();
            if let (Some(key), Some(token)) = (
                retire_key,
                retire_ask_token.filter(|token| !token.is_empty()),
            ) {
                if let Some(index) = session
                    .pending_asks
                    .iter()
                    .rposition(|ask| ask.key == key && ask.token == token)
                {
                    session.pending_asks.remove(index);
                    session.record_settled_token(token.to_string());
                }
            }
            if session.pending_asks.is_empty() && session.settled_ask_tokens.is_empty() {
                sessions.remove(session_id);
            }
        }
    }

    pub fn clear_completed_history(&self, session_id: &str) {
        self.clear_completed_history_and_retire_ask(session_id, None, None);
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
            .filter(|(_, state)| !state.calls.is_empty())
            .map(|(session, state)| (session.clone(), state.calls.len()))
            .collect()
    }
}

fn evaluate_repeat_intervention(
    session: &SessionRepeatState,
    key: &RepeatKey,
    tool: &str,
    now: Instant,
) -> Option<RepeatIntervention> {
    let mut matching = session.calls.iter().filter(|call| &call.key == key);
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
        tool: tool.to_string(),
        count,
        span,
        outputs_identical,
    })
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
    fn clearing_one_session_preserves_other_sessions_repeat_keys() {
        let breaker = RepeatBreaker::default();
        let call = RepeatObservation {
            tool: "bash_status".into(),
            semantic_key: "task-1".into(),
            mutating: false,
        };
        let now = Instant::now();
        for session in ["owner", "other"] {
            assert!(breaker
                .observe_output_at(session, &call, RepeatOutput::default(), now)
                .is_none());
        }
        assert_eq!(
            breaker.session_call_counts(),
            HashMap::from([("owner".into(), 1), ("other".into(), 1)])
        );
        breaker.clear_session("owner");
        assert_eq!(
            breaker.session_call_counts(),
            HashMap::from([("other".into(), 1)])
        );
    }
}
