//! Which repositories are known to have a bot, for the automatic mode.
//!
//! The answer comes from the last complete list of Service Connections. It
//! outlives everything that is no such answer: a restart of either side, a
//! refused or missing reply, and a Service Connections that stops offering the
//! list. Only a newer list takes a repository out.
//!
//! The list in force is on disk already ([`super::FILE_NAME`]). A second file
//! exists only while more is known than that list says.

use super::*;

pub(super) const KNOWN_FILE_NAME: &str = "gh-known-bots.json";
/// After a start, Service Connections can be behind for some seconds and then
/// answers with an older list. One that is older than the last must be
/// confirmed after this time before it takes a repository out.
pub(super) const OLDER_LIST_HOLDS_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Known {
    /// No list was ever read here.
    #[default]
    Never,
    List(Arc<OwnerList>),
    /// A list was read, but its record is damaged: any repository may be in it.
    Lost,
}

/// What is known about the bot of one repository.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::gh_shim) enum Bot {
    None,
    /// The list in force names its owner.
    Listed,
    /// It has a bot, or may have one, but the list in force doesn't say so.
    Unread,
}

/// What a shell finds on disk.
pub(in crate::gh_shim) struct Bots {
    view: OwnerView,
    known: Known,
}

impl Bots {
    pub(in crate::gh_shim) fn read(root: &Path) -> Self {
        let (view, known) = load(root);
        Self { view, known }
    }

    pub(in crate::gh_shim) fn any(&self) -> bool {
        any(&self.view, &self.known)
    }

    pub(in crate::gh_shim) fn of(&self, repository: &str) -> Bot {
        bot_of(&self.view, &self.known, repository)
    }
}

pub(super) fn bot_of(view: &OwnerView, known: &Known, repository: &str) -> Bot {
    match (view, known) {
        (OwnerView::Live(Some(list)), _) if list.owner(repository).is_some() => Bot::Listed,
        (_, Known::Lost) => Bot::Unread,
        (_, Known::List(list)) if list.owner(repository).is_some() => Bot::Unread,
        _ => Bot::None,
    }
}

pub(super) fn any(view: &OwnerView, known: &Known) -> bool {
    let listed = |list: &OwnerList| !list.owners.is_empty();
    matches!(view, OwnerView::Live(Some(list)) if listed(list))
        || match known {
            Known::Never => false,
            Known::List(list) => listed(list),
            Known::Lost => true,
        }
}

/// Read both files. Without the second one, everything known is in the first.
pub(super) fn load(root: &Path) -> (OwnerView, Known) {
    let path = root.join(FILE_NAME);
    let view = OwnerView::read(&path);
    let stored = read(&root.join(KNOWN_FILE_NAME));
    let known = match (&view, stored) {
        (OwnerView::Live(Some(list)), Known::List(known)) if known.generation > list.generation => {
            Known::List(known)
        }
        (OwnerView::Live(Some(list)), _) => Known::List(Arc::clone(list)),
        // A file that is damaged, or in a format this build doesn't know.
        (_, Known::Never) if path.symlink_metadata().is_ok() && !says_none_was_read(&path) => {
            Known::Lost
        }
        (_, stored) => stored,
    };
    (view, known)
}

/// Whether the file is intact and says that no list was read yet.
fn says_none_was_read(path: &Path) -> bool {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<FileRecord>(&bytes).ok())
        .is_some_and(|record| {
            record.format_version == FORMAT_VERSION
                && record.generation.is_none()
                && record.repositories.is_none()
        })
}

fn read(path: &Path) -> Known {
    match OwnerView::read(path) {
        OwnerView::Live(Some(list)) => Known::List(list),
        // A damaged file, one in a newer format, or the record of a loss.
        _ if path.symlink_metadata().is_ok() => Known::Lost,
        _ => Known::Never,
    }
}

/// The content of the second file, or `None` while it isn't needed.
pub(super) fn encode(view: &OwnerView, known: &Known) -> Option<Vec<u8>> {
    match known {
        Known::Never => None,
        Known::Lost => OwnerView::Live(None).encode(),
        Known::List(list) if matches!(view, OwnerView::Live(Some(current)) if current == list) => {
            None
        }
        Known::List(list) => OwnerView::Live(Some(Arc::clone(list))).encode(),
    }
}

impl State {
    /// Take over a list that Service Connections just answered with.
    pub(super) fn learn(&mut self, list: &Arc<OwnerList>, now: Instant) {
        if let Known::List(last) = &self.known {
            let since = *self.older_since.get_or_insert(now);
            if list.generation < last.generation
                && now.saturating_duration_since(since) < OLDER_LIST_HOLDS_AFTER
            {
                let mut owners = last.owners.clone();
                owners.extend(list.owners.clone());
                self.known = Known::List(Arc::new(OwnerList {
                    generation: last.generation,
                    owners,
                }));
                return;
            }
        }
        self.older_since = None;
        self.known = Known::List(Arc::clone(list));
    }

    /// Whether an older list has waited long enough to be confirmed.
    pub(super) fn older_list_due(&self, now: Instant) -> bool {
        self.older_since
            .is_some_and(|since| now.saturating_duration_since(since) >= OLDER_LIST_HOLDS_AFTER)
    }
}
