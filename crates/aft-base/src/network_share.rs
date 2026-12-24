//! Network folders, told apart by the text of a path alone.
//!
//! Windows signs in to a server as the person as soon as a program opens or
//! only resolves a path such as `\\server\share\file`. So whether such a path
//! may be looked at has to be decided from its text, before anything touches
//! it. An [`Allowance`] holds the shares that the current call may touch. The
//! read fence of `aft-db` installs it on the call's thread and carries it to
//! the threads that work for the call.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The server and the share a path starts with, in lower case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkShare {
    server: String,
    /// Empty for a path that names only the server.
    share: String,
}

impl NetworkShare {
    /// Whether the path names a server without one of its shares.
    pub fn is_whole_server(&self) -> bool {
        self.share.is_empty()
    }

    /// Whether the text holds the names themselves, not a shell expansion or
    /// a pattern in their place.
    pub fn is_readable(&self) -> bool {
        let plain = |name: &str| {
            name.chars()
                .all(|c| c.is_alphanumeric() || !c.is_ascii() || "._-@[]:%".contains(c))
        };
        plain(&self.server)
            && self.share.strip_suffix('$').map_or_else(
                || !self.share.contains(['$', '`']),
                |name| !name.contains(['$', '`']),
            )
    }

    fn is_part_of(&self, allowed: &NetworkShare) -> bool {
        self.server == allowed.server && (allowed.is_whole_server() || self.share == allowed.share)
    }
}

/// The share `path` is on, or `None` for a local or relative path. Always
/// `None` outside Windows, where two leading slashes name nothing special.
pub fn network_share_of(path: &Path) -> Option<NetworkShare> {
    if !rule_applies() {
        return None;
    }
    share_in_text(&path.to_string_lossy())
}

/// [`network_share_of`] for a text, on every system.
pub fn share_in_text(text: &str) -> Option<NetworkShare> {
    match place_in_text(text) {
        Place::Share(share) => Some(share),
        Place::Local | Place::Device(_) => None,
    }
}

/// What kind of place a path names, as far as its text tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// A local drive, or a path that is relative to one.
    Local,
    Share(NetworkShare),
    /// Another Windows device, in lower case, such as `pipe` in
    /// `\\.\pipe\name`. AFT doesn't know whether it leads to a server.
    Device(String),
}

/// The one rule for what a network path is, on every system. It knows
/// `\\server\share`, the verbatim and device spellings (`\\?\UNC\...`,
/// `\\.\UNC\...`, `\??\UNC\...`) and either slash. The names under which
/// Windows serves the files of its own Linux systems are local.
pub fn place_in_text(text: &str) -> Place {
    let is_separator = |c: char| matches!(c, '/' | '\\');
    let Some(rest) = text.strip_prefix(is_separator) else {
        return Place::Local;
    };
    let (rest, device) = match rest.strip_prefix(is_separator) {
        Some(rest) => (rest, false),
        // `\??\` is the spelling the Windows kernel uses for `\\?\`.
        None => match rest.strip_prefix("??") {
            Some(rest) if rest.starts_with(is_separator) => (rest, true),
            _ => return Place::Local,
        },
    };
    let mut names = rest
        .split(is_separator)
        .filter(|name| !name.is_empty())
        .peekable();
    if device || names.next_if(|name| matches!(*name, "?" | ".")).is_some() {
        return place_behind_device(names);
    }
    let Some(server) = names.next() else {
        return Place::Local;
    };
    place_on_server(server, names.next().unwrap_or_default())
}

fn place_on_server(server: &str, share: &str) -> Place {
    let linux_system = ["wsl$", "wsl.localhost"]
        .iter()
        .any(|name| server.eq_ignore_ascii_case(name));
    // A dot name in the place of the share could lead to another server.
    if linux_system && !matches!(share, "." | "..") {
        return Place::Local;
    }
    Place::Share(NetworkShare {
        server: server.to_lowercase(),
        share: share.to_lowercase(),
    })
}

/// The place named by a path into the system's device folder, whose names
/// after `\\?\` or `\\.\` are `names`.
fn place_behind_device<'a>(names: impl Iterator<Item = &'a str>) -> Place {
    let mut path = Vec::new();
    for name in names {
        match name {
            "." => {}
            ".." => {
                path.pop();
            }
            name => path.push(name),
        }
    }
    let mut names = path.into_iter().skip_while(|name| {
        // Other names of the device folder itself, or of a folder in it.
        [
            "global",
            "globalroot",
            "global??",
            "??",
            "dosdevices",
            "device",
        ]
        .iter()
        .any(|folder| name.eq_ignore_ascii_case(folder))
    });
    let device = names.next().unwrap_or_default();
    if matches!(device.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return Place::Local;
    }
    if !["unc", "mup", "lanmanredirector", "webdavredirector"]
        .iter()
        .any(|network| device.eq_ignore_ascii_case(network))
    {
        return Place::Device(device.to_lowercase());
    }
    // A redirector's path may name the connected drive first: `;Z:0000`.
    let mut names = names.filter(|name| !name.starts_with(';'));
    let server = names.next().unwrap_or_default();
    place_on_server(server, names.next().unwrap_or_default())
}

/// `path`, as somebody wrote it, in the spelling that permission questions
/// use, without looking at the disk. A path on a share stays on that share.
pub fn as_written(path: &Path) -> PathBuf {
    let normalized = crate::path_identity::normalize_path(path);
    let Some(share) = network_share_of(path) else {
        return normalized;
    };
    let keeps_share = |path: &Path| network_share_of(path).as_ref() == Some(&share);
    if keeps_share(&normalized) {
        return normalized;
    }
    // Normalizing drops the second leading slash of a path that names only a
    // server. Outside Windows it does so for every path, and tests there treat
    // paths with two leading slashes as network folders too.
    let slash = std::path::MAIN_SEPARATOR;
    let restored = PathBuf::from(format!("{slash}{}", normalized.display()));
    if keeps_share(&restored) {
        return restored;
    }
    path.to_path_buf()
}

/// Whether an argument of a call may name a share: some text in `value` holds
/// two separators in a row.
pub fn may_name_share(value: &serde_json::Value) -> bool {
    let names = |text: &str| {
        text.as_bytes()
            .windows(2)
            .any(|pair| pair.iter().all(|c| matches!(c, b'/' | b'\\')))
            || text.contains(r"\??\")
    };
    match value {
        serde_json::Value::String(text) => names(text),
        serde_json::Value::Array(items) => items.iter().any(may_name_share),
        serde_json::Value::Object(items) => items.values().any(may_name_share),
        _ => false,
    }
}

/// The shares one call may touch.
#[derive(Clone, Debug)]
pub struct Allowance(Arc<Shares>);

#[derive(Clone, Debug, Default)]
struct Shares {
    folders: Vec<PathBuf>,
    everywhere: bool,
    #[cfg(any(test, feature = "test-support"))]
    test: Option<TestRule>,
}

/// Applies the Windows rule on every system, and keeps the paths that were
/// about to be touched although nobody allowed it.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug, Default)]
struct TestRule(Arc<std::sync::Mutex<Vec<PathBuf>>>);

impl PartialEq for Allowance {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Allowance {
    /// The current call's allowance, if it has one, and the shares on which
    /// `folders` lie.
    pub fn with_current(folders: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut shares = current().map_or_else(Shares::default, |allowance| (*allowance.0).clone());
        shares.folders.extend(folders);
        Self(Arc::new(shares))
    }

    /// The same allowance, for every share or only for those of its folders.
    #[must_use]
    pub fn everywhere(self, everywhere: bool) -> Self {
        let mut shares = (*self.0).clone();
        shares.everywhere = everywhere;
        Self(Arc::new(shares))
    }

    /// An allowance under which the Windows rule applies on every system.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(folders: impl IntoIterator<Item = PathBuf>) -> Self {
        Self(Arc::new(Shares {
            folders: folders.into_iter().collect(),
            everywhere: false,
            test: Some(TestRule::default()),
        }))
    }

    /// The paths outside this allowance that were about to be touched, by
    /// this call or by one whose allowance was made from this one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_touched(&self) -> Vec<PathBuf> {
        self.0.test.as_ref().map_or_else(Vec::new, |test| {
            std::mem::take(&mut test.0.lock().unwrap_or_else(|e| e.into_inner()))
        })
    }

    fn holds(&self, share: &NetworkShare) -> bool {
        self.0.everywhere
            || self.0.folders.iter().any(|folder| {
                share_of_folder(folder).is_some_and(|allowed| share.is_part_of(&allowed))
            })
    }
}

/// The share of a folder that is allowed.
fn share_of_folder(folder: &Path) -> Option<NetworkShare> {
    let text = folder.to_string_lossy();
    // A resolved path has a single leading slash where a test applies the
    // Windows rule on another system.
    if !cfg!(windows) && !text.starts_with("//") {
        return share_in_text(&format!("/{text}"));
    }
    share_in_text(&text)
}

thread_local! {
    static CURRENT: RefCell<Option<Allowance>> = const { RefCell::new(None) };
}

/// Set by the read fence; `None` when no call on this thread has one.
#[doc(hidden)]
pub fn set_current(allowance: Option<Allowance>) {
    CURRENT.with(|slot| *slot.borrow_mut() = allowance);
}

#[doc(hidden)]
pub fn current() -> Option<Allowance> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Whether a path can name a network share here: on Windows, or where a test
/// applies its rule.
pub fn rule_applies() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if current().is_some_and(|allowance| allowance.0.test.is_some()) {
        return true;
    }
    cfg!(windows)
}

/// Whether `path` is on a share that nobody is known to have allowed. Without
/// an allowance on this thread that is every share.
pub fn not_known_allowed(path: &Path) -> bool {
    network_share_of(path)
        .is_some_and(|share| !current().is_some_and(|allowance| allowance.holds(&share)))
}

/// Whether `path` is on a share that the current call may not touch. Always
/// false for a thread without an allowance: it works for no call that names a
/// share, only for the project and for AFT itself.
pub fn outside_allowance(path: &Path) -> bool {
    current().is_some() && not_known_allowed(path)
}

/// [`outside_allowance`] for code that is about to look at `path` on disk.
/// When it holds, that code must leave the path alone. The check belongs in
/// front of every general lookup; a test records what it holds back.
pub fn withheld(path: &Path) -> bool {
    if !outside_allowance(path) {
        return false;
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(test) = current().and_then(|allowance| allowance.0.test.clone()) {
        test.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(path.to_path_buf());
    }
    true
}

/// The error in place of a look at a [`withheld`] path.
pub fn withheld_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "network folder without permission",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(server: &str, share: &str) -> Option<NetworkShare> {
        Some(NetworkShare {
            server: server.into(),
            share: share.into(),
        })
    }

    #[test]
    fn a_share_is_known_by_its_text_in_every_spelling() {
        for text in [
            r"\\Server\Share",
            r"\\server\share\folder\a.txt",
            "//server/share/a.txt",
            r"\/server\share/a.txt",
            r"/\server/share",
            r"\\\server\share",
            r"\\?\UNC\server\share\a.txt",
            "//?/unc/SERVER/share",
            r"\\.\UNC\server\share\a.txt",
            r"\??\UNC\server\share",
            r"\\.\C:\..\UNC\server\share",
            r"\\.\UNC\other\..\server\share\a.txt",
            r"\\?\Global\UNC\server\share",
            r"\\?\GLOBALROOT\Device\Mup\server\share",
            r"\\?\GLOBALROOT\??\UNC\server\share",
            r"\\?\GLOBALROOT\Device\LanmanRedirector\;Z:0000\server\share",
            r"\\server\share\..\..\elsewhere",
        ] {
            assert_eq!(share_in_text(text), share("server", "share"), "{text}");
        }
        assert_eq!(share_in_text(r"\\server"), share("server", ""));
        assert_eq!(
            share_in_text(r"\\server@SSL\DavWWWRoot\a"),
            share("server@ssl", "davwwwroot")
        );
        assert_eq!(share_in_text(r"\\wsl$\..\x"), share("wsl$", ".."));
    }

    #[test]
    fn local_paths_and_linux_systems_of_windows_name_no_share() {
        for text in [
            "",
            "a.txt",
            r"folder\\server\share",
            r"C:\folder\a.txt",
            r"\folder\a.txt",
            "/home/zoe/a.txt",
            r"\\",
            r"\\?\C:\folder\a.txt",
            r"\\.\C:\a.txt",
            r"\??\C:\a.txt",
            r"\\.\pipe\name",
            r"\\?\Volume{1234}\a.txt",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\a.txt",
            r"\\wsl$\Ubuntu\home\zoe",
            r"\\WSL.localhost\Ubuntu\home\zoe",
            r"\\?\UNC\wsl.localhost\Ubuntu\home",
        ] {
            assert_eq!(share_in_text(text), None, "{text}");
        }
    }

    #[test]
    fn the_spelling_for_a_question_stays_on_the_same_share() {
        set_current(Some(Allowance::for_test([])));
        for text in [
            r"\\server",
            "//server",
            "//server/",
            "//server/share",
            r"\\server\share\a.txt",
            "//server/share/folder/../a.txt",
            "//server/share/../../a.txt",
            r"/\server\share\a.txt",
            r"\\?\UNC\server\share\a.txt",
            r"\\.\UNC\server\share\a.txt",
            r"\??\UNC\server\share\a.txt",
            r"\\?\GLOBALROOT\Device\Mup\server\share",
        ] {
            let written = as_written(Path::new(text));
            let name = if text.contains("share") { "share" } else { "" };
            assert_eq!(
                network_share_of(&written),
                share("server", name),
                "{text}: {written:?}"
            );
        }
        set_current(None);
    }

    #[test]
    fn an_allowance_covers_whole_shares_and_nothing_beside_them() {
        let allowance = Allowance::for_test([
            PathBuf::from(r"\\server\share\project"),
            PathBuf::from("//whole"),
        ]);
        set_current(Some(allowance.clone()));
        for path in [r"\\SERVER\share\other\a.txt", "//whole/any/a.txt", "/local"] {
            assert!(!withheld(Path::new(path)), "{path}");
        }
        assert!(allowance.take_touched().is_empty());
        for path in [
            r"\\server\share2\a.txt",
            r"\\server2\share\a.txt",
            "//server",
        ] {
            assert!(withheld(Path::new(path)), "{path}");
            assert_eq!(allowance.take_touched(), [PathBuf::from(path)]);
        }
        let more = Allowance::with_current([PathBuf::from("//server2/share")]);
        set_current(Some(more));
        assert!(!withheld(Path::new(r"\\server2\share\a.txt")));
        assert!(withheld(Path::new("//third/share")));
        assert_eq!(allowance.take_touched(), [PathBuf::from("//third/share")]);
        set_current(None);
        // A thread without a call works for the project or for AFT itself.
        assert!(!withheld(Path::new(r"\\third\share")));
        assert_eq!(
            not_known_allowed(Path::new(r"\\third\share")),
            cfg!(windows)
        );
    }
}
