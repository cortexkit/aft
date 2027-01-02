use std::collections::HashMap;
use std::path::Path;

use crate::sandbox_spawn::{ChildEnvironment, SpawnPlan};

pub(super) fn for_build_server(
    plan: &SpawnPlan,
    configured_env_names: &[String],
    explicit_runon: bool,
    request: &HashMap<String, String>,
    storage_root: &Path,
) -> ChildEnvironment {
    let environment = if !plan.is_native_launcher() && plan.host_shell_path().is_none() {
        // Configured bash.env applies locally. Layer the explicit request and
        // bash.runon_env above the filtered ambient environment instead.
        std::env::vars_os()
            .filter(|(key, _)| {
                !key.to_str().is_some_and(|name| {
                    configured_env_names.iter().any(|configured| {
                        configured == name || (cfg!(windows) && configured.eq_ignore_ascii_case(name))
                    })
                })
            })
            .chain(request.iter().map(|(key, value)| (key.into(), value.into())))
            // The local fallback still needs launch controls from the request.
            .filter(|(key, _)| key != crate::give_way::CONTROL_ENV)
            .collect()
    } else {
        let mut environment =
            crate::sandbox_spawn::proxy_variables::environment_for_build_server(plan, request);
        if !explicit_runon {
            crate::agent_child_env::managed_chat::restore_remote_override(
                &mut environment,
                request,
            );
        }
        environment
    };
    #[cfg(unix)]
    let environment =
        crate::agent_child_env::cargo_git_fetch::without_added_value(environment, request);
    let mut environment = environment;
    crate::agent_child_env::remove_local_git_settings(&mut environment, storage_root);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::rm_guard::remove_from_snapshot(&mut environment);
    environment
}
