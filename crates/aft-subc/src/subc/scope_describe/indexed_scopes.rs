use super::*;

#[derive(Default)]
pub struct IndexedScopes {
    all: HashMap<scope_watch::Key, ScopeStamp>,
    active: HashMap<scope_watch::Key, ScopeStamp>,
    epochs: HashMap<String, HashMap<String, Vec<u64>>>,
    dirty: bool,
    #[cfg(any(test, feature = "test-hooks"))]
    pub rebuilds: usize,
}

impl IndexedScopes {
    pub fn refresh(
        &mut self,
        inventory: &scope_watch::Inventory,
        current: &scope_watch::Inventory,
    ) {
        if inventory.sources == current.sources {
            return;
        }
        self.all = current.scopes();
        self.dirty = true;
    }

    pub(super) fn all(&self) -> &HashMap<scope_watch::Key, ScopeStamp> {
        &self.all
    }

    pub(super) fn active(&self) -> &HashMap<scope_watch::Key, ScopeStamp> {
        &self.active
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn reconcile(&mut self, confirmed: &HashSet<scope_watch::Key>) -> bool {
        if !std::mem::take(&mut self.dirty) {
            return false;
        }
        self.active.clear();
        self.epochs.clear();
        for (key, stamp) in self.all.iter().filter(|(key, _)| !confirmed.contains(*key)) {
            self.active.insert(key.clone(), stamp.clone());
            self.epochs
                .entry(key.0.clone())
                .or_default()
                .entry(key.1.clone())
                .or_default()
                .push(key.2);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.rebuilds += 1;
        }
        true
    }

    pub fn group(
        &self,
        reference: &ScopeReference,
    ) -> impl Iterator<Item = (scope_watch::Key, ScopeStamp)> + '_ {
        let (owner, reference) = reference.clone();
        self.epochs
            .get(&owner)
            .and_then(|refs| refs.get(&reference))
            .into_iter()
            .flatten()
            .map(move |epoch| {
                let key = (owner.clone(), reference.clone(), *epoch);
                let stamp = self.active[&key].clone();
                (key, stamp)
            })
    }
}
