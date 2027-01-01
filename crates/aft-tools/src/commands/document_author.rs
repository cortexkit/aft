//! The daemon can supply attribution for the current tool call without exposing
//! its route or identity service to the edit handlers.

use std::cell::RefCell;
use std::time::{Duration, Instant};

type Lookup = Box<dyn Fn(Instant) -> Option<String>>;

thread_local! {
    static LOOKUP: RefCell<Option<Lookup>> = const { RefCell::new(None) };
}

pub(super) const DEFAULT: &str = "CortexKit";

/// Bind an optional lookup to synchronous tool work on this thread.
#[doc(hidden)]
pub fn with_lookup<F, R>(lookup: Option<F>, work: impl FnOnce() -> R) -> R
where
    F: Fn(Instant) -> Option<String> + 'static,
{
    struct Restore(Option<Lookup>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOOKUP.with(|slot| slot.replace(self.0.take()));
        }
    }
    let lookup = lookup.map(|lookup| Box::new(lookup) as Lookup);
    let _restore = Restore(LOOKUP.with(|slot| slot.replace(lookup)));
    work()
}

pub(super) fn available() -> bool {
    LOOKUP.with(|slot| slot.borrow().is_some())
}

fn valid(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= 255
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{fffe}' | '\u{ffff}'))
}

/// Keep the decision only for the life of one document's edit. In particular,
/// a patch with several hunks for the same document must not repeat a lookup.
#[derive(Default)]
pub(super) struct PendingAuthor(Option<String>);

impl PendingAuthor {
    pub(super) fn known(&self) -> Option<&str> {
        self.0.as_deref()
    }

    pub(super) fn resolve(&mut self, deadline: Instant) -> &str {
        debug_assert!(self.0.is_none());
        let now = Instant::now();
        let until = deadline.min(now + Duration::from_secs(1));
        let name = (until > now)
            .then(|| LOOKUP.with(|slot| slot.borrow().as_ref().and_then(|lookup| lookup(until))))
            .flatten()
            .filter(|name| valid(name));
        self.0.insert(name.unwrap_or_else(|| DEFAULT.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_author_rejects_bad_names_and_keeps_foreign_xml_text() {
        let deadline = Instant::now() + Duration::from_secs(30);
        for (name, expected) in [
            ("Ada & Éva \"李\"".to_owned(), true),
            ("é".repeat(255), true),
            ("é".repeat(256), false),
            (" ".to_owned(), false),
            ("Ada\tLin".to_owned(), false),
            ("Ada\u{85}".to_owned(), false),
            ("Ada\u{fffe}".to_owned(), false),
        ] {
            let returned = name.clone();
            with_lookup(Some(move |_| Some(returned.clone())), || {
                let mut author = PendingAuthor::default();
                assert_eq!(
                    author.resolve(deadline),
                    if expected { &name } else { DEFAULT }
                );
                assert!(author.known().is_some());
            });
        }
    }
}
