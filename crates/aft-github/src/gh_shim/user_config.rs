use super::*;

pub fn configured_connection_file() -> Option<PathBuf> {
    crate::subc_config::cortexkit_user_config_path()
        .and_then(|path| connection_file_from_user_config(&path))
        .or_else(automatic::connection_file)
}

/// The connection file for a check of the bot's route: the configured one, or
/// the daemon's own where the shim is on without a setting.
pub(super) fn connection_file_for_route(config_doc: Option<&str>) -> Option<PathBuf> {
    connection_file_from_config_doc(config_doc.unwrap_or("")).or_else(automatic::connection_file)
}

#[cfg(test)]
pub(super) fn configured_connection_file_from(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    connection_file_from_user_config(&crate::subc_config::user_config_path_from(
        xdg_config_home,
        home,
    )?)
}

fn connection_file_from_user_config(config_path: &Path) -> Option<PathBuf> {
    // This reader becomes `subc_transport::connection_file::discover(explicit)`
    // when the transport API reaches AFT. That call replaces these ordered rungs:
    // explicit (exclusive); non-empty SUBC_CONNECTION_FILE (exclusive); non-empty
    // XDG_RUNTIME_DIR/subc-connection.json; non-empty
    // HOME/.local/share/cortexkit/run/subc-connection.json; user-scoped temp file.
    // Last re-derived 2026-09-06 against subconscious
    // d5e09914b0791a66f2a5a00a9bb3422860ade95e: compare `(rung, guard)` pairs with
    // `subc-transport/src/connection_file.rs::discovery_candidates_with_environment`
    // and resolve `CONNECTION_FILE_NAME` and `PROD_CONNECTION_RELATIVE_PATH`.
    // Pass an explicit path to it: on its own it also looks in the temp folder,
    // where another account can put a file first (it refuses one it finds there).
    // Until the call lands here, only trusted user config can provide the explicit
    // path; invalid or unreadable paths resolve to `None` for the rung classifier.
    let doc = fs::read_to_string(config_path).ok()?;
    connection_file_from_config_doc(&doc).filter(|path| path.is_file())
}

/// Read the raw user-tier `aft.jsonc` document for the shim's config gates.
/// `None` means the config file was absent or unreadable. It cannot opt the
/// shim in; an existing governed launch still takes precedence.
pub(super) fn read_user_config_doc() -> Option<String> {
    #[cfg(test)]
    if fixture::ENABLED.with(std::cell::Cell::get) {
        return Some(r#"{"github":{"shim":true}}"#.into());
    }
    let config_path = crate::subc_config::cortexkit_user_config_path()?;
    fs::read_to_string(config_path).ok()
}

#[cfg(test)]
pub(super) mod fixture {
    thread_local! {
        pub(super) static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // Routing fixtures opt in without changing the environment or supplying a
    // launch marker, which would also change the missing-manifest policy.
    #[must_use]
    pub(crate) struct OptIn(bool);

    impl OptIn {
        pub(crate) fn new() -> Self {
            Self(ENABLED.replace(true))
        }
    }

    impl Drop for OptIn {
        fn drop(&mut self) {
            ENABLED.set(self.0);
        }
    }
}

pub(super) fn connection_file_from_config_doc(doc: &str) -> Option<PathBuf> {
    let value: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(doc)).ok()?;
    let raw = value.get("subc")?.get("connection_file")?.as_str()?.trim();
    let path = PathBuf::from(raw);
    (!raw.is_empty() && path.is_absolute()).then_some(path)
}
