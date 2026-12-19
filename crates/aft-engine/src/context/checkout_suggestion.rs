use super::{normalize_path, relative_components_under_root};
use crate::access_policy::{AccessDecision, AccessOperation, AccessPolicy};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

pub(super) fn checkout_counterpart(
    original: &Path,
    checkout: &Path,
    indexed: Option<&crate::data_layer::runtime::DataCheckout>,
    may_suggest: impl Fn(&Path, &Path) -> bool,
) -> Option<PathBuf> {
    let relative = relative_components_under_root(original)?;
    if relative.as_os_str().is_empty() {
        return None;
    }

    // Normalize before probing so a spelling such as /../secret never stats
    // the unnormalized path supplied by the caller.
    let normalized_original = normalize_path(original);
    match std::fs::symlink_metadata(&normalized_original) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }

    let checkout = std::fs::canonicalize(checkout).ok()?;
    let candidate = normalize_path(&checkout.join(relative));
    if !candidate.starts_with(&checkout) {
        return None;
    }

    if let Ok(canonical_candidate) = std::fs::canonicalize(&candidate) {
        return (canonical_candidate.starts_with(&checkout)
            && may_suggest(&candidate, &canonical_candidate))
        .then_some(canonical_candidate);
    }

    // Suffix recovery must not turn a traversal or an escaping symlink into
    // a suggestion. Only an already-published inventory of this checkout is
    // consulted; a denied read must not start a filesystem scan.
    if original
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    let indexed = indexed?;
    if crate::inspect::job::normalize_path(indexed.root())
        != crate::inspect::job::normalize_path(&checkout)
    {
        return None;
    }
    let view = indexed.view()?;
    unique_indexed_checkout_suffix(original, view.current_state().paths(), |relative| {
        let spelled = checkout.join(relative);
        let candidate = std::fs::canonicalize(&spelled).ok()?;
        (candidate.starts_with(&checkout)
            && candidate.is_file()
            && may_suggest(&spelled, &candidate))
        .then_some(candidate)
    })
}

fn may_suggest_checkout_path(
    policy: &AccessPolicy,
    operation: AccessOperation,
    spelled: &Path,
    candidate: &Path,
) -> bool {
    // Use the same identity as a read: Windows canonicalization returns a
    // verbatim path, while the policy stores normalized roots and floors.
    // A denied candidate must not affect the uniqueness of a suggestion.
    let identity = crate::path_identity::normalize_path(candidate);
    policy.decide_resolved(operation, &identity, false) == AccessDecision::Allow
        && (operation != AccessOperation::Read
            || crate::policy_path::canonical_link_locations(spelled, candidate).is_ok_and(
                |links| {
                    links
                        .iter()
                        .all(|location| !policy.read_link_location_is_blocked(location))
                },
            ))
}

impl super::AppContext {
    /// For a worker's missing absolute path, the checkout file it most
    /// likely meant: the same path under the checkout, or a unique indexed
    /// suffix match. `None` unless the request may read that file.
    pub(super) fn checkout_path_suggestion(
        &self,
        req_id: &str,
        original: &Path,
        operation: crate::access_policy::AccessOperation,
    ) -> Option<PathBuf> {
        if !original.has_root() || !super::path_access::current_call_is_worker(self) {
            return None;
        }
        let checkout = self.checkout_root_for_message()?;
        let indexed = (operation == AccessOperation::Read)
            .then(|| self.data_checkout.lock().clone())
            .flatten();
        let policy = self.shared_access_policy(req_id).ok()?;
        let suggest = move |original: &Path| {
            checkout_counterpart(
                original,
                &checkout,
                indexed.as_deref(),
                |spelled, candidate| {
                    may_suggest_checkout_path(&policy, operation, spelled, candidate)
                },
            )
        };
        if crate::bounded_io::current().is_some() {
            crate::bounded_io::run(original, None, move |path| Ok(suggest(&path)))
                .ok()
                .flatten()
        } else {
            suggest(original)
        }
    }
}

fn unique_indexed_checkout_suffix(
    original: &Path,
    paths: &[aft_store::checkout::PathRecord],
    readable_candidate: impl Fn(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    // Refuse recovery outside these work budgets rather than claim uniqueness
    // from an incomplete inventory. Without a suggestion the path takes the
    // normal out-of-scope route and asks for permission as before.
    const MAX_PATHS: usize = 100_000;
    const MAX_COMPONENTS: usize = 64;
    if paths.len() > MAX_PATHS {
        return None;
    }
    let mut components = Vec::new();
    for component in original.components() {
        if let Component::Normal(component) = component {
            if components.len() == MAX_COMPONENTS {
                return None;
            }
            components.push(component.to_str()?);
        }
    }
    for start in 0..components.len().saturating_sub(1) {
        let suffix = components[start..].join("/");
        let mut found = None;
        for record in paths {
            if record.path.ends_with(suffix.as_bytes())
                && (record.path.len() == suffix.len()
                    || record.path[record.path.len() - suffix.len() - 1] == b'/')
            {
                let Some(candidate) = std::str::from_utf8(&record.path)
                    .ok()
                    .and_then(&readable_candidate)
                else {
                    continue;
                };
                if found.is_some() {
                    return None;
                }
                found = Some(candidate);
            }
        }
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn checkout_correction_uses_the_same_windows_identity_as_the_read_floor() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        let drive = dir.path().ancestors().last().unwrap();
        let unique = dir.path().file_name().unwrap().to_string_lossy();
        let allowed_name = format!("aft-allowed-{unique}.rs");
        let denied_name = format!("aft-denied-{unique}");
        let denied_folder = root.join(&denied_name);
        let allowed = root.join(&allowed_name);
        let denied = denied_folder.join("hidden.rs");
        std::fs::create_dir_all(&denied_folder).unwrap();
        std::fs::write(&allowed, "pub fn allowed() {}\n").unwrap();
        std::fs::write(&denied, "pub fn hidden() {}\n").unwrap();
        let root = crate::path_identity::canonicalize_normalized(&root);
        let mut config = crate::config::Config {
            project_root: Some(root.clone()),
            ..Default::default()
        };
        config.sandbox.read_deny.push(denied_folder);
        let policy = AccessPolicy::from_config(
            &config,
            &dir.path().join("storage"),
            vec![root.clone()],
            &dir.path().join("home"),
        );

        for (requested, actual, expected) in [
            (drive.join(allowed_name), &allowed, true),
            (drive.join(denied_name).join("hidden.rs"), &denied, false),
        ] {
            assert!(!requested.exists());
            let verbatim = actual.canonicalize().unwrap();
            assert_ne!(verbatim, crate::path_identity::normalize_path(&verbatim));
            let checked = std::cell::Cell::new(false);
            let correction = checkout_counterpart(&requested, &root, None, |spelled, candidate| {
                assert_eq!(candidate, verbatim);
                checked.set(true);
                may_suggest_checkout_path(&policy, AccessOperation::Read, spelled, candidate)
            });
            assert!(
                checked.get(),
                "the canonical candidate must reach the policy check"
            );
            assert_eq!(correction, expected.then_some(verbatim));
        }
    }

    #[cfg(windows)]
    #[test]
    fn checkout_suffix_matches_verbatim_checkout_to_ordinary_index_root() {
        use crate::data_layer::runtime::{DataCheckout, Fresh};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        let file = root.join("crates/project/src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "pub fn marker() {}\n").unwrap();
        let verbatim = std::fs::canonicalize(&root).unwrap();
        let ordinary = crate::windows_path::normalize_windows_path(&verbatim);
        assert_ne!(ordinary, verbatim, "exercise both Windows path spellings");
        let indexed = DataCheckout::open_planes(
            &ordinary,
            &dir.path().join("index"),
            None,
            crate::data_layer::checkout::Planes::ALL,
        )
        .unwrap();
        assert!(matches!(
            indexed.fresh_view(std::time::Duration::from_secs(120)),
            Fresh::Ready(_)
        ));
        assert_eq!(indexed.root(), ordinary);
        let missing = dir.path().join("project/src/lib.rs");
        assert_eq!(
            super::checkout_counterpart(&missing, &verbatim, Some(&indexed), |_, _| true),
            Some(std::fs::canonicalize(&file).unwrap())
        );
        assert_eq!(
            indexed.root(),
            ordinary,
            "comparison must not re-key the store"
        );
    }
}
