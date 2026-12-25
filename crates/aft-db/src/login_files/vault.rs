//! Where CortexKit's vault keeps the person's saved keys.
//!
//! The vault's store is encrypted. Whoever has the store and its master key
//! has every saved key, and nobody is asked. The master key is normally in the
//! system's own key store, but a person can name a file for it at setup, or
//! protect it with a password or the system's credential service. Then it lies
//! in a file as well.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The vault's folder in a CortexKit data folder. Every other entry there
/// whose name starts with this belongs to a vault too: `claustrum-key` holds
/// the protected key, and `claustrum.aside-…` is a vault that was replaced.
const FOLDER: &str = "claustrum";
/// Holds one folder for each update. `ck upgrade` copies every store into it
/// first, each into a `store-…` folder, and doesn't say there whose it is.
const UPDATES: &str = "windows";
const UPDATE_COPY: &str = "store-";
/// In the vault's folder: names the key file on its second line, as `file:…`.
const KEY_SOURCE: &str = "key-source";
const KEY_FILE_SETTING: &str = "/modules/claustrum/env/CK_MASTER_KEY_PATH";
const KEY_FILE_ENV: &str = "CK_MASTER_KEY_PATH";

/// The vault's files in each place that can be the person's CortexKit data
/// folder, and the key files that the vault itself, the service's settings or
/// `getenv` name. Relative key files are left out: the vault takes none.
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
    let mut locations = Vec::new();
    let mut keys: Vec<_> = getenv(KEY_FILE_ENV)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    for data in data {
        let vaults = remembered(&data, vaults_in);
        keys.extend(
            vaults
                .iter()
                .flat_map(|vault| remembered(&vault.join(KEY_SOURCE), key_of_source)),
        );
        // Also closed while they don't exist, so that nobody can prepare them.
        let usual = [FOLDER, "claustrum-key"].map(|name| data.join(name));
        locations.extend(vaults.into_iter().filter(|vault| !usual.contains(vault)));
        locations.extend(usual);
        // An update's folder gets its name when its copies are complete.
        locations.extend(remembered(&data.join(UPDATES), copies_in));
    }
    keys.extend(
        settings.flat_map(|folder| remembered(&folder.join("subc.jsonc"), key_of_settings)),
    );
    keys.sort_unstable();
    keys.dedup();
    for key in keys.into_iter().filter(|key| key.is_absolute()) {
        // The vault writes the next key beside the old one while it changes it.
        let mut next = key.clone().into_os_string();
        next.push(".next");
        locations.extend([key, next.into()]);
    }
    locations
}

/// The entries of `folder` whose name starts with `start`.
fn entries(folder: &Path, start: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(start))
        .map(|entry| entry.path())
        .collect();
    entries.sort_unstable();
    entries
}

fn vaults_in(data: &Path) -> Vec<PathBuf> {
    entries(data, FOLDER)
}

fn copies_in(updates: &Path) -> Vec<PathBuf> {
    entries(updates, "")
        .iter()
        .flat_map(|update| entries(update, UPDATE_COPY))
        .collect()
}

fn key_of_source(record: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(record).unwrap_or_default();
    text.lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("file:"))
        .map(PathBuf::from)
        .into_iter()
        .collect()
}

fn key_of_settings(settings: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(settings).unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&aft_base::jsonc::strip_jsonc(&text))
        .ok()
        .and_then(|settings| {
            settings
                .pointer(KEY_FILE_SETTING)?
                .as_str()
                .map(PathBuf::from)
        })
        .into_iter()
        .collect()
}

struct Read {
    source: PathBuf,
    /// The time of the last change and the size.
    state: (Option<SystemTime>, u64),
    found: Vec<PathBuf>,
}

/// What `read` finds in the file or folder `source`, which is only read again
/// after it changed: every tool call needs this.
fn remembered(source: &Path, read: impl FnOnce(&Path) -> Vec<PathBuf>) -> Vec<PathBuf> {
    static LAST: Mutex<Vec<Read>> = Mutex::new(Vec::new());
    /// More sources than one process has, except in tests.
    const KEPT: usize = 32;

    let Ok(metadata) = std::fs::metadata(source) else {
        return Vec::new();
    };
    let state = (metadata.modified().ok(), metadata.len());
    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(read) = last
        .iter()
        .find(|read| read.source == source && read.state == state)
    {
        return read.found.clone();
    }
    let found = read(source);
    last.retain(|read| read.source != source);
    if last.len() == KEPT {
        last.remove(0);
    }
    last.push(Read {
        source: source.to_path_buf(),
        state,
        found: found.clone(),
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_vaults_files_and_every_key_file_that_is_named_are_listed() {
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
        let data = home.join(".local/share/cortexkit");
        let folders: Vec<_> = [&data, &xdg.join("cortexkit")]
            .into_iter()
            .flat_map(|data| ["claustrum", "claustrum-key"].map(|name| data.join(name)))
            .collect();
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
        assert_eq!(listed[4..], [key.clone(), home.join("vault.key.next")]);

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

        // A vault that was moved aside, and the key file that it names itself.
        let aside = data.join("claustrum.aside-2026-12-25");
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::create_dir_all(data.join("synapse")).unwrap();
        std::fs::write(
            aside.join(KEY_SOURCE),
            format!("claustrum-key-source-v1\nfile:{}\n", key.display()),
        )
        .unwrap();
        let listed = list(None);
        assert!(
            listed.contains(&aside) && listed.contains(&key),
            "{listed:?}"
        );
        assert!(!listed.contains(&data.join("synapse")));

        // The copies of an update are closed, its log isn't.
        let copy = data.join("windows/20261225-080000-ab12/store-0");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.with_file_name("log.txt"), "log").unwrap();
        assert!(list(None).contains(&copy));
        assert!(!list(None).iter().any(|path| path.ends_with("log.txt")));
        std::fs::write(
            aside.join(KEY_SOURCE),
            "claustrum-key-source-v1\npassword\n",
        )
        .unwrap();
        assert!(!list(None).contains(&key));
    }
}
