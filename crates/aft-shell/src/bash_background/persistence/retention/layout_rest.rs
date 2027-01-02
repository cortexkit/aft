use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const MAX_RESTING_LAYOUTS: usize = 2_048;
const LAYOUT_REST: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LayoutCheck {
    Gone,
    Folder,
    Keep,
}

struct RestingLayout {
    path: PathBuf,
    fallback_session: Option<String>,
    state: Observation,
}

#[derive(Clone, Copy)]
pub(super) enum LayoutSource<'a> {
    Recorded(&'a Path),
    Storage(&'a Path, &'a str),
}

impl<'a> LayoutSource<'a> {
    fn key(self) -> (&'a Path, Option<&'a str>) {
        match self {
            Self::Recorded(session_dir) => (session_dir, None),
            Self::Storage(root, session) => (root, Some(session)),
        }
    }
}

enum Observation {
    Checking(u64),
    Resting(Instant),
}

#[derive(Default)]
struct LayoutRest {
    layouts: HashMap<String, RestingLayout>,
    next_probe: u64,
    next_expiry: Option<Instant>,
}

impl LayoutRest {
    fn begin(&mut self, task_id: &str, source: LayoutSource<'_>, now: Instant) -> Option<u64> {
        if self.layouts.len() >= MAX_RESTING_LAYOUTS
            && self.next_expiry.is_some_and(|expiry| now >= expiry)
        {
            self.next_expiry = None;
            self.layouts.retain(|_, entry| match entry.state {
                Observation::Checking(_) => true,
                Observation::Resting(expiry) => {
                    if now >= expiry {
                        return false;
                    }
                    self.next_expiry =
                        Some(self.next_expiry.map_or(expiry, |next| next.min(expiry)));
                    true
                }
            });
        }
        if self.layouts.len() >= MAX_RESTING_LAYOUTS && !self.layouts.contains_key(task_id) {
            return None;
        }
        let token = self.next_probe;
        self.next_probe = token.wrapping_add(1);
        let (path, fallback_session) = source.key();
        self.layouts.insert(
            task_id.to_owned(),
            RestingLayout {
                path: path.to_path_buf(),
                fallback_session: fallback_session.map(str::to_owned),
                state: Observation::Checking(token),
            },
        );
        Some(token)
    }

    fn finish(&mut self, task_id: &str, token: u64, now: Instant, result: LayoutCheck) {
        let Some(entry) = self.layouts.get_mut(task_id) else {
            return;
        };
        // AFT cleanup can remove an entry while its filesystem check is in
        // flight. Only the check that still owns the entry can set its rest.
        if !matches!(entry.state, Observation::Checking(active) if active == token) {
            return;
        }
        if result == LayoutCheck::Folder {
            let expiry = now + LAYOUT_REST;
            entry.state = Observation::Resting(expiry);
            self.next_expiry = Some(self.next_expiry.map_or(expiry, |next| next.min(expiry)));
        } else {
            self.layouts.remove(task_id);
        }
    }
}

fn layout_rest() -> &'static Mutex<LayoutRest> {
    static REST: OnceLock<Mutex<LayoutRest>> = OnceLock::new();
    REST.get_or_init(Mutex::default)
}

pub(in super::super) fn forget_removed_layout(task_id: &str) {
    layout_rest().lock().layouts.remove(task_id);
}

pub(super) fn check(
    source: LayoutSource<'_>,
    task_id: &str,
    now: Instant,
    probe: impl FnOnce() -> LayoutCheck,
) -> LayoutCheck {
    let cache = layout_rest();
    let token = {
        let mut rest = cache.lock();
        if rest.layouts.get(task_id).is_some_and(|entry| {
            (entry.path.as_path(), entry.fallback_session.as_deref()) == source.key()
                && matches!(entry.state, Observation::Resting(expiry) if now < expiry)
        }) {
            return LayoutCheck::Folder;
        }
        rest.begin(task_id, source, now)
    };

    #[cfg(test)]
    PROBES.set(PROBES.get() + 1);
    let result = probe();
    if let Some(token) = token {
        cache.lock().finish(task_id, token, now, result);
    }
    result
}

#[cfg(test)]
thread_local! {
    pub(super) static PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_retention_layout_rest_expires_and_cannot_reinsert_after_removal() {
        let source = LayoutSource::Recorded(Path::new("expiry-test"));
        let now = Instant::now();
        let inspect = |task, elapsed, status| check(source, task, now + elapsed, || status);
        assert_eq!(
            inspect("expiry-test", Duration::ZERO, LayoutCheck::Folder),
            LayoutCheck::Folder
        );
        assert_eq!(
            inspect("expiry-test", Duration::from_secs(3599), LayoutCheck::Gone),
            LayoutCheck::Folder
        );
        assert_eq!(
            inspect("expiry-test", Duration::from_secs(3600), LayoutCheck::Gone),
            LayoutCheck::Gone
        );

        assert_eq!(
            check(source, "removal-race", now, || {
                forget_removed_layout("removal-race");
                LayoutCheck::Folder
            }),
            LayoutCheck::Folder
        );
        assert_eq!(
            inspect("removal-race", Duration::ZERO, LayoutCheck::Gone),
            LayoutCheck::Gone
        );
    }
}
