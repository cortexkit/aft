use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use aft_engine::bash_permissions::host_lane_analyzer::{
    analyze_for_project, Analysis, ProjectInputs,
};
use aft_engine::config_live::TierSource;

use super::AppContext;
use crate::bash_background::BashShell;
use crate::config_resolve::{ConfigMode, ConfigTier};

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_card(
    ctx: &AppContext,
    root: &Path,
    storage: &Path,
    task_storage: &Path,
    shell: BashShell,
    shell_path: &Path,
    cwd: &Path,
    command: &str,
    env: &BTreeMap<OsString, OsString>,
) -> Option<Analysis> {
    if shell != BashShell::Bash || ctx.config().project_root.is_none() {
        return None;
    }
    let sources = ctx.config_live().sources()?;
    let sources = [&sources.user, &sources.project];
    let tiers = sources
        .iter()
        .filter_map(|s| tier(s, s.text.clone()))
        .collect::<Vec<_>>();
    let mut current = Vec::new();
    for source in sources {
        let text = match source.path.as_ref().map(|path| {
            crate::config::open_config_file(path)
                .and_then(|file| crate::subc_config::read_bounded_config(file, 1024 * 1024))
        }) {
            Some(Ok(text)) => Some(text),
            Some(Err(error))
                if error.kind() == std::io::ErrorKind::NotFound && source.from_file =>
            {
                None
            }
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => source.text.clone(),
            Some(Err(_)) => return None,
            None => source.text.clone(),
        };
        current.extend(tier(source, text));
    }
    let db = ctx.db()?;
    let conn = db.lock().ok()?;
    let task_roots = [task_storage.join("bash-tasks")];
    let daemon_connection = ctx.app().subc_connection_file();
    let config_mode = ConfigMode::from_daemon_connection(daemon_connection.as_deref());
    let analyze = |tiers| {
        analyze_for_project(
            command,
            shell,
            shell_path,
            cwd,
            env,
            ProjectInputs {
                project_root: root,
                tiers,
                config_mode,
                storage_root: storage,
                task_roots: &task_roots,
                db: &conn,
            },
        )
        .ok()
    };
    let result = analyze(&current)?;
    // An on-disk change may not have reached every live session yet. Keep the
    // old authority bound as well until the active configuration catches up.
    if tiers
        .iter()
        .map(|t| (&t.tier, &t.doc))
        .ne(current.iter().map(|t| (&t.tier, &t.doc)))
        && analyze(&tiers)? != result
    {
        return None;
    }
    Some(result)
}

fn tier(source: &TierSource, doc: Option<String>) -> Option<ConfigTier> {
    Some(ConfigTier {
        tier: source.tier.into(),
        source: source
            .path
            .as_ref()
            .map_or_else(|| source.tier.into(), |p| p.to_string_lossy().into_owned()),
        doc: doc?,
    })
}
