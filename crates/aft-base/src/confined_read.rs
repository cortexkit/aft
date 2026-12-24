//! Path rules of a root-confined call that crates below the read fence need.
//!
//! The fence itself is in `aft_db::read_fence`, which installs its check here
//! for each thread that works for a confined call.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

/// Whether a confined call may read a path.
pub type Admits = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

thread_local! {
    static CURRENT: RefCell<Option<Admits>> = const { RefCell::new(None) };
}

/// Set by the read fence; `None` when no confined call runs on this thread.
#[doc(hidden)]
pub fn set_current(admits: Option<Admits>) {
    CURRENT.with(|slot| *slot.borrow_mut() = admits);
}

/// Whether the confined call on this thread may not read `path`. Always false
/// for any other call.
pub fn refuses(path: &Path) -> bool {
    // Release the slot before the check, which can reach this module again.
    let admits = CURRENT.with(|slot| slot.borrow().clone());
    admits.is_some_and(|admits| !admits(path))
}

/// Whether `input` names a place on another computer, or a Windows device,
/// that the project at `root` is not on itself.
///
/// Windows signs in to a server as the person as soon as a program resolves a
/// path such as `\\server\share\file`, so this decides from the text alone and
/// makes no file system call. Either slash counts, as it does for Windows. A
/// verbatim drive path (`\\?\C:\file`) is local. The rule is the same on every
/// platform; elsewhere a path that starts with two slashes is merely an odd
/// spelling.
pub fn names_other_network_share(input: &str, root: &Path) -> bool {
    network_share(input)
        .is_some_and(|share| network_share(&root.to_string_lossy()).as_ref() != Some(&share))
}

/// The server and share `text` starts with, or the device it names, in lower
/// case. `None` for a path on a local drive and for a relative path.
fn network_share(text: &str) -> Option<String> {
    let is_separator = |c: char| matches!(c, '/' | '\\');
    // Tools trim some paths before they use them.
    let text = text.trim_start();
    let after_first = text.strip_prefix(is_separator)?;
    // `\??\` is the spelling the Windows kernel uses for `\\?\`.
    let (rest, kernel_spelling) = match after_first.strip_prefix(is_separator) {
        Some(rest) => (rest, false),
        None => (after_first.strip_prefix("??")?, true),
    };
    let mut parts = rest.split(is_separator).filter(|part| !part.is_empty());
    let mut first = parts.next();
    if kernel_spelling || matches!(first, Some("?" | ".")) {
        if !kernel_spelling {
            first = parts.next();
        }
        match first {
            Some(drive) if is_drive(drive) => return None,
            Some(unc) if unc.eq_ignore_ascii_case("unc") => first = parts.next(),
            // Another device can lead to a server as well.
            device => return Some(format!("?\\{}", device.unwrap_or_default().to_lowercase())),
        }
    }
    Some(format!(
        "{}\\{}",
        first.unwrap_or_default().to_lowercase(),
        parts.next().unwrap_or_default().to_lowercase()
    ))
}

fn is_drive(part: &str) -> bool {
    matches!(part.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_paths_are_recognized_by_their_text() {
        for network in [
            r"\\server\share\file.rs",
            "//server/share/file.rs",
            r"\/server\share",
            r"/\server/share",
            r"  \\server\share\file.rs",
            r"\\server",
            r"\\?\UNC\server\share\file.rs",
            r"\\?\unc\server\share",
            "//?/UNC/server/share",
            r"\\.\UNC\server\share",
            r"\??\UNC\server\share",
            r"\\?\GLOBALROOT\Device\Mup\server\share",
            r"\\.\pipe\name",
            r"\\server@SSL\DavWWWRoot\file",
        ] {
            assert!(
                names_other_network_share(network, Path::new(r"C:\work\project")),
                "{network}"
            );
            assert!(
                names_other_network_share(network, Path::new("/home/person/project")),
                "{network}"
            );
        }
        for local in [
            "",
            "src/main.rs",
            r"src\main.rs",
            "/home/person/project/src",
            r"\work\project",
            r"C:\work\project\src",
            r"\\?\C:\work\project\src",
            r"\\.\C:\work",
            r"\??\C:\work",
            "src//main.rs",
            r"src\\server\share",
        ] {
            assert!(
                !names_other_network_share(local, Path::new(r"C:\work\project")),
                "{local}"
            );
        }
    }

    #[test]
    fn a_project_on_a_share_can_name_that_share_only() {
        for root in [
            r"\\Server\Share\project",
            r"\\?\UNC\server\share\project",
            "//server/share/project",
        ] {
            let root = Path::new(root);
            for same in [
                r"\\server\share\project\src",
                "//SERVER/share/project",
                r"\\?\UNC\server\SHARE\project",
            ] {
                assert!(!names_other_network_share(same, root), "{same}");
            }
            for other in [
                r"\\server\other\file",
                r"\\elsewhere\share\file",
                r"\\?\UNC\elsewhere\share",
                r"\\server",
            ] {
                assert!(names_other_network_share(other, root), "{other}");
            }
        }
    }
}
