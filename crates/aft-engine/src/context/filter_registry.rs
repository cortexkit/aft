use std::path::PathBuf;
use std::sync::{atomic::Ordering, Arc};

use aft_base::config::ProjectFilters;
use aft_base::harness::Harness;
use aft_base::project_permission::ProjectLookup;

use super::{compress, AppContext, Config};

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

    #[cfg(test)]
    pub fn filter_registry_rebuild_count_for_test(&self) -> u64 {
        self.filter_registry.rebuild_count_for_test()
    }

    /// Whether the compiled filter registry is resident.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn filter_registry_loaded(&self) -> bool {
        self.filter_registry.is_loaded()
    }

    /// Remove an idle root's compiled filters. A foreground read or the next
    /// background Bash spawn repopulates the cache. Immutable compiled builtin
    /// regexes remain shared by the process.
    pub(crate) fn take_filter_registry(&self) -> Arc<compress::toml_filter::FilterRegistry> {
        let registry = self.filter_registry.release();
        self.filter_registry_released.store(true, Ordering::Release);
        registry
    }

    pub(super) fn stage_filter_registry_for_config(
        &self,
        old: &Config,
        new: &Config,
        root_changed: bool,
    ) -> bool {
        if !root_changed
            && old.storage_dir == new.storage_dir
            && old.bash.project_filters == new.bash.project_filters
            && old.bash.filters == new.bash.filters
            && old.bash.project_filter_settings == new.bash.project_filter_settings
            && old.bash.project_settings_stamped == new.bash.project_settings_stamped
        {
            return false;
        }
        // Invalidate the old project's filters before publishing the new
        // config. The trust lookup runs after releasing the config lock.
        let mut paths = self.filter_registry_paths(new);
        paths.project_trust = Some(false);
        paths.settings.project_legacy_trust = Some(false);
        let _ = self
            .filter_registry
            .reset_for_project(paths, None, Some(Default::default()));
        true
    }

    pub fn project_env_permission(&self) -> Arc<ProjectLookup> {
        self.request_filter_registry_load(false);
        self.filter_registry
            .project_lookup()
            .unwrap_or_else(|| Arc::new(ProjectLookup::Standalone))
    }

    pub fn project_bash_settings_approved(&self, config: &Config) -> bool {
        config.bash.project_settings_stamped && self.project_settings_protected() == Some(true)
    }

    pub fn project_settings_protected(&self) -> Option<bool> {
        self.app()
            .settings_approval()
            .and_then(|approval| approval.project_settings_protected())
    }

    pub(super) fn request_filter_registry_load(&self, eager: bool) {
        let config = self.config_unpinned();
        let registry = &self.filter_registry;
        let storage = config.storage_dir.as_deref();
        let approved = self.project_bash_settings_approved(&config);
        let reload = registry
            .generation_needing_paths(eager)
            .or_else(|| registry.generation_after_approval_change(approved))
            .or_else(|| registry.generation_after_trust_change(storage?));
        if let Some(generation) = reload {
            let mut paths = self.filter_registry_paths(&config);
            paths.settings.project_approved = approved;
            let Some(lookup) = self.filter_project_lookup(&paths) else {
                registry.reset_for_local_paths(paths, generation);
                return;
            };
            let stamp = compress::trust::ChangeStamp::read(&lookup.storage);
            let paths = untrusted_until_answered(paths);
            if let Some(generation) =
                registry.reset_for_project(paths.clone(), Some(generation), Some(stamp))
            {
                lookup.start(registry.clone(), generation, paths);
            }
        } else if let Some(generation) =
            storage.and_then(|storage| registry.retry_failed_lookup(storage))
        {
            let mut paths = self.filter_registry_paths(&config);
            paths.settings.project_approved = approved;
            if let Some(lookup) = self.filter_project_lookup(&paths) {
                let paths = untrusted_until_answered(paths);
                lookup.start(registry.clone(), generation, paths);
            }
        }
    }

    fn filter_project_lookup(
        &self,
        paths: &compress::FilterRegistryPaths,
    ) -> Option<FilterProjectLookup> {
        Some(FilterProjectLookup {
            root: paths.project_root.clone()?,
            storage: paths.storage_dir.clone()?,
            connection: self.project_permission_connection()?,
        })
    }

    fn filter_registry_paths(&self, config: &Config) -> compress::FilterRegistryPaths {
        // Configure publishes the new harness before updating its runtime mirror.
        let harness = config
            .harness
            .clone()
            .or_else(|| self.harness_opt())
            .unwrap_or(Harness::Opencode);
        compress::FilterRegistryPaths {
            settings: compress::FilterSettings {
                user_file: aft_base::subc_config::cortexkit_user_config_path(),
                user: config.bash.filters.clone(),
                project: config.bash.project_filter_settings.clone(),
                staged_storage: config
                    .storage_dir
                    .as_ref()
                    .map(|storage| storage.join(harness.storage_segment())),
                ..Default::default()
            },
            harness,
            storage_dir: config.storage_dir.clone(),
            project_root: config.project_root.clone(),
            project_filters: config.bash.project_filters,
            project_trust: None,
        }
    }
}

/// Until the lookup answers, a root uses only built-in and user filters.
fn untrusted_until_answered(
    mut paths: compress::FilterRegistryPaths,
) -> compress::FilterRegistryPaths {
    if paths.project_filters == ProjectFilters::TrustedOnly {
        paths.project_trust = Some(false);
        paths.settings.project_legacy_trust = Some(false);
    }
    paths
}

/// What is needed to ask which registered project a root belongs to.
struct FilterProjectLookup {
    root: PathBuf,
    storage: PathBuf,
    connection: PathBuf,
}

impl FilterProjectLookup {
    fn start(
        self,
        registry: compress::SharedFilterRegistry,
        generation: u64,
        paths: compress::FilterRegistryPaths,
    ) {
        std::thread::spawn(move || {
            let project = aft_edit::agent_data::permission_projects::lookup(
                Some(self.connection),
                &self.root,
            );
            let trusted = paths.project_filters == ProjectFilters::TrustedOnly
                && compress::trust::is_project_trusted_for(
                    Some(&self.storage),
                    &self.root,
                    &project,
                );
            let settings_trusted = !paths.settings.project.is_empty()
                && compress::trust::is_project_env_trusted_for(
                    &self.storage,
                    &self.root,
                    paths.settings.staged_storage.as_deref(),
                    &project,
                );
            registry.finish_project_lookup(generation, paths, project, trusted, settings_trusted);
            if trusted {
                crate::engram_catalog::refresh_catalog(&self.storage);
            }
        });
    }
}
