use std::collections::BTreeMap;

use super::{ActorState, ExecutorContext, ProjectRootId, SchedulerState};

#[derive(Default)]
pub(super) struct DispatchWork {
    // Keep the original registration order, including empty roots: a pass
    // that runs out of workers resumes at the next registration position.
    order: Vec<u64>,
    next_slot: u64,
    active: BTreeMap<u64, ProjectRootId>,
    #[cfg(test)]
    dense_order: Vec<ProjectRootId>,
}

impl DispatchWork {
    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(super) fn roots(&self) -> impl ExactSizeIterator<Item = &ProjectRootId> {
        self.active.values()
    }

    fn register(&mut self, _root: &ProjectRootId) -> u64 {
        let slot = self.next_slot;
        self.next_slot += 1;
        self.order.push(slot);
        #[cfg(test)]
        self.dense_order.push(_root.clone());
        slot
    }

    fn remove(&mut self, slot: u64) {
        let position = self.order.binary_search(&slot).expect("registered slot");
        self.order.remove(position);
        self.active.remove(&slot);
        #[cfg(test)]
        self.dense_order.remove(position);
    }

    pub(super) fn sync<C: ExecutorContext>(
        &mut self,
        root: &ProjectRootId,
        actor: &mut ActorState<C>,
    ) {
        // The class pass also resets unused round-robin credit. Keep such roots
        // until the cursor reaches them, even if a side lane or cancellation
        // emptied their queues. Resetting earlier would change the next turn.
        let active = actor.deficit != 0 || actor.has_queued_jobs();
        if active != actor.dispatch_indexed {
            if active {
                self.active.insert(actor.dispatch_slot, root.clone());
            } else {
                self.active.remove(&actor.dispatch_slot);
            }
            actor.dispatch_indexed = active;
        }
    }
}

impl<C: ExecutorContext> SchedulerState<C> {
    #[rustfmt::skip]
    test_support_visibility! {
    pub(super) fn insert_actor(&mut self, root: ProjectRootId, ctx: std::sync::Arc<C>) {
        let mut actor = ActorState::new(ctx);
        actor.dispatch_slot = self.dispatch_work.register(&root);
        self.actors.insert(root, actor);
    }
    }

    #[rustfmt::skip]
    test_support_visibility! {
    pub(super) fn update_actor_queue<T>(
        &mut self,
        root: &ProjectRootId,
        update: impl FnOnce(&mut ActorState<C>) -> T,
    ) -> Option<T> {
        let actor = self.actors.get_mut(root)?;
        let result = update(actor);
        self.dispatch_work.sync(root, actor);
        Some(result)
    }
    }

    pub(super) fn remove_registered_actor(
        &mut self,
        root: &ProjectRootId,
    ) -> Option<ActorState<C>> {
        let actor = self.actors.remove(root)?;
        self.dispatch_work.remove(actor.dispatch_slot);
        Some(actor)
    }
}

/// A pass consumes at most one revolution, including skipped positions.
pub(super) struct DispatchSweep {
    remaining: usize,
}

impl DispatchSweep {
    pub(super) fn new(work: &DispatchWork) -> Self {
        Self {
            remaining: work.len(),
        }
    }

    pub(super) fn next<C: ExecutorContext>(
        &mut self,
        state: &mut SchedulerState<C>,
        class_pass: bool,
    ) -> Option<ProjectRootId> {
        if self.remaining == 0 {
            return None;
        }
        let work = &state.dispatch_work;
        let len = work.len();
        // Registration removal can leave the cursor past the end. Class and
        // side-lane passes have historically wrapped it differently.
        if state.cursor >= len {
            state.cursor = if class_pass { 0 } else { state.cursor % len };
        }
        #[cfg(test)]
        if state.dense_dispatch {
            self.remaining -= 1;
            let root = work.dense_order[state.cursor].clone();
            state.cursor = (state.cursor + 1) % len;
            state.dispatch_roots_examined += 1;
            return Some(root);
        }

        let next = work
            .active
            .range(work.order[state.cursor]..)
            .next()
            .or_else(|| work.active.first_key_value());
        if let Some((&slot, root)) = next {
            let position = work.order.binary_search(&slot).expect("registered slot");
            let visited = if position >= state.cursor {
                position - state.cursor + 1
            } else {
                len - state.cursor + position + 1
            };
            if visited <= self.remaining {
                state.cursor = (position + 1) % len;
                self.remaining -= visited;
                #[cfg(test)]
                {
                    state.dispatch_roots_examined += 1;
                }
                return Some(root.clone());
            }
        }
        state.cursor = (state.cursor + self.remaining) % len;
        self.remaining = 0;
        None
    }
}
