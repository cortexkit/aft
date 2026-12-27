use super::ConfigTier;
use parking_lot::RwLock;
use std::{fmt, sync::Arc};

/// Daemon-managed effective settings. A registered project's slot may fall
/// back to the connection's user view while the project is unknown.
#[derive(Clone)]
pub struct ApprovedUser(Arc<Approved>);

enum Approved {
    User(RwLock<ConfigTier>),
    Project(RwLock<Option<ConfigTier>>, ApprovedUser),
}

impl ApprovedUser {
    pub fn new(tier: ConfigTier) -> Self {
        Self(Arc::new(Approved::User(RwLock::new(tier))))
    }

    pub fn project(user: &Self) -> Self {
        Self(Arc::new(Approved::Project(RwLock::new(None), user.clone())))
    }

    pub fn replace(&self, tier: ConfigTier) {
        match self.0.as_ref() {
            Approved::User(current) => *current.write() = tier,
            Approved::Project(current, _) => *current.write() = Some(tier),
        }
    }

    pub fn use_user_view(&self) {
        if let Approved::Project(current, _) = self.0.as_ref() {
            *current.write() = None;
        }
    }

    pub fn snapshot(&self) -> ConfigTier {
        match self.0.as_ref() {
            Approved::User(tier) => tier.read().clone(),
            Approved::Project(tier, user) => tier.read().clone().unwrap_or_else(|| user.snapshot()),
        }
    }

    /// The approved user document, not a merged project view tagged as user.
    pub fn user_snapshot(&self) -> ConfigTier {
        match self.0.as_ref() {
            Approved::User(tier) => tier.read().clone(),
            Approved::Project(_, user) => user.user_snapshot(),
        }
    }

    pub fn user_lsp_limits(&self) -> (Option<usize>, Option<usize>) {
        use crate::config_resolve::{resolve_config_for_mode, ConfigMode};
        let config =
            resolve_config_for_mode(&[self.user_snapshot()], None, ConfigMode::Subc(None)).config;
        (
            config.lsp_user_max_servers,
            config.lsp_user_worker_rust_analyzers,
        )
    }

    /// The effective project view is resolved as a user tier, so restore the
    /// origin of Off before a service head uses it to opt out of its default.
    pub fn restore_head_profile_source(
        &self,
        config: &mut crate::config::Config,
        harness: Option<&crate::harness::Harness>,
    ) {
        use crate::config::SandboxMode;
        if matches!(self.0.as_ref(), Approved::Project(..))
            && config.sandbox.profile_explicit.head
            && config.sandbox.profile.head == SandboxMode::Off
        {
            let user = crate::config_resolve::resolve_config_for_maintenance(
                &[self.user_snapshot()],
                harness,
            );
            let sandbox = user.config.sandbox;
            config.sandbox.profile_explicit.head_off_from_project =
                !sandbox.profile_explicit.head || sandbox.profile.head != SandboxMode::Off;
        }
    }

    pub fn uses(&self, changed: &Self) -> bool {
        Arc::ptr_eq(&self.0, &changed.0)
            || matches!(self.0.as_ref(), Approved::Project(tier, user)
                if tier.read().is_none() && user.uses(changed))
    }

    pub fn uses_user(&self, changed: &Self) -> bool {
        match self.0.as_ref() {
            Approved::User(_) => Arc::ptr_eq(&self.0, &changed.0),
            Approved::Project(_, user) => user.uses_user(changed),
        }
    }
}

impl fmt::Debug for ApprovedUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApprovedUser(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approved_vault_reference_keeps_user_lsp_limits() {
        let approved = ApprovedUser::new(ConfigTier {
            tier: "user".into(),
            source: "approved settings".into(),
            doc: serde_json::json!({
                "semantic": {"api_key": "{vault:embed}"},
                "lsp": {"max_servers": 12, "worker_rust_analyzers": 4},
            })
            .to_string(),
        });
        assert_eq!(approved.user_lsp_limits(), (Some(12), Some(4)));
    }
}
