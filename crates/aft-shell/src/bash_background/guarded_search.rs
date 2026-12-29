use std::collections::HashMap;
use std::path::Path;

use super::SpawnHost;
use crate::sandbox_spawn::SpawnPlan;
use aft_base::guarded_search::{home, notice, omitted};

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare(
    ctx: &dyn SpawnHost,
    session: &str,
    command: &str,
    cwd: &Path,
    project: Option<&Path>,
    storage: &Path,
    plan: &mut SpawnPlan,
    env: &mut HashMap<String, String>,
) -> Result<Option<String>, String> {
    if plan.refusal_code().is_some() {
        return Ok(None);
    }
    let Some(home) = home() else { return Ok(None) };
    let scan = crate::bash_permissions::scan::guarded_search::scan(command, cwd, &home);
    if !scan.needs_guard {
        return Ok(None);
    }

    if let SpawnPlan::Launcher { profile, .. } = plan {
        if profile.mode != crate::config::SandboxMode::Off {
            let mut starts = scan.possible_starts;
            starts.extend(scan.named_paths);
            starts.extend(
                crate::bash_permissions::scan::guarded_search::neighboring_paths(
                    command, cwd, &home,
                ),
            );
            starts.extend(project.map(Path::to_path_buf));
            starts.push(cwd.to_path_buf());
            starts.extend(ctx.registered_search_folders(session));
            let mut denied = omitted(&home, &starts);
            denied.retain(|folder| {
                !crate::bash_permissions::scan::guarded_search::mentions(
                    command,
                    &home,
                    &folder.path,
                )
            });
            let message = notice(&denied);
            profile
                .read_deny
                .extend(denied.into_iter().map(|folder| folder.path));
            return Ok(message);
        }
    }
    crate::agent_child_env::guarded_search::prepend(storage, &home, env)?;
    Ok(None)
}
