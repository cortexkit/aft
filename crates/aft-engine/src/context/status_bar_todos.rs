use super::{AppContext, StatusBarCountValues};

/// Last-known TODO count. Diagnostics are sampled separately, and `None`
/// means no scan has produced a count yet, not that there are zero TODOs.
#[derive(Debug, Clone, Default)]
pub(super) struct StatusBarTodos {
    pub(super) todos: Option<usize>,
    /// Changes only when `todos` changes; the status-count cache keys on it,
    /// so an unchanged count doesn't force a diagnostics recount.
    pub(super) generation: u64,
    /// Changes on every observation, even an unchanged one. A background
    /// sample commits only if this hasn't moved since it started.
    pub(super) observation: u64,
}

impl StatusBarTodos {
    /// The cache root or the files to count changed, so the old count no longer
    /// applies. Both counters still move forward: a sample taken before must
    /// not commit, and the count cache must not reuse the old values.
    pub(super) fn forget(&mut self) {
        self.todos = None;
        self.generation = self.generation.wrapping_add(1);
        self.observation = self.observation.wrapping_add(1);
    }
}

impl AppContext {
    /// A busy diagnostics manager does not invalidate independent TODO counts.
    pub(crate) fn status_bar_values_without_diagnostics(&self) -> StatusBarCountValues {
        let todos = self
            .status_bar_todos
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .todos;
        StatusBarCountValues {
            todos,
            diagnostics: Some("pending"),
            diagnostics_reason: Some("lsp_manager_busy"),
            ..Default::default()
        }
        .mask_disabled(&self.config().inspect)
    }

    /// `sandbox.read_deny` changed, and with it the files the bar counts.
    pub(super) fn forget_status_bar_counts(&self) {
        self.status_bar_todos
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget();
        *self
            .status_bar_cached
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
    }

    /// Which diagnostics' files the bar counts: those under `root` that the
    /// session may read.
    pub(super) fn status_bar_files(
        &self,
        root: &std::path::Path,
    ) -> impl Fn(&std::path::Path) -> bool {
        // The cache root is verbatim on Windows, while diagnostic keys are
        // normalized, so the prefix test needs a normalized copy of the root.
        let root = crate::path_identity::normalize_path(root);
        let denied = super::confinement::read_deny::ReadDeny::new(
            &self.config().sandbox.read_deny,
            &super::confinement::read_deny::home_folder(),
        );
        move |file| {
            file.starts_with(&root) && !denied.as_ref().is_some_and(|denied| denied.holds(file))
        }
    }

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
        let observation = self
            .status_bar_todos
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observation;
        self.store_status_bar_todos(sample(), Some(observation));
    }

    fn store_status_bar_todos(&self, todos: Option<usize>, sampled_at: Option<u64>) {
        let Some(todos) = todos else {
            return;
        };
        let mut cached = self
            .status_bar_todos
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sampled_at.is_some_and(|observation| observation != cached.observation) {
            return;
        }
        // A new observation supersedes an in-flight sample even if the
        // observed count hasn't changed.
        cached.observation = cached.observation.wrapping_add(1);
        if cached.todos != Some(todos) {
            cached.todos = Some(todos);
            cached.generation = cached.generation.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_count_keeps_the_cache_generation_but_rejects_older_samples() {
        let ctx = AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        ctx.update_status_bar_todos(Some(2));
        let before = ctx.status_bar_todos.read().unwrap().clone();

        // The same count again must not invalidate the status-count cache.
        ctx.refresh_background_status_bar_todos(|| {
            ctx.update_status_bar_todos(Some(2));
            Some(1)
        });

        let after = ctx.status_bar_todos.read().unwrap().clone();
        assert_eq!(after.todos, Some(2), "the older sample must be rejected");
        assert_eq!(after.generation, before.generation);
        assert_ne!(after.observation, before.observation);
    }
}
