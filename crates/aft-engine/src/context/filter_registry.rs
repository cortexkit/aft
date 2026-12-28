use std::sync::Arc;

use aft_base::config::ProjectFilters;
use aft_base::harness::Harness;
use aft_base::project_permission::ProjectLookup;

use super::{compress, AppContext};

impl AppContext {
    /// Read-only snapshot of the TOML filter registry, loaded on demand.
    pub fn filter_registry(&self) -> Arc<compress::toml_filter::FilterRegistry> {
        self.request_filter_registry_load(false);
        self.filter_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The Bash watchdog uses this handle without retaining the context.
    pub fn shared_filter_registry(&self) -> compress::SharedFilterRegistry {
        drop(self.filter_registry());
        self.filter_registry.clone()
    }

    pub fn reset_filter_registry(&self) {
        self.request_filter_registry_load(true);
        drop(self.filter_registry.read());
    }

    pub fn project_env_permission(&self) -> Arc<ProjectLookup> {
        self.request_filter_registry_load(false);
        self.filter_registry
            .project_lookup()
            .unwrap_or_else(|| Arc::new(ProjectLookup::Standalone))
    }

    fn request_filter_registry_load(&self, eager: bool) {
        let config = self.config_unpinned();
        let Some(generation) = self
            .filter_registry
            .generation_needing_paths(eager)
            .or_else(|| {
                self.filter_registry
                    .generation_after_trust_change(config.storage_dir.as_deref()?)
            })
        else {
            return;
        };
        let mut paths = compress::FilterRegistryPaths {
            // Configure publishes the new harness before updating its runtime mirror.
            harness: config
                .harness
                .clone()
                .or_else(|| self.harness_opt())
                .unwrap_or(Harness::Opencode),
            storage_dir: config.storage_dir.clone(),
            project_root: config.project_root.clone(),
            project_filters: config.bash.project_filters,
            project_trust: None,
        };
        let Some((connection, root, storage)) = paths
            .project_root
            .clone()
            .zip(paths.storage_dir.clone())
            .and_then(|(root, storage)| {
                Some((self.project_permission_connection()?, root, storage))
            })
        else {
            self.filter_registry.reset(paths, Some(generation));
            return;
        };
        if paths.project_filters == ProjectFilters::TrustedOnly {
            paths.project_trust = Some(false);
        }
        let stamp = compress::trust::ChangeStamp::read(&storage);
        let registry = self.filter_registry.clone();
        let Some(generation) =
            registry.reset_for_project(paths.clone(), Some(generation), Some(stamp))
        else {
            return;
        };
        // Until the registry answers, the same root can use built-in and user filters.
        std::thread::spawn(move || {
            let project =
                aft_edit::agent_data::permission_projects::lookup(Some(connection), &root);
            let trusted = paths.project_filters == ProjectFilters::TrustedOnly
                && compress::trust::is_project_trusted_for(Some(&storage), &root, &project);
            registry.finish_project_lookup(generation, paths, project, trusted);
            if trusted {
                crate::engram_catalog::refresh_catalog(&storage);
            }
        });
    }
}
