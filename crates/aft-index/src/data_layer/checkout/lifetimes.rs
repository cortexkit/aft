use super::*;

impl Checkout {
    pub(crate) fn reserve_build(&self) -> Option<BuildReservation> {
        let mut live = self.write_live();
        if live.building {
            return None;
        }
        live.building = true;
        live.build_comparisons = 0;
        Some(BuildReservation {
            live: Arc::clone(&self.live),
        })
    }

    pub(crate) fn is_building(&self) -> bool {
        self.live
            .read()
            .expect("no panics while holding it")
            .building
    }

    pub(crate) fn defer_while_building(&self, wake: impl FnOnce() + Send + Sync + 'static) -> bool {
        // Check and register under the same lock as reservation release so a
        // finishing build cannot miss a waiter.
        let mut live = self.write_live();
        if !live.building {
            return false;
        }
        live.build_waiters.push(Box::new(wake));
        true
    }
}

impl Drop for BuildReservation {
    fn drop(&mut self) {
        let waiters = {
            let mut live = self.live.write().expect("no panics while holding it");
            live.building = false;
            std::mem::take(&mut live.build_waiters)
        };
        for wake in waiters {
            wake();
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for CallGraphHold {
    fn drop(&mut self) {
        call_graph_holds_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

#[cfg(test)]
impl Drop for PublicationHold {
    fn drop(&mut self) {
        publication_holds_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}
