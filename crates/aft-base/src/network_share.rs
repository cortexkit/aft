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
use std::sync::{Arc, RwLock};

mod links;
pub mod look;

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

    /// Stands for a path whose server can't be told, because Windows doesn't
    /// shorten the `..` in it. Nobody can allow it.
    fn unclear() -> Self {
        Self {
            server: ".".into(),
            share: "..".into(),
        }
    }

    pub fn is_unclear(&self) -> bool {
        *self == Self::unclear()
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
    /// Another device of this computer, in lower case, such as `pipe` in
    /// `\\.\pipe\name`.
    Device(String),
    Share(NetworkShare),
}

/// The one rule for what a network path is, on every system. It knows
/// `\\server\share` with either slash. Behind `\\?\`, `\\.\` or `\??\` only a
/// few names are known to stay on this computer; every other one counts as a
/// network path, because Windows has many names for its network folder there.
/// The names under which Windows serves the files of its own Linux systems are
/// local.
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
        // Windows takes the text behind these two exactly as it is, and
        // shortens any other spelling first.
        let exact = text.starts_with(r"\\?\") || text.starts_with(r"\??\");
        return place_behind_device(names.collect(), exact);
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
/// after `\\?\` or `\\.\` are `names`. With `exact`, Windows doesn't shorten
/// `..` in them.
fn place_behind_device(names: Vec<&str>, exact: bool) -> Place {
    let is = |name: &str, other: &str| name.eq_ignore_ascii_case(other);
    let is_drive =
        |name: &str| matches!(name.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    if exact && names.contains(&"..") {
        // Only a drive has no other server to climb to.
        return match names.first() {
            Some(name) if is_drive(name) => Place::Local,
            _ => Place::Share(NetworkShare::unclear()),
        };
    }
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
    let starts = |name: &str, start: &str| {
        name.get(..start.len())
            .is_some_and(|found| is(found, start))
    };
    match path[..] {
        [] => return Place::Local,
        [drive, ..] if is_drive(drive) => return Place::Local,
        [volume, ..] if starts(volume, "volume{") && volume.ends_with('}') => {
            return Place::Device(volume.to_lowercase());
        }
        [pipe, ..] if is(pipe, "pipe") => return Place::Device("pipe".into()),
        [root, device, volume, ..]
            if is(root, "globalroot")
                && is(device, "device")
                && starts(volume, "harddiskvolume") =>
        {
            return Place::Device(volume.to_lowercase());
        }
        _ => {}
    }
    // The usual names of the network folder tell the server and the share.
    let folders = [
        "global",
        "globalroot",
        "global??",
        "??",
        "dosdevices",
        "device",
    ];
    let network = ["unc", "mup", "lanmanredirector", "webdavredirector"];
    let mut names = path
        .iter()
        .skip_while(|name| folders.iter().any(|folder| is(name, folder)));
    if names
        .next()
        .is_some_and(|name| network.iter().any(|folder| is(name, folder)))
    {
        // A redirector's path may name the connected drive first: `;Z:0000`.
        let mut names = names.filter(|name| !name.starts_with(';'));
        let server = names.next().copied().unwrap_or_default();
        return place_on_server(server, names.next().copied().unwrap_or_default());
    }
    Place::Share(NetworkShare {
        server: ".".into(),
        share: path.join("\\").to_lowercase(),
    })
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
        self.0.everywhere || self.holds_folder_on(share)
    }

    fn holds_folder_on(&self, share: &NetworkShare) -> bool {
        self.0
            .folders
            .iter()
            .any(|folder| share_of_folder(folder).is_some_and(|allowed| share.is_part_of(&allowed)))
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

/// The shares on which AFT itself works: those of the open projects and of its
/// own folders. They hold for threads that work for no call.
static OWN_SHARES: RwLock<Vec<NetworkShare>> = RwLock::new(Vec::new());

/// Let the threads that work for no call use the shares on which `folders`
/// lie. A tool call still gets only the shares of its own project.
pub fn use_own_folders<'a>(folders: impl IntoIterator<Item = &'a Path>) {
    if !cfg!(any(windows, test, feature = "test-support")) {
        return;
    }
    for share in folders.into_iter().filter_map(share_of_folder) {
        let known = |shares: &[NetworkShare]| shares.contains(&share);
        if !known(&OWN_SHARES.read().unwrap_or_else(|e| e.into_inner())) {
            let mut shares = OWN_SHARES.write().unwrap_or_else(|e| e.into_inner());
            if !known(&shares) {
                shares.push(share);
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
static RULE_ON_EVERY_SYSTEM: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Applies the Windows rule in this whole process from now on, also on threads
/// without an allowance, as on Windows itself.
#[cfg(any(test, feature = "test-support"))]
pub fn apply_rule_on_every_system() {
    RULE_ON_EVERY_SYSTEM.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a path can name a network share here: on Windows, or where a test
/// applies its rule.
pub fn rule_applies() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if RULE_ON_EVERY_SYSTEM.load(std::sync::atomic::Ordering::SeqCst)
        || current().is_some_and(|allowance| allowance.0.test.is_some())
    {
        return true;
    }
    cfg!(windows)
}

/// Whether the text of `path` names a share that may not be touched here.
/// Without an allowance on this thread, only AFT's own shares may be.
fn names_other_share(path: &Path) -> bool {
    let Some(share) = network_share_of(path) else {
        return false;
    };
    share.is_unclear()
        || match current() {
            Some(allowance) => !allowance.holds(&share),
            None => !is_own(&share),
        }
}

fn is_own(share: &NetworkShare) -> bool {
    let home = crate::read_deny::home_folder();
    share_of_folder(&home).is_some_and(|own| share.is_part_of(&own))
        || OWN_SHARES
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|own| share.is_part_of(own))
}

/// Whether a look at `path` would reach a share that the current call, or
/// AFT's own work on a thread without a call, may not touch.
pub fn outside_allowance(path: &Path) -> bool {
    outside_share(path).is_some()
}

/// The path on a share outside the allowance that a look at `path` would
/// reach: `path` itself, or the place to which a link on its way leads. The
/// links are read one by one, so nothing follows them to that share.
pub fn outside_share(path: &Path) -> Option<PathBuf> {
    if !rule_applies() {
        return None;
    }
    if names_other_share(path) {
        return Some(path.to_path_buf());
    }
    links::leads_outside(path, names_other_share)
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

/// Whether the text of `path` names a share that a project file must not lead
/// to: the person never chose it, neither for AFT nor for this call. The
/// setting that lets the agent use every folder doesn't choose one, because
/// anybody can write a file in a repository.
fn names_unchosen_share(path: &Path) -> bool {
    let Some(share) = network_share_of(path) else {
        return false;
    };
    share.is_unclear()
        || !(is_own(&share) || current().is_some_and(|allowance| allowance.holds_folder_on(&share)))
}

/// Whether `path`, which AFT got from a project and not from a person, may be
/// looked at: neither it nor a link on its way leads to a share that nobody
/// chose.
pub fn project_may_name(path: &Path) -> bool {
    !rule_applies()
        || !names_unchosen_share(path) && links::leads_outside(path, names_unchosen_share).is_none()
}

/// `written`, a path from the content of a project file, joined to `folder`.
/// `None` when that leads to a share that nobody chose: whoever wrote the file
/// must not pick a server.
pub fn join_from_file(folder: &Path, written: impl AsRef<Path>) -> Option<PathBuf> {
    let written = written.as_ref();
    let joined = folder.join(written);
    (!names_unchosen_share(written) && project_may_name(&joined)).then_some(joined)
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
    fn the_samples_shared_with_the_plugins_are_told_apart() {
        let samples = include_str!("../../../test-vectors/network-share/samples.json");
        let samples: serde_json::Value = serde_json::from_str(samples).unwrap();
        for (kind, network) in [("network", true), ("local", false)] {
            for text in samples[kind].as_array().unwrap() {
                let text = text.as_str().unwrap();
                assert_eq!(share_in_text(text).is_some(), network, "{text}");
            }
        }
    }

    /// Windows keeps the `..` behind these prefixes, so the first server is
    /// the one it would sign in at, whatever the text seems to lead to.
    #[test]
    fn nobody_can_allow_a_path_that_climbs_behind_an_exact_prefix() {
        let home = Allowance::for_test([PathBuf::from("//corp/home")]);
        set_current(Some(home.clone()));
        let everywhere = Allowance::with_current([]).everywhere(true);
        for allowance in [home, everywhere] {
            set_current(Some(allowance));
            for path in [
                r"\\?\UNC\server\x\..\..\corp\home\f",
                r"\??\UNC\server\x\..\..\corp\home\f",
                r"\\?\UNC\server\..\corp\home\f",
            ] {
                assert!(outside_allowance(Path::new(path)), "{path}");
            }
            // Windows shortens these itself, so they stay on the allowed share.
            for path in ["//?/UNC/server/x/../../corp/home/f", r"\\corp\home\a\..\f"] {
                assert!(!outside_allowance(Path::new(path)), "{path}");
            }
        }
        set_current(None);
    }

    /// A thread that works for no call uses only AFT's own folders.
    #[test]
    fn without_an_allowance_a_share_is_refused() {
        std::thread::spawn(|| {
            apply_rule_on_every_system();
            assert!(outside_allowance(Path::new("//unknown/share/a")));
            use_own_folders([Path::new("//own/share/project")]);
            assert!(!outside_allowance(Path::new("//own/share/cache")));
            assert!(outside_allowance(Path::new("//own/other")));
            // A call gets only what it was given.
            set_current(Some(Allowance::with_current([])));
            assert!(outside_allowance(Path::new("//own/share/cache")));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn a_path_from_a_file_stays_off_other_shares() {
        set_current(Some(Allowance::for_test([PathBuf::from("//own/share")])));
        let project = Path::new("//own/share/project");
        for written in ["a", "../b", "//own/share/c", "/usr/lib/x"] {
            assert_eq!(
                join_from_file(project, written),
                Some(project.join(written))
            );
        }
        for written in ["//server/share/a", r"\\server\share\a", "//own/other/a"] {
            assert_eq!(join_from_file(project, written), None, "{written}");
        }
        // Full access lets the agent name any folder, but not a file's author.
        set_current(Some(Allowance::with_current([]).everywhere(true)));
        assert!(!outside_allowance(Path::new("//server/share/a")));
        assert_eq!(join_from_file(project, "//server/share/a"), None);
        set_current(None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_share_is_told_by_its_text() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        symlink("//server/share/docs", root.join("docs")).unwrap();
        symlink("../docs", root.join("src/again")).unwrap();
        symlink("src", root.join("inside")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        // Windows follows up to 63 links.
        symlink("//server/share/docs", root.join("chain0")).unwrap();
        for link in 1..63 {
            let next = format!("chain{}", link - 1);
            symlink(next, root.join(format!("chain{link}"))).unwrap();
        }
        set_current(Some(Allowance::for_test([])));
        for (path, reached) in [
            ("docs", Some("//server/share/docs")),
            ("docs/a.md", Some("//server/share/docs/a.md")),
            ("src/again/b/c", Some("//server/share/docs/b/c")),
            ("inside/again/d", Some("//server/share/docs/d")),
            ("docs/../src", Some("//server/share/docs/../src")),
            ("src/../docs/x", Some("//server/share/docs/x")),
            ("inside/a.rs", None),
            ("missing/docs", None),
            ("loop/a", None),
            ("chain62/a", Some("//server/share/docs/a")),
        ] {
            let found = outside_share(&root.join(path));
            assert_eq!(found, reached.map(PathBuf::from), "{path}");
        }
        set_current(Some(Allowance::with_current([PathBuf::from(
            "//server/share",
        )])));
        assert_eq!(outside_share(&root.join("docs/a.md")), None);
        set_current(None);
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
    }
}
