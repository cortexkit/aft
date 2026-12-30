use super::{Environment, EnvironmentNames, Start};
use aft_db::asked_programs;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::sync::Mutex;

/// Keep the trusted user settings separate from per-command values. A project's
/// settings, the environment provider and the tool's arguments belong in `call`.
pub struct EnvironmentSources {
    pub base: Environment,
    pub user: EnvironmentNames,
    pub call: EnvironmentNames,
}

impl EnvironmentSources {
    pub(crate) fn for_launch(initial: &Environment, origin: super::EnvironmentOrigin) -> Self {
        let mut base = crate::sandbox_spawn::approved_payload_environment(
            &HashMap::new(),
            &std::env::temp_dir(),
        );
        let mut user =
            crate::sandbox_spawn::approved_payload_environment(&origin.user, &std::env::temp_dir());
        user.retain(|name, _| {
            name.to_str()
                .is_some_and(|name| origin.user.contains_key(name))
        });
        // A request or provider can change discovery inside the sandbox, not
        // the search path programs use once approved to run outside it.
        let path_name = OsStr::new("PATH");
        let path = if origin.call.contains(path_name) {
            let trusted = user.get(path_name).or_else(|| base.get(path_name));
            let gh = initial.get(OsStr::new(crate::gh_shim_paths::GH_SHIMS_DIR_ENV));
            std::env::join_paths(
                gh.into_iter()
                    .map(std::path::PathBuf::from)
                    .chain(trusted.into_iter().flat_map(std::env::split_paths)),
            )
            .ok()
        } else {
            initial.get(path_name).cloned()
        };
        if let Some(path) = path {
            base.insert(path_name.into(), path);
            user.remove(path_name);
        }
        Self {
            base,
            user: user
                .into_iter()
                .map(|(name, value)| (name, Some(value)))
                .collect(),
            call: origin
                .call
                .into_iter()
                .map(|name| {
                    let value = initial.get(&name).cloned();
                    (name, value)
                })
                .collect(),
        }
    }

    /// `path` is AFT's own effective PATH with the managed gh entry, not the
    /// shell's search path with the asking shims.
    pub fn from_settings(
        path: &OsStr,
        user: &HashMap<String, String>,
        call: EnvironmentNames,
    ) -> Self {
        let mut base: Environment = std::env::vars_os()
            .filter(|(name, _)| crate::sandbox_spawn::sandbox_base_environment_key(name))
            .collect();
        base.insert("PATH".into(), path.to_owned());
        Self {
            base,
            user: user
                .iter()
                .map(|(k, v)| (k.into(), Some(v.into())))
                .collect(),
            call,
        }
    }

    /// Only settings supplied by the user or this call count as command overrides.
    pub fn command_names(&self) -> BTreeSet<OsString> {
        self.user.keys().chain(self.call.keys()).cloned().collect()
    }

    pub fn outside(&self, start: &Start, pass_pointers: bool) -> OutsideEnvironment {
        let row = asked_programs::lookup(start.request.program()).map(|entry| entry.program);
        let choosing = |name: &str| row.is_some_and(|row| row.env.is_choosing(name));
        let pointing =
            |name: &str| pass_pointers && row.is_some_and(|row| row.pointing_kind(name).is_some());
        let carrying = |name: &str| row.is_some_and(|row| row.env.is_carrying(name));
        let allowed = |name: &str| {
            !carrying(name) && (super::wire::inert_name(name) || choosing(name) || pointing(name))
        };
        let mut values = self.base.clone();
        let mut omitted = Vec::new();
        for (name, value) in &self.user {
            apply(&mut values, name, value.as_ref());
        }
        for (name, value) in &self.call {
            if name.to_str().is_some_and(allowed)
                || value.is_none() && name.to_str().is_some_and(carrying)
            {
                apply(&mut values, name, value.as_ref());
            }
        }
        let changed: BTreeSet<_> = start.request.changed_names().collect();
        // AFT adds some variables only when the command starts, its own and its
        // Git proxy's settings, so they look like the command's changes. They get
        // no notice.
        let git_proxy = changed.contains(OsStr::new("AFT_MANAGED_GIT_PROXY"));
        let from_aft = |name: &OsStr| {
            name.to_str().is_some_and(|name| {
                name.starts_with("AFT_")
                    || git_proxy && crate::agent_child_env::is_git_config_env(name)
            })
        };
        for &name in &changed {
            let value = start.environment.get(name);
            if name.to_str().is_some_and(allowed) {
                if !matches!(value, Some(None)) {
                    apply(&mut values, name, value.and_then(Option::as_ref));
                }
            } else if value.is_none() && name.to_str().is_some_and(carrying) {
                values.remove(name);
            } else if !from_aft(name) {
                omitted.push(name.to_owned());
            }
        }
        for (name, value) in &self.call {
            if !changed.contains(name.as_os_str())
                && !name.to_str().is_some_and(allowed)
                && !(value.is_none() && name.to_str().is_some_and(carrying))
            {
                omitted.push(name.clone());
            }
        }
        if let Some(path) = values.get_mut(OsStr::new("PATH")) {
            // Keep the daemon's managed gh but never carry the task's entry:
            // it is the only one with a manifest that could reopen this door.
            let entries = std::env::split_paths(path);
            if let Ok(clean) =
                std::env::join_paths(entries.filter(|dir| !super::shims::is_task_shims(dir)))
            {
                *path = clean;
            }
        }
        let shown = values
            .keys()
            .filter_map(|name| {
                let name = name.to_str()?;
                (choosing(name) || pointing(name)).then(|| name.to_owned())
            })
            .collect();
        OutsideEnvironment {
            values,
            shown,
            omitted,
        }
    }
}

fn apply(values: &mut Environment, name: &OsStr, value: Option<&OsString>) {
    if let Some(value) = value {
        values.insert(name.to_owned(), value.clone());
    } else {
        values.remove(name);
    }
}

pub struct OutsideEnvironment {
    pub values: Environment,
    shown: Vec<String>,
    omitted: Vec<OsString>,
}

impl OutsideEnvironment {
    pub fn assignments(&self) -> impl Iterator<Item = (&str, &OsStr)> {
        self.shown.iter().filter_map(|name| {
            let value = self.values.get(OsStr::new(name))?;
            Some((name.as_str(), value.as_os_str()))
        })
    }

    pub fn omitted(&self) -> &[OsString] {
        &self.omitted
    }
}

/// Report at most three distinct omitted names across the whole command, never
/// their values. Names supplied by native programs can contain unprintable bytes.
#[derive(Default)]
pub struct OmittedNames(Mutex<BTreeSet<OsString>>);

impl OmittedNames {
    pub fn notices(&self, program: &str, omitted: &[OsString]) -> Vec<String> {
        let mut shown = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut lines = Vec::new();
        for name in omitted {
            if shown.len() == 3 {
                break;
            }
            if shown.insert(name.clone()) {
                let name = name.as_encoded_bytes().escape_ascii().to_string();
                lines.push(format!(
                    "`{name}` wasn't passed to `{program}`, because it runs outside the sandbox."
                ));
            }
        }
        lines
    }
}
