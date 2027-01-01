//! Separate personal chat settings from settings owned by shared project services.

use super::{parsed, ConfigTier, Harness};
use crate::config::Config;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

const PROJECT_KEYS: &[&str] = &[
    "indexes", "index", "semantic", "search", "lsp", "idle", "memory",
];

pub fn log_shared_overrides(tiers: &[ConfigTier], harness: &Harness) {
    static LOGGED: OnceLock<Mutex<HashSet<(&'static str, String)>>> = OnceLock::new();
    let app = harness.wire_label();
    for tier in tiers {
        let Ok(document) = parsed::parse_config_object(tier) else {
            continue;
        };
        let Some(block) = document.get("harnesses").and_then(|apps| apps.get(&app)) else {
            continue;
        };
        for key in PROJECT_KEYS
            .iter()
            .copied()
            .filter(|key| block.get(key).is_some())
            .chain(
                block
                    .pointer("/experimental/lsp_ty")
                    .map(|_| "experimental.lsp_ty"),
            )
        {
            let mut logged = LOGGED
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if logged.insert((key, app.clone())) {
                tracing::info!(
                    setting = %format_args!("harnesses.{app}.{key}"),
                    "Personal chats ignore this app override for a shared project setting; set it outside the app override."
                );
            }
        }
    }
}

/// Overlay only settings used by the requesting chat. Keep runtime fields
/// (storage, cache, provider handles and indexes) from the project snapshot.
pub fn apply_chat_settings(project: &Config, chat: Config) -> Config {
    let mut config = project.clone();
    macro_rules! copy_chat {
        ($($field:ident),* $(,)?) => { $(config.$field = chat.$field;)* };
    }
    copy_chat!(
        harness,
        hashline_enabled,
        revision_reads,
        format_on_edit,
        user_formatting,
        formatter_timeout_secs,
        type_checker_timeout_secs,
        validate_on_edit,
        formatter,
        checker,
        disabled_tools,
        file_access,
        pi_external_access_ask,
        shell,
        sandbox,
        remote_exec,
        bash,
        experimental_bash_rewrite,
        experimental_bash_compress,
        experimental_bash_background,
        foreground_wait_window_ms,
        bash_long_running_reminder_enabled,
        bash_long_running_reminder_interval_ms,
        inspect,
        backup,
        github,
        gh_shim,
        git,
        url_fetch_allow_private,
    );
    config.aft_search_registered = config.tool_registered("aft_search");
    config
}
