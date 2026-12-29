//! Marks local children so a nested harness does not activate the personal plugin.

use std::cell::Cell;
use std::collections::HashMap;

pub(crate) const ENV: &str = "CORTEXKIT_MANAGED_CHAT";

thread_local! {
    static MANAGED: Cell<bool> = const { Cell::new(false) };
}

/// Carry the verified route's classification through synchronous shell dispatch.
/// Standalone dispatch has no route and leaves the default unset.
pub fn with_route<T>(managed: bool, run: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            MANAGED.set(self.0);
        }
    }
    let _reset = Reset(MANAGED.replace(managed));
    run()
}

pub(crate) fn is_name(name: &str) -> bool {
    name == ENV || (cfg!(windows) && name.eq_ignore_ascii_case(ENV))
}

#[doc(hidden)]
pub fn strip_override(environment: &mut HashMap<String, String>) {
    environment.retain(|name, _| !is_name(name));
}

/// Set the launch value after request and provider overrides have been merged.
/// The remote request must use its own unmarked environment map.
#[doc(hidden)]
pub fn apply_local(environment: &mut HashMap<String, String>) {
    strip_override(environment);
    if MANAGED.get() {
        environment.insert(ENV.into(), "1".into());
    }
}

/// Automatic build routing can launch locally after a remote refusal, even
/// after a restart. Freeze the mark only in that local launch snapshot.
#[cfg(unix)]
pub(crate) fn apply_local_snapshot(environment: &mut crate::sandbox_spawn::ChildEnvironment) {
    environment.remove(std::ffi::OsStr::new(ENV));
    if MANAGED.get() {
        environment.insert(ENV.into(), "1".into());
    }
}

/// A sandbox snapshot prepared for local fallback may be the starting point
/// for the wire environment. Restore the original request's entry so the
/// existing remote filter never sees the value that AFT added for local use.
pub(crate) fn restore_remote_override(
    environment: &mut crate::sandbox_spawn::ChildEnvironment,
    request: &HashMap<String, String>,
) {
    environment.remove(std::ffi::OsStr::new(ENV));
    if let Some(value) = request.get(ENV) {
        environment.insert(ENV.into(), value.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_chat_canonicalizes_windows_spelling_and_restores_route_context() {
        const MIXED: &str = "CortexKit_Managed_Chat";
        let mut env = HashMap::from([(ENV.into(), "0".into()), (MIXED.into(), "spoof".into())]);
        with_route(true, || apply_local(&mut env));
        assert_eq!(env[ENV], "1");
        assert_eq!(env.contains_key(MIXED), !cfg!(windows));
        apply_local(&mut env);
        assert!(!env.contains_key(ENV));
    }
}
