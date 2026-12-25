//! Which commands get a look at the CortexKit settings files before they start
//! and after they have ended (see `aft_base::settings_notes`): those whose own
//! text names the settings folder or a file in it.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_base::network_share::withheld;
use aft_base::settings_notes;

use super::BashParams;
use crate::bash_permissions::scan::written_path_targets;
use crate::bash_permissions::scan_report::{self, Shell};
use crate::context::AppContext;

/// How long a command may wait for the scan that only looks for this.
const SCAN_TIME: Duration = Duration::from_millis(250);

thread_local! {
    /// The last command that the permission scan read here, and the places it
    /// found.
    static FOUND: RefCell<Option<(String, Vec<PathBuf>)>> = const { RefCell::new(None) };
}

/// Run the permission scan of a command, and keep the places it finds if the
/// command may name a settings file.
pub(super) fn listen<T>(command: &str, workdir: &Path, scan: impl FnOnce() -> T) -> T {
    if !settings_notes::may_be_named(command, workdir) {
        return scan();
    }
    let (result, places) = scan_report::places_of(scan);
    FOUND.set(Some((command.to_owned(), places)));
    result
}

/// Watch the settings files around `command`, which is about to start in
/// `workdir` on this computer, if it names one.
pub(super) fn expect(ctx: &AppContext, params: &BashParams, command: &str, workdir: &Path) {
    let found = FOUND.take();
    if !settings_notes::may_be_named(command, workdir) {
        return;
    }
    let project = ctx.config().project_root.clone();
    let project = project.as_deref().unwrap_or(workdir);
    // Nobody is asked here about a network folder, so none is looked at.
    let _shares = scan_report::network_share_scope(project);
    let mut places = match found {
        Some((read, places)) if read == command => places,
        _ => scan(params, command, project, workdir),
    };
    // The scan leaves out what a program gets as its argument or in its code.
    let text = settings_notes::with_config_home(command);
    let written = |start| {
        written_path_targets(&text, start)
            .into_iter()
            .map(|target| target.path)
    };
    places.extend(written(None));
    // Any word can be a relative path, so only a file that exists counts.
    places.extend(written(Some(workdir)).filter(|path| !withheld(path) && path.exists()));
    settings_notes::expect_command(
        places.iter().map(PathBuf::as_path),
        params.description.as_deref(),
    );
}

/// The places that a command names when no permission scan has read it.
fn scan(params: &BashParams, command: &str, project: &Path, workdir: &Path) -> Vec<PathBuf> {
    let shell = if params.shell.is_powershell() {
        Shell::PowerShell
    } else {
        Shell::Posix
    };
    let (_, places) =
        scan_report::places_of(|| scan_report::scan(command, project, workdir, shell, SCAN_TIME));
    places
}
