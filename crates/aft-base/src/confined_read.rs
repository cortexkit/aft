//! Path rules of a root-confined call that crates below the read fence need.
//!
//! The fence itself is in `aft_db::read_fence`, which installs its check here
//! for each thread that works for a confined call.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use crate::network_share::{place_in_text, Place};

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
    // Tools trim some paths before they use them.
    match place_in_text(input.trim_start()) {
        Place::Local => false,
        elsewhere => elsewhere != place_in_text(&root.to_string_lossy()),
    }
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
            r"\\.\UNC.\server\share\file",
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

    /// Windows serves these files itself, so nothing signs in for them. The
    /// check of the resolved path refuses them like any path outside the project.
    #[test]
    fn linux_systems_of_windows_are_on_no_other_computer() {
        let root = Path::new(r"C:\work\project");
        assert!(!names_other_network_share(r"\\wsl$\Ubuntu\home", root));
        assert!(names_other_network_share(r"\\wsl$\..\share", root));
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
