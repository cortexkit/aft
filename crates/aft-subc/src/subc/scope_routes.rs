//! Keep scoped route keys current without rebuilding them when route identities are unchanged.

use super::{stamp_key, RouteChannel, RouteIdentity, RouteIdentityData};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
};

#[derive(Default)]
pub struct RoutedScopes {
    identities: Vec<Weak<RouteIdentityData>>,
    pub keys: Arc<HashSet<(String, String, u64)>>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub rebuilds: usize,
    #[cfg(any(test, feature = "test-hooks"))]
    pub key_builds: usize,
}

impl RoutedScopes {
    pub fn update(&mut self, routes: &HashMap<RouteChannel, RouteIdentity>) {
        let scoped = routes.values().filter(|route| route.scope.is_some());
        // Weak pointers prevent address reuse but do not keep closed routes alive.
        // An unchanged map yields the same immutable identities in the same order.
        if scoped
            .clone()
            .map(|route| Arc::as_ptr(&route.0))
            .eq(self.identities.iter().map(Weak::as_ptr))
        {
            return;
        }

        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.rebuilds += 1;
        }
        self.identities.clear();
        let mut current = HashSet::with_capacity(self.keys.len());
        for route in scoped {
            self.identities.push(Arc::downgrade(&route.0));
            let stamp = route.scope.as_ref().expect("scoped route");
            let key = stamp_key(stamp);
            #[cfg(any(test, feature = "test-hooks"))]
            {
                self.key_builds += 1;
            }
            current.insert(key);
        }
        self.keys = Arc::new(current);
    }
}
