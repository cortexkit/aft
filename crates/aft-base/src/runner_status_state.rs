//! Coalesced per-session status values; transport and publication stay with the consumer.

use bytes::Bytes;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, OnceLock, Weak},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;

use crate::memory::MemoryEstimate;

static CHANGED: Notify = Notify::const_new();
static SESSIONS: LazyLock<parking_lot::Mutex<Sessions>> = LazyLock::new(|| {
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    parking_lot::Mutex::new(Sessions::new(start))
});

pub type Snapshot = Vec<(Arc<str>, Arc<Segment>)>;

pub struct Segment {
    pub text: String,
    pub generation: u64,
    pub live: Weak<()>,
    key: Arc<OnceLock<String>>,
    value: OnceLock<Option<Bytes>>,
}

impl Segment {
    /// Cache the rendered key across updates to the same session.
    pub fn key(&self, render: impl FnOnce() -> String) -> &str {
        self.key.get_or_init(render)
    }

    /// Cache the rendered value, or its omission, for this segment.
    pub fn value(&self, render: impl FnOnce() -> Option<Bytes>) -> Option<&Bytes> {
        self.value.get_or_init(render).as_ref()
    }
}
#[derive(Default)]
struct Session {
    routes: HashSet<usize>,
    segment: Option<Arc<Segment>>,
    live: Arc<()>,
}
test_support_visibility! {
struct Sessions {
    live: HashMap<Arc<str>, Session>,
    // Seed at process start to fence previous-process generations, assuming
    // no more than one segment change per millisecond of process lifetime and
    // no backwards wall-clock step across restarts. The high-water mark also
    // fences a reopened session without retaining ended sessions in memory.
    generation_floor: u64,
}
}
impl Sessions {
    fn retained_memory(&self) -> MemoryEstimate {
        let mut bytes = self.live.capacity() * size_of::<(Arc<str>, Session)>();
        let mut routes = 0;
        let mut segments = 0;
        let mut rendered_bytes = 0;
        for (key, session) in &self.live {
            routes += session.routes.len();
            bytes += key.len() + session.routes.capacity() * size_of::<usize>();
            if let Some(segment) = &session.segment {
                segments += 1;
                rendered_bytes += segment.text.capacity()
                    + segment.key.get().map_or(0, String::capacity)
                    + segment
                        .value
                        .get()
                        .and_then(Option::as_ref)
                        .map_or(0, Bytes::len);
                bytes += size_of::<Segment>() + size_of::<OnceLock<String>>();
            }
        }
        MemoryEstimate::partial((bytes + rendered_bytes) as u64)
            .count("sessions", self.live.len())
            .count("capacity", self.live.capacity())
            .count("routes", routes)
            .count("segments", segments)
            .count("rendered_bytes", rendered_bytes)
            .gap("transport_readers_and_shared_buffer_spare_capacity")
    }

    test_support_visibility! {
        fn new(start_ms: u64) -> Self {
            Self {
                live: HashMap::new(),
                generation_floor: start_ms,
            }
        }
    }
    test_support_visibility! {
        fn bound(&mut self, route: usize, session: &str) {
            self.live
                .entry(session.into())
                .or_default()
                .routes
                .insert(route);
        }
    }
    test_support_visibility! {
        fn unbound(&mut self, route: usize, session: &str) {
            if let Some(live) = self.live.get_mut(session) {
                live.routes.remove(&route);
                if live.routes.is_empty() {
                    self.live.remove(session);
                }
            }
        }
    }
    test_support_visibility! {
        fn publish(&mut self, session: &str, text: &str) -> bool {
            let Some(live) = self.live.get_mut(session) else {
                return false;
            };
            if live.segment.as_ref().is_some_and(|old| old.text == text) {
                return false;
            }
            let generation = live
                .segment
                .as_ref()
                .map_or(self.generation_floor, |old| old.generation)
                + 1;
            self.generation_floor = self.generation_floor.max(generation);
            live.segment = Some(Arc::new(Segment {
                text: text.into(),
                generation,
                live: Arc::downgrade(&live.live),
                key: live.segment.as_ref().map_or_else(Arc::default, |old| old.key.clone()),
                value: OnceLock::new(),
            }));
            true
        }
    }
    test_support_visibility! {
        fn snapshot_into(&self, values: &mut Snapshot) {
            debug_assert!(values.is_empty());
            values.extend(self.live.iter().filter_map(|(session, live)| {
                Some((session.clone(), live.segment.as_ref()?.clone()))
            }));
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self) -> Snapshot {
        let mut values = Snapshot::new();
        self.snapshot_into(&mut values);
        values
    }
}

pub fn initialize() {
    LazyLock::force(&SESSIONS);
}

/// Report session and segment storage without waiting for status publication.
pub fn retained_memory() -> MemoryEstimate {
    SESSIONS
        .try_lock()
        .map_or_else(MemoryEstimate::busy, |sessions| sessions.retained_memory())
}
pub fn route_bound(route: usize, session: &str) {
    SESSIONS.lock().bound(route, session);
}
pub fn route_unbound(route: usize, session: &str) {
    SESSIONS.lock().unbound(route, session);
    CHANGED.notify_one();
}
pub fn has_bound_session(session: &str) -> bool {
    SESSIONS.lock().live.contains_key(session)
}
pub fn publish(session: &str, text: &str) {
    if SESSIONS.lock().publish(session, text) {
        CHANGED.notify_one();
    }
}

pub fn snapshot_segments(values: &mut Snapshot) {
    SESSIONS.lock().snapshot_into(values);
}
pub fn notifier() -> &'static Notify {
    &CHANGED
}
#[cfg(any(test, feature = "test-support"))]
pub fn segment_for_test(session: &str) -> Option<Arc<Segment>> {
    SESSIONS
        .lock()
        .live
        .get(session)
        .and_then(|live| live.segment.clone())
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn owner_census_runner_sessions_follow_route_lifetime() {
        let mut sessions = Sessions::new(0);
        sessions.bound(1, "session");
        sessions.bound(2, "session");
        sessions.publish("session", "first segment");
        let active = sessions.retained_memory();
        assert_eq!(active.counts["sessions"], 1);
        assert_eq!(active.counts["segments"], 1);
        assert_eq!(active.counts["routes"], 2);
        assert!(active.counts["rendered_bytes"] > 0);
        sessions.unbound(1, "session");
        assert_eq!(sessions.retained_memory().counts["routes"], 1);
        sessions.unbound(2, "session");
        let closed = sessions.retained_memory();
        assert_eq!(closed.counts["sessions"], 0);
        assert_eq!(closed.counts["segments"], 0);
        assert_eq!(closed.counts["rendered_bytes"], 0);
        assert!(closed.estimated_bytes < active.estimated_bytes);
    }
}
