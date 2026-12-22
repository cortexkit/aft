//! The files that the system's ssh configuration includes.
//!
//! ssh stops if an included file belongs to neither root nor its own user. In a
//! bubblewrap sandbox only the user's own id exists, so root's files seem to belong
//! to nobody and ssh fails on every system that includes one. The sandbox therefore
//! shows these files as the user's own, with their text unchanged.

use std::collections::BTreeSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// ssh reads its own file here without a check and resolves relative includes here.
const FOLDER: &str = "/etc/ssh";
/// ssh doesn't follow nested includes any deeper.
const MAX_DEPTH: usize = 16;
/// A system has a handful of these files. More than this isn't followed, and ssh
/// then behaves as it would without this list.
const MAX_FILES: usize = 64;
const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_FOLDER_ENTRIES: usize = 1024;

/// The included files that root owns and nobody else can write, at their real paths.
pub(super) fn included_files() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(folder) = tests::FOLDER.with(|folder| folder.borrow().clone()) {
        return Includes::find(&folder, unsafe { libc::geteuid() }).files;
    }
    // Every sandboxed command asks for this list, and it hardly ever changes.
    static KNOWN: Mutex<Option<Includes>> = Mutex::new(None);
    let mut known = KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if !known.as_ref().is_some_and(Includes::is_current) {
        *known = Some(Includes::find(Path::new(FOLDER), 0));
    }
    known
        .as_ref()
        .map(|includes| includes.files.clone())
        .unwrap_or_default()
}

struct Includes {
    folder: PathBuf,
    owner: u32,
    files: Vec<PathBuf>,
    read: BTreeSet<PathBuf>,
    /// Every path that the result depends on, missing ones too.
    seen: Vec<(PathBuf, Option<Stamp>)>,
}

/// Changes with the text, the owner, the permissions and the entries of a folder.
#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

impl Includes {
    fn find(folder: &Path, owner: u32) -> Self {
        let mut includes = Self {
            folder: folder.to_owned(),
            owner,
            files: Vec::new(),
            read: BTreeSet::new(),
            seen: Vec::new(),
        };
        let main = folder.join("ssh_config");
        includes.note(&main);
        if let Some(text) = read_regular(&main, |_| true) {
            includes.follow(&text, 1);
        }
        includes
    }

    fn is_current(&self) -> bool {
        self.seen
            .iter()
            .all(|(path, stamp)| Stamp::of(path) == *stamp)
    }

    /// Call this before reading `path`, so that a change in between is noticed.
    fn note(&mut self, path: &Path) {
        self.seen.push((path.to_owned(), Stamp::of(path)));
    }

    /// Includes count in every `Host` and `Match` block: ssh reads and checks the
    /// files of a block that doesn't apply, too.
    fn follow(&mut self, text: &[u8], depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for argument in text
            .split(|byte| *byte == b'\n')
            .flat_map(included_patterns)
        {
            // ssh refuses a home folder in the system configuration.
            if argument.starts_with(b"~") {
                continue;
            }
            let pattern = self.folder.join(OsString::from_vec(argument));
            for path in self.expand(&pattern) {
                self.include(&path, depth);
            }
        }
    }

    fn include(&mut self, path: &Path, depth: usize) {
        self.note(path);
        let Ok(file) = path.canonicalize() else {
            return;
        };
        if self.files.len() >= MAX_FILES || !self.read.insert(file.clone()) {
            return;
        }
        let owner = self.owner;
        let text = read_regular(&file, |metadata| {
            metadata.uid() == owner && metadata.mode() & 0o022 == 0
        });
        if let Some(text) = text {
            self.files.push(file);
            self.follow(&text, depth + 1);
        }
    }

    /// The paths that glob(3) finds for an absolute pattern, in its order.
    fn expand(&mut self, pattern: &Path) -> Vec<PathBuf> {
        let mut paths = vec![PathBuf::from("/")];
        for component in pattern.components() {
            let name = match component {
                Component::Normal(name) => name,
                Component::ParentDir => OsStr::new(".."),
                _ => continue,
            };
            if !name.as_bytes().iter().any(|byte| b"*?[\\".contains(byte)) {
                for path in &mut paths {
                    path.push(name);
                }
                continue;
            }
            let Ok(pattern) = CString::new(name.as_bytes()) else {
                return Vec::new();
            };
            let mut matches = Vec::new();
            for folder in paths {
                self.note(&folder);
                for entry in folder.read_dir().into_iter().flatten().flatten() {
                    if matches_name(&pattern, &entry.file_name()) {
                        matches.push(entry.path());
                    }
                    if matches.len() > MAX_FOLDER_ENTRIES {
                        return Vec::new();
                    }
                }
            }
            matches.sort_unstable();
            paths = matches;
        }
        paths
    }
}

fn matches_name(pattern: &CString, name: &OsStr) -> bool {
    // A name from a folder has no NUL byte.
    CString::new(name.as_bytes()).is_ok_and(|name| {
        // SAFETY: both are C strings that live until the call returns.
        unsafe { libc::fnmatch(pattern.as_ptr(), name.as_ptr(), libc::FNM_PERIOD) == 0 }
    })
}

fn read_regular(path: &Path, accept: impl FnOnce(&Metadata) -> bool) -> Option<Vec<u8>> {
    let mut file = std::fs::File::options()
        .read(true)
        // A FIFO must not block the command's launch.
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES || !accept(&metadata) {
        return None;
    }
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    Some(text)
}

/// The arguments of an `Include` line, split the way ssh splits them.
fn included_patterns(line: &[u8]) -> Vec<Vec<u8>> {
    let line = line.trim_ascii();
    let end = line
        .iter()
        .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'=' | b'"'))
        .unwrap_or(line.len());
    let (keyword, rest) = line.split_at(end);
    if !keyword.eq_ignore_ascii_case(b"include") {
        return Vec::new();
    }
    let rest = rest.trim_ascii_start();
    let rest = rest.strip_prefix(b"=").unwrap_or(rest);
    let mut arguments = Vec::new();
    let mut bytes = rest.iter().copied().peekable();
    loop {
        while bytes.next_if(|byte| matches!(byte, b' ' | b'\t')).is_some() {}
        // Between two arguments, `#` starts a comment.
        if matches!(bytes.peek(), None | Some(b'#')) {
            return arguments;
        }
        let mut argument = Vec::new();
        let mut quote = None;
        while let Some(byte) = bytes.next() {
            match byte {
                b'\\' => {
                    let escaped = bytes.next_if(|next| {
                        matches!(next, b'\'' | b'"' | b'\\') || quote.is_none() && *next == b' '
                    });
                    argument.push(escaped.unwrap_or(byte));
                }
                b' ' | b'\t' if quote.is_none() => break,
                b'"' | b'\'' if quote.is_none() => quote = Some(byte),
                _ if quote == Some(byte) => quote = None,
                _ => argument.push(byte),
            }
        }
        if quote.is_some() {
            // ssh refuses the whole line.
            return Vec::new();
        }
        arguments.push(argument);
    }
}

#[cfg(test)]
pub(in crate::sandbox_spawn) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::{symlink, PermissionsExt};

    thread_local! {
        /// Stands in for /etc/ssh. Its files belong to the test's user, not to root.
        pub(in crate::sandbox_spawn) static FOLDER: RefCell<Option<PathBuf>> =
            const { RefCell::new(None) };
    }

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().canonicalize().unwrap().join("ssh");
        for (name, text) in files {
            let path = folder.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        (root, folder)
    }

    fn find(folder: &Path) -> Vec<String> {
        Includes::find(folder, unsafe { libc::geteuid() })
            .files
            .iter()
            .map(|file| {
                let root = folder.parent().unwrap();
                file.strip_prefix(root).unwrap().display().to_string()
            })
            .collect()
    }

    #[test]
    fn included_files_follow_patterns_blocks_links_and_nesting() {
        let (root, folder) = tree(&[
            (
                "ssh_config",
                "Include ssh_config.d/*.conf\n\
                 # Include comment.conf\n\
                 Host never.test\n\
                 \tinclude = \"two words.conf\" plain.conf # comment.conf\n\
                 Include missing.conf ~/home.conf 'unclosed.conf\n\
                 IncludeOther other.conf\n",
            ),
            (
                "ssh_config.d/20-a.conf",
                "Include /not/there ../nested.conf\n",
            ),
            ("ssh_config.d/10-b.conf", "Include ssh_config.d/*.conf\n"),
            ("ssh_config.d/.hidden.conf", ""),
            ("ssh_config.d/readme", ""),
            ("two words.conf", ""),
            ("plain.conf", ""),
            ("nested.conf", ""),
            ("comment.conf", ""),
            ("other.conf", ""),
            ("unclosed.conf", ""),
        ]);
        // Ubuntu and Red Hat link to files outside the folder.
        std::fs::write(root.path().join("elsewhere"), "").unwrap();
        symlink("../../elsewhere", folder.join("ssh_config.d/30-link.conf")).unwrap();
        std::fs::create_dir(folder.join("ssh_config.d/folder.conf")).unwrap();
        // `../nested.conf` starts at the ssh folder, so it names a file beside it.
        std::fs::write(root.path().join("nested.conf"), "").unwrap();
        assert_eq!(
            find(&folder),
            [
                "ssh/ssh_config.d/10-b.conf",
                "ssh/ssh_config.d/20-a.conf",
                "nested.conf",
                "elsewhere",
                "ssh/two words.conf",
                "ssh/plain.conf",
            ]
        );
    }

    #[test]
    fn a_file_that_another_user_controls_is_not_listed_or_followed() {
        let (_root, folder) = tree(&[
            ("ssh_config", "Include shared.conf large.conf fine.conf\n"),
            ("shared.conf", "Include nested.conf\n"),
            ("large.conf", &"#".repeat(MAX_FILE_BYTES as usize + 1)),
            ("nested.conf", ""),
            ("fine.conf", ""),
        ]);
        std::fs::set_permissions(
            folder.join("shared.conf"),
            std::fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        assert_eq!(find(&folder), ["ssh/fine.conf"]);
        let other = unsafe { libc::geteuid() } + 1;
        assert!(Includes::find(&folder, other).files.is_empty());
    }

    #[test]
    fn includes_end_at_the_depth_where_ssh_stops() {
        let chain = (0..20)
            .map(|index| {
                (
                    format!("{index}.conf"),
                    format!("Include {}.conf", index + 1),
                )
            })
            .collect::<Vec<_>>();
        let mut files = vec![("ssh_config", "Include 0.conf")];
        files.extend(chain.iter().map(|(name, text)| (&**name, &**text)));
        let (_root, folder) = tree(&files);
        assert_eq!(find(&folder).len(), MAX_DEPTH);
    }

    #[test]
    fn a_known_list_is_current_until_a_file_or_folder_changes() {
        let known = |folder: &Path| Includes::find(folder, unsafe { libc::geteuid() });
        let (_root, folder) = tree(&[
            ("ssh_config", "Include late.conf ssh_config.d/*.conf\n"),
            ("ssh_config.d/a.conf", ""),
        ]);
        let changes: [&dyn Fn(); 4] = [
            &|| std::fs::write(folder.join("late.conf"), "").unwrap(),
            &|| std::fs::write(folder.join("ssh_config.d/b.conf"), "").unwrap(),
            &|| std::fs::write(folder.join("ssh_config.d/a.conf"), "Include x").unwrap(),
            &|| std::fs::remove_file(folder.join("ssh_config")).unwrap(),
        ];
        for (index, change) in changes.iter().enumerate() {
            let includes = known(&folder);
            assert!(includes.is_current(), "{index}");
            // Coarse file times could hide a change made in the same tick.
            std::thread::sleep(std::time::Duration::from_millis(20));
            change();
            assert!(!includes.is_current(), "{index}");
        }
        assert!(known(&folder).files.is_empty());
        std::fs::remove_dir_all(&folder).unwrap();
        let nothing = known(&folder);
        assert!(nothing.files.is_empty() && nothing.is_current());
    }
}
