//! Where CortexKit's vault keeps the person's saved keys.
//!
//! The vault's store is encrypted. Whoever has the store and its master key
//! has every saved key, and nobody is asked. The master key is normally in the
//! system's own key store, but a person can name a file for it at setup. The
//! service's settings then tell the vault where that file is.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The vault's folder in a CortexKit data folder.
const FOLDER: &str = "claustrum";
const KEY_FILE_SETTING: &str = "/modules/claustrum/env/CK_MASTER_KEY_PATH";
const KEY_FILE_ENV: &str = "CK_MASTER_KEY_PATH";

/// The vault's folder in each place that can be the person's CortexKit data
/// folder, and the key files that the service's settings or `getenv` name.
/// Relative key files are left out: the vault doesn't accept them.
pub(super) fn locations(home: &Path, getenv: &impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let base = |key: &str| {
        getenv(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|path| path.join("cortexkit"))
    };
    let data = std::iter::once(home.join(aft_base::cortexkit_data::HOME_DATA_DIR))
        .chain(base("XDG_DATA_HOME"));
    let settings = std::iter::once(home.join(".config/cortexkit")).chain(base("XDG_CONFIG_HOME"));
    #[cfg(windows)]
    let (data, settings) = (
        data.chain(base("LOCALAPPDATA")).chain(base("APPDATA")),
        settings.chain(base("APPDATA")),
    );
    let mut locations: Vec<_> = data.map(|data| data.join(FOLDER)).collect();
    let keys = settings
        .filter_map(|folder| key_file(&folder.join("subc.jsonc")))
        .chain(getenv(KEY_FILE_ENV).map(PathBuf::from));
    for key in keys.filter(|key| key.is_absolute()) {
        // The vault writes the next key beside the old one while it changes it.
        let mut next = key.clone().into_os_string();
        next.push(".next");
        locations.extend([key, next.into()]);
    }
    locations
}

struct Read {
    settings: PathBuf,
    /// The settings file's time of change and size.
    state: (Option<SystemTime>, u64),
    key: Option<PathBuf>,
}

/// The key file that the service's settings in `settings` name. Every tool call
/// needs this, so the file is only read again after it changed.
fn key_file(settings: &Path) -> Option<PathBuf> {
    static LAST: Mutex<Vec<Read>> = Mutex::new(Vec::new());
    /// More settings files than one process has, except in tests.
    const KEPT: usize = 8;

    let metadata = std::fs::metadata(settings).ok()?;
    let state = (metadata.modified().ok(), metadata.len());
    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(read) = last
        .iter()
        .find(|read| read.settings == settings && read.state == state)
    {
        return read.key.clone();
    }
    let key = std::fs::read_to_string(settings).ok().and_then(|text| {
        let text = aft_base::jsonc::strip_jsonc(&text);
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        value.pointer(KEY_FILE_SETTING)?.as_str().map(PathBuf::from)
    });
    last.retain(|read| read.settings != settings);
    if last.len() == KEPT {
        last.remove(0);
    }
    last.push(Read {
        settings: settings.to_path_buf(),
        state,
        key: key.clone(),
    });
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_vaults_folder_and_the_key_file_of_the_settings_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let settings = home.join(".config/cortexkit/subc.jsonc");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let list = |key: Option<&str>| {
            locations(&home, &|name: &str| match name {
                "XDG_DATA_HOME" => Some(xdg.clone().into_os_string()),
                "XDG_CONFIG_HOME" => Some("relative".into()),
                KEY_FILE_ENV => key.map(OsString::from),
                _ => None,
            })
        };
        let folders = [
            home.join(".local/share/cortexkit/claustrum"),
            xdg.join("cortexkit/claustrum"),
        ];
        assert_eq!(list(None), folders);

        let key = home.join("vault.key");
        let write = |key: &str| {
            let text =
                serde_json::json!({"modules":{"claustrum":{"env":{"CK_MASTER_KEY_PATH":key}}}});
            std::fs::write(&settings, format!("// the service's settings\n{text}")).unwrap();
        };
        write(key.to_str().unwrap());
        let listed = list(None);
        assert!(listed.starts_with(&folders));
        assert_eq!(listed[2..], [key.clone(), home.join("vault.key.next")]);

        // A changed setting counts at once.
        let moved = home.join("other place/vault.key");
        write(moved.to_str().unwrap());
        assert!(list(None).contains(&moved));
        assert!(!list(None).contains(&key));

        // The vault takes no relative path, and broken settings name no file.
        write("vault.key");
        assert_eq!(list(None), folders);
        std::fs::write(&settings, "{").unwrap();
        assert_eq!(list(Some("relative.key")), folders);
        assert!(list(key.to_str()).contains(&key));
    }
}
