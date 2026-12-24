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
    /// The list in force says that AFT may not use its bot.
    Unusable,
}

/// What a shell finds on disk.
pub(in crate::gh_shim) struct Bots {
    view: OwnerView,
    known: Known,
}

impl Bots {
    /// AFT gives a shell the mark only while it knows a bot. Without a record
    /// here, the two contradict each other, and any repository may have one.
    pub(in crate::gh_shim) fn read(root: &Path) -> Self {
        let (view, known) = load(root);
        let known = match known {
            Known::Never => Known::Lost,
            known => known,
        };
        Self { view, known }
    }

    pub(in crate::gh_shim) fn has(&self, repository: &str) -> bool {
        self.of(repository) != Bot::None
    }

    /// Whether any repository may have a bot.
    pub(in crate::gh_shim) fn lost(&self) -> bool {
        self.known == Known::Lost
    }

    /// Every repository that is known by its name to have a bot.
    pub(in crate::gh_shim) fn names(&self) -> impl Iterator<Item = &str> {
        let listed = match &self.view {
            OwnerView::Live(Some(list)) => Some(list),
            _ => None,
        };
        let known = match &self.known {
            Known::List(list) => Some(list),
            _ => None,
        };
        let lists = listed.into_iter().chain(known);
        lists.flat_map(|list| list.names())
    }

    /// Why the bot of this repository can't be used, if the list says so.
    pub(in crate::gh_shim) fn unusable(&self, repository: &str) -> Option<&str> {
        match &self.view {
            OwnerView::Live(Some(list)) => list.unusable(repository),
            _ => None,
        }
    }

    /// Only what this list says.
    pub(in crate::gh_shim) fn of_list(list: &Arc<OwnerList>) -> Self {
        Self {
            view: OwnerView::Live(Some(Arc::clone(list))),
            known: Known::Never,
        }
    }

    /// Stands for the names of all repositories with a bot.
    pub(in crate::gh_shim) fn fingerprint(&self) -> String {
        let names: BTreeSet<_> = self.names().collect();
        let names: Vec<_> = names.into_iter().collect();
        format!("{:x}", Sha256::digest(names.join("\n")))
    }

    /// Only the repositories whose bot can't be used.
    pub(in crate::gh_shim) fn of_unusable(list: &OwnerList) -> Self {
        Self {
            view: OwnerView::Live(Some(Arc::new(OwnerList {
                generation: list.generation,
                owners: BTreeMap::new(),
                unusable: list.unusable.clone(),
            }))),
            known: Known::Never,
        }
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
        (OwnerView::Live(Some(list)), _) if list.unusable(repository).is_some() => Bot::Unusable,
        (OwnerView::Live(Some(list)), _) if list.owner(repository).is_some() => Bot::Listed,
        // Service Connections decides, but it never answered with a list.
        (_, Known::Lost) | (OwnerView::Live(None), Known::Never) => Bot::Unread,
        (_, Known::List(list)) if list.has_bot(repository) => Bot::Unread,
        _ => Bot::None,
    }
}

pub(super) fn any(view: &OwnerView, known: &Known) -> bool {
    let listed = |list: &OwnerList| list.names().next().is_some();
    matches!(view, OwnerView::Live(Some(list)) if listed(list))
        || match known {
            Known::Never => matches!(view, OwnerView::Live(None)),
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
        // The second file exists only while it holds more than the first.
        (OwnerView::Live(Some(list)), Known::List(known))
            if known.generation >= list.generation =>
        {
            Known::List(known)
        }
        // It held more than the first file says, and that can't be read.
        (OwnerView::Live(Some(_)), Known::Lost) => Known::Lost,
        (OwnerView::Live(Some(list)), _) => Known::List(Arc::clone(list)),
        // A file that is damaged, or in a format this build doesn't know.
        (_, Known::Never) if !is_absent(&path) && !says_none_was_read(&path) => Known::Lost,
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

/// Only a file that surely isn't there says that nothing was recorded.
fn is_absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

pub(super) fn read(path: &Path) -> Known {
    match OwnerView::read(path) {
        OwnerView::Live(Some(list)) => Known::List(list),
        // A damaged file, one in a newer format, or the record of a loss.
        _ if !is_absent(path) => Known::Lost,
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

/// An older list than the last one, and since when it is the answer.
pub(super) type Older = (Instant, Arc<OwnerList>);

impl State {
    /// Take over a list that Service Connections just answered with.
    pub(super) fn learn(&mut self, list: &Arc<OwnerList>, now: Instant) {
        if let Known::List(last) = &self.known {
            if list.generation < last.generation {
                // Another answer than before has to be confirmed itself.
                let since = match &self.older {
                    Some((since, older)) if older == list => *since,
                    _ => now,
                };
                self.older = Some((since, Arc::clone(list)));
                if now.saturating_duration_since(since) < OLDER_LIST_HOLDS_AFTER {
                    self.known = Known::List(Arc::new(joined(last, list)));
                    return;
                }
            }
        }
        self.older = None;
        self.read_again = false;
        self.known = Known::List(Arc::clone(list));
    }

    /// Take over what another AFT process recorded. Like every newer list than
    /// the one in force, it holds until Service Connections confirms that one.
    pub(super) fn adopt(&mut self, theirs: &Arc<OwnerList>, now: Instant) {
        self.read_again = true;
        match &self.known {
            Known::Lost => return,
            Known::Never => self.known = Known::List(Arc::clone(theirs)),
            Known::List(last) => self.known = Known::List(Arc::new(joined(last, theirs))),
        }
        if let (None, OwnerView::Live(Some(list))) = (&self.older, &self.view) {
            self.older = Some((now, Arc::clone(list)));
        }
    }

    /// Whether an older list has waited long enough to be confirmed.
    pub(super) fn older_list_due(&self, now: Instant) -> bool {
        self.older.as_ref().is_some_and(|(since, _)| {
            now.saturating_duration_since(*since) >= OLDER_LIST_HOLDS_AFTER
        })
    }
}

/// Every bot of both lists, with the higher generation.
fn joined(one: &OwnerList, other: &OwnerList) -> OwnerList {
    let mut owners = one.owners.clone();
    owners.extend(other.owners.clone());
    let mut unusable = one.unusable.clone();
    unusable.extend(other.unusable.clone());
    owners.retain(|repository, _| !unusable.contains_key(repository));
    OwnerList {
        generation: one.generation.max(other.generation),
        owners,
        unusable,
    }
}
