use super::AppContext;

/// Last-known TODO count. Diagnostics are sampled separately, and `None`
/// means no scan has produced a count yet, not that there are zero TODOs.
#[derive(Debug, Clone, Default)]
pub(super) struct StatusBarTodos {
    pub(super) todos: Option<usize>,
    pub(super) generation: u64,
}

impl AppContext {
    /// Publish the verified count computed by inspect. `None` preserves the
    /// last known count when there is no verified aggregate.
    pub fn update_status_bar_todos(&self, todos: Option<usize>) {
        self.store_status_bar_todos(todos, None);
    }

    pub(crate) fn refresh_background_status_bar_todos(
        &self,
        sample: impl FnOnce() -> Option<usize>,
    ) {
        // Only the background path rereads the shared aggregate cache. A
        // request can publish its own verified count between that read and
        // the drain's write, so don't let the drain replace that observation.
        let generation = self
            .status_bar_todos
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        self.store_status_bar_todos(sample(), Some(generation));
    }

    fn store_status_bar_todos(&self, todos: Option<usize>, sampled_at: Option<u64>) {
        let Some(todos) = todos else {
            return;
        };
        let mut cached = self
            .status_bar_todos
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sampled_at.is_some_and(|generation| generation != cached.generation) {
            return;
        }
        cached.todos = Some(todos);
        // A new observation supersedes an in-flight sample even if the
        // observed count hasn't changed.
        cached.generation = cached.generation.wrapping_add(1);
    }
}
