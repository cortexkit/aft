use super::{credential_paths_with_resolver, folded, home_logins, starts_like};
use std::path::{Path, PathBuf};

/// Login entries together with their original spellings, for explaining what
/// a sandboxed command could not see. This does not decide access.
pub struct CredentialPlaces(Vec<Place>);

struct Place {
    display: String,
    aliases: Vec<PathBuf>,
    cargo: bool,
}

impl CredentialPlaces {
    pub fn load(home: &Path, roots: &[PathBuf]) -> Self {
        let account = crate::production_storage::account_home().ok();
        let getenv = |key: &str| std::env::var_os(key);
        let mut places = Self(Vec::new());
        for home in std::iter::once(home).chain(account.as_deref().filter(|other| *other != home)) {
            let (overrides, cargo) =
                credential_paths_with_resolver(home, roots, &getenv, |_, path| vec![path]);
            for path in home_logins(home, &getenv).into_iter().chain(overrides) {
                places.push(path, home, false);
            }
            for folder in cargo {
                if let Ok(entries) = std::fs::read_dir(&folder) {
                    for entry in entries.flatten() {
                        if starts_like(&folded(&entry.path()), &folded(&folder.join("credentials")))
                        {
                            places.push(entry.path(), home, false);
                        }
                    }
                }
                places.push(folder.join("credentials"), home, true);
            }
        }
        places
    }

    fn push(&mut self, path: PathBuf, home: &Path, cargo: bool) {
        let Ok(aliases) = crate::sandbox_profile::resolve_env_deny_paths(path.clone(), "login")
        else {
            return;
        };
        let display = match path.strip_prefix(home) {
            Ok(relative) => relative
                .components()
                .fold("~".to_owned(), |mut text, part| {
                    text.push('/');
                    text.push_str(&part.as_os_str().to_string_lossy());
                    text
                }),
            Err(_) => path.to_string_lossy().into_owned(),
        };
        self.0.push(Place {
            display,
            aliases: aliases.iter().map(|path| folded(path)).collect(),
            cargo,
        });
    }

    /// The listed place at or above `path`, not a login somewhere below it.
    pub fn holding(&self, path: &Path) -> Option<&str> {
        let path = folded(path);
        self.0.iter().find_map(|place| {
            place
                .aliases
                .iter()
                .any(|alias| path.starts_with(alias) || (place.cargo && starts_like(&path, alias)))
                .then_some(place.display.as_str())
        })
    }
}
