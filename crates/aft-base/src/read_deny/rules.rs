use crate::read_rules::{
    comparison_path, relative_to, resource, same_permission_path, Compiled, Effect,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct RuleFilter {
    compiled: Arc<Compiled>,
    root: Arc<Path>,
    canonical_root: Arc<Path>,
    show_ask: bool,
    allowed: Arc<HashSet<PathBuf>>,
    omitted: Option<Arc<Mutex<HashMap<PathBuf, Effect>>>>,
}

impl std::fmt::Debug for RuleFilter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RuleFilter").finish_non_exhaustive()
    }
}

impl PartialEq for RuleFilter {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.compiled, &other.compiled)
            && self.root == other.root
            && self.canonical_root == other.canonical_root
            && self.show_ask == other.show_ask
            && Arc::ptr_eq(&self.allowed, &other.allowed)
            && match (&self.omitted, &other.omitted) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for RuleFilter {}

impl RuleFilter {
    pub fn new(
        compiled: Arc<Compiled>,
        root: &Path,
        canonical_root: &Path,
        show_ask: bool,
    ) -> Self {
        Self {
            compiled,
            root: Arc::from(comparison_path(root).as_ref()),
            canonical_root: Arc::from(comparison_path(canonical_root).as_ref()),
            show_ask,
            allowed: Arc::default(),
            omitted: Some(Arc::default()),
        }
    }

    /// Only the file the person was asked about may be added here, never a
    /// prefix that would grant the rest of a directory.
    pub fn allow(&mut self, path: PathBuf) {
        let path = comparison_path(&path).into_owned();
        if let Some(omitted) = &self.omitted {
            omitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&path);
        }
        Arc::make_mut(&mut self.allowed).insert(path);
    }

    pub(super) fn uncounted(&self) -> Self {
        Self {
            omitted: None,
            ..self.clone()
        }
    }

    pub fn fingerprint(&self) -> blake3::Hash {
        if self.allowed.is_empty() {
            return self.compiled.fingerprint();
        }
        let mut allowed = self.allowed.iter().collect::<Vec<_>>();
        allowed.sort();
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.compiled.fingerprint().as_bytes());
        for path in allowed {
            hasher.update(path.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
        }
        hasher.finalize()
    }

    pub fn effect(&self, path: &Path) -> Effect {
        let path = if path.is_absolute() {
            std::borrow::Cow::Borrowed(path)
        } else {
            std::borrow::Cow::Owned(self.root.join(path))
        };
        let path = comparison_path(&path);
        let path: &Path = path.as_ref();
        let effect = self
            .compiled
            .effect(&resource(path, &self.root, &self.canonical_root));
        // A host approval can settle an ask, not a denial on a spelling the
        // search already knows is closed.
        if effect != Effect::Ask {
            return effect;
        }
        if self.allowed.contains(path) {
            return Effect::Allow;
        }
        // A resolved spelling of the project root still names the same
        // project-relative file the host approved.
        if !self.allowed.is_empty() && self.root != self.canonical_root {
            if let Some(relative) = relative_to(path, &self.canonical_root) {
                if self.allowed.contains(&self.root.join(relative)) {
                    return Effect::Allow;
                }
            }
        }
        effect
    }

    /// Explicit arguments are not name discovery, even for glob.
    pub fn closes_named(&self, path: &Path, target: &Path) -> bool {
        self.effect(path) != Effect::Allow
            || (path != target && self.effect(target) != Effect::Allow)
            || self.requires_alias_approval(path, target)
    }

    /// Keep a link's target subject to the filter even after the host allowed
    /// the named path. Outline and zoom may read an `ask` file in a private
    /// draft, but must ask the host before returning that file's results.
    pub fn closes_followed(&self, path: &Path, target: &Path) -> bool {
        path != target && (self.holds(target) || self.requires_alias_approval(path, target))
    }

    pub(super) fn holds(&self, path: &Path) -> bool {
        self.check(path, self.effect(path), false)
    }

    pub(super) fn leaves_out(&self, path: &Path) -> bool {
        self.check(path, self.effect(path), true)
    }

    pub(super) fn leaves_out_member(&self, root: &Path, member: &Path) -> bool {
        if (self.root.as_ref() == root || self.canonical_root.as_ref() == root)
            && !member.is_absolute()
            && self.allowed.is_empty()
            && root.parent().is_some()
        {
            // Index members already use the relative spelling in a read
            // question. Don't allocate an absolute path for open files.
            let effect = self.compiled.effect(&member.to_string_lossy());
            return effect != Effect::Allow
                && !(effect == Effect::Ask && self.show_ask)
                && self.check(&root.join(member), effect, true);
        }
        self.leaves_out(&root.join(member))
    }

    pub(super) fn check_alias(&self, path: &Path, target: &Path, count: bool) -> bool {
        let effect = self.effect(path);
        if path == target || effect == Effect::Deny {
            return self.check(path, effect, count);
        }
        let target_effect = self.effect(target);
        if target_effect == Effect::Deny
            || (target_effect == Effect::Ask && effect == Effect::Allow)
        {
            self.check(target, target_effect, count)
        } else if effect == Effect::Allow
            && target_effect == Effect::Allow
            && self.requires_alias_approval(path, target)
        {
            // A discovery result cannot ask about both spellings later by
            // returning the name of only one of them.
            if count {
                self.note(path, Effect::Ask);
            }
            true
        } else {
            self.check(path, effect, count)
        }
    }

    fn requires_alias_approval(&self, path: &Path, target: &Path) -> bool {
        if path == target || !path.is_absolute() || !target.is_absolute() {
            return false;
        }
        let named = comparison_path(path);
        let resolved = comparison_path(target);
        if self.allowed.contains(named.as_ref()) && self.allowed.contains(resolved.as_ref()) {
            return false;
        }
        let named = resource(&named, &self.root, &self.canonical_root);
        let resolved = resource(&resolved, &self.root, &self.canonical_root);
        Path::new(resolved.as_ref()).is_absolute()
            && !same_permission_path(&named, &resolved)
            && matches!(
                (
                    self.compiled.matched_effect(&named),
                    self.compiled.matched_effect(&resolved)
                ),
                (Some(Effect::Allow), None) | (None, Some(Effect::Allow))
            )
    }

    fn check(&self, path: &Path, effect: Effect, count: bool) -> bool {
        if effect == Effect::Allow || (effect == Effect::Ask && self.show_ask) {
            return false;
        }
        if count {
            self.note(path, effect);
        }
        true
    }

    /// Also used when outline or zoom has to drop an `ask` file after the
    /// host sees its source question but before the private render is sent.
    pub fn note(&self, path: &Path, effect: Effect) {
        if let Some(omitted) = &self.omitted {
            omitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(path.to_path_buf())
                .and_modify(|previous| {
                    if effect == Effect::Deny {
                        *previous = effect;
                    }
                })
                .or_insert(effect);
        }
    }

    pub fn counts(&self) -> (usize, usize) {
        self.omitted.as_ref().map_or((0, 0), |omitted| {
            let omitted = omitted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                omitted.len(),
                omitted
                    .values()
                    .filter(|effect| **effect == Effect::Ask)
                    .count(),
            )
        })
    }
}
