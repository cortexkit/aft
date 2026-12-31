use super::ConfigTier;
use crate::config_resolve::{
    read_local_history_switch, ConfigMode, LocalHistorySwitch, SwitchValue,
};
use crate::harness::Harness;
use parking_lot::RwLock;
use std::{fmt, sync::Arc};

/// Daemon-managed effective settings. A registered project's slot may fall
/// back to the connection's user view while the project is unknown.
#[derive(Clone)]
pub struct ApprovedUser(Arc<Approved>);

enum Approved {
    User(RwLock<ApprovedUserSnapshot>),
    Project(
        RwLock<Option<(ConfigTier, Option<ProjectBashSettings>)>>,
        ApprovedUser,
    ),
}

#[derive(Clone)]
pub struct ProjectBashSettings {
    pub tier: ConfigTier,
    pub stamped: bool,
}

impl ProjectBashSettings {
    pub fn apply(&self, config: &mut crate::config::Config, harness: Option<&Harness>) {
        let project = crate::config_resolve::resolve_config_for_mode(
            std::slice::from_ref(&self.tier),
            harness,
            ConfigMode::Subc(None),
        );
        if project.errors.is_empty() {
            config.bash.project_env = project.config.bash.project_env;
            config.bash.project_filter_settings = project.config.bash.project_filter_settings;
            config.bash.project_settings_stamped = self.stamped;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserViewProvenance {
    /// False for standard settings substituted by AFT, not served by core.
    pub verified: bool,
    /// AFT's partial read left out the section containing the switch.
    pub backup_enabled_omitted: bool,
}

impl UserViewProvenance {
    pub const VERIFIED: Self = Self {
        verified: true,
        backup_enabled_omitted: false,
    };
}

#[derive(Clone)]
pub struct ApprovedUserSnapshot {
    pub tier: ConfigTier,
    pub revision: u64,
    pub provenance: UserViewProvenance,
}

impl ApprovedUserSnapshot {
    /// Continuity is gated by the approved user tier, never by a project's
    /// effective settings or AFT's own fallback for an unavailable user view.
    pub fn all_shell_roles_confined(&self) -> Option<bool> {
        use crate::config::SandboxMode;
        if !self.provenance.verified {
            return None;
        }
        let roles = crate::config_resolve::resolve_sandbox_for_all_harnesses(
            std::slice::from_ref(&self.tier),
            ConfigMode::Subc(None),
        )
        .ok()?;
        Some(roles.into_iter().all(|(_, sandbox)| {
            sandbox.profile.head != SandboxMode::Off && sandbox.profile.worker != SandboxMode::Off
        }))
    }

    pub fn local_history_switch(
        &self,
        harness: Option<&Harness>,
        mode: ConfigMode<'_>,
    ) -> LocalHistorySwitch {
        let mut switch = read_local_history_switch(&self.tier, harness, mode);
        if self.provenance.backup_enabled_omitted && switch.base != SwitchValue::Value(false) {
            switch.base = SwitchValue::Unusable;
        }
        switch
    }
}

impl ApprovedUser {
    pub fn new(tier: ConfigTier) -> Self {
        Self::new_with_provenance(tier, UserViewProvenance::VERIFIED)
    }

    pub fn new_with_provenance(tier: ConfigTier, provenance: UserViewProvenance) -> Self {
        Self(Arc::new(Approved::User(RwLock::new(
            ApprovedUserSnapshot {
                tier,
                revision: 0,
                provenance,
            },
        ))))
    }

    pub fn project(user: &Self) -> Self {
        Self(Arc::new(Approved::Project(RwLock::new(None), user.clone())))
    }

    pub fn replace(&self, tier: ConfigTier) {
        self.replace_with_provenance(tier, UserViewProvenance::VERIFIED);
    }

    pub fn replace_with_provenance(&self, tier: ConfigTier, provenance: UserViewProvenance) {
        match self.0.as_ref() {
            Approved::User(current) => {
                let mut current = current.write();
                let revision = current.revision + 1;
                *current = ApprovedUserSnapshot {
                    tier,
                    revision,
                    provenance,
                };
            }
            Approved::Project(current, _) => *current.write() = Some((tier, None)),
        }
    }

    pub fn replace_project(&self, tier: ConfigTier, bash: ProjectBashSettings) {
        if let Approved::Project(current, _) = self.0.as_ref() {
            *current.write() = Some((tier, Some(bash)));
        }
    }

    pub fn use_user_view(&self) {
        if let Approved::Project(current, _) = self.0.as_ref() {
            *current.write() = None;
        }
    }

    pub fn snapshot(&self) -> ConfigTier {
        self.snapshot_with_project_bash().0
    }

    /// Keep a view's approval provenance and project Bash values together.
    pub fn snapshot_with_project_bash(&self) -> (ConfigTier, Option<ProjectBashSettings>) {
        match self.0.as_ref() {
            Approved::User(user) => (user.read().tier.clone(), None),
            Approved::Project(tier, user) => tier
                .read()
                .clone()
                .unwrap_or_else(|| (user.snapshot(), None)),
        }
    }

    /// The approved user document, not a merged project view tagged as user.
    pub fn user_snapshot(&self) -> ConfigTier {
        self.user_snapshot_with_provenance().tier
    }

    /// Read the user document and its provenance together so a replacement
    /// cannot pair switch observations from one revision with another's trust.
    pub fn user_snapshot_with_provenance(&self) -> ApprovedUserSnapshot {
        match self.0.as_ref() {
            Approved::User(user) => user.read().clone(),
            Approved::Project(_, user) => user.user_snapshot_with_provenance(),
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
    fn backup_switch_snapshot_pairs_user_document_with_its_provenance() {
        let tier = |doc: &str| ConfigTier {
            tier: "user".into(),
            source: "synthetic settings".into(),
            doc: doc.into(),
        };
        let user = ApprovedUser::new(tier(r#"{"backup":{"enabled":false}}"#));
        let project = ApprovedUser::project(&user);
        project.replace(tier(r#"{"backup":{"enabled":true}}"#));
        let first = project.user_snapshot_with_provenance();
        assert_ne!(project.snapshot().doc, first.tier.doc);
        assert_eq!(project.user_snapshot().doc, first.tier.doc);
        assert!(first.provenance.verified);

        user.replace_with_provenance(
            tier("{}"),
            UserViewProvenance {
                verified: false,
                backup_enabled_omitted: true,
            },
        );
        let next = project.user_snapshot_with_provenance();
        assert!(next.revision > first.revision);
        assert!(!next.provenance.verified);
        let mode = ConfigMode::Subc(None);
        assert_eq!(
            first.local_history_switch(None, mode).base,
            SwitchValue::Value(false)
        );
        assert_eq!(
            next.local_history_switch(None, mode).base,
            SwitchValue::Unusable
        );
        user.replace(tier("{}"));
        let verified = project.user_snapshot_with_provenance();
        assert!(verified.provenance.verified);
        assert_eq!(
            verified.local_history_switch(None, mode).base,
            SwitchValue::Absent
        );
    }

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
