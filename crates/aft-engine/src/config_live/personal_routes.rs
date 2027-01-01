use super::{hold_project_loosening, tier_for, AppContext, Arc, Config, Ordering};
use crate::config_resolve::{personal_settings, resolve_config_for_mode, ConfigMode};
use aft_base::harness::Harness;

pub(super) struct Snapshot {
    revision: u64,
    project: Arc<Config>,
    config: Arc<Config>,
}

/// A tool and its catalogue see the same app view of the last accepted
/// settings, without changing the project's indexes or language servers.
pub fn personal_route_config(ctx: &AppContext, harness: &Harness) -> Arc<Config> {
    let state = ctx.config_live();
    let project = ctx.config_unpinned();
    let key = harness.wire_label();
    let revision = state.personal_config_revision.load(Ordering::Acquire);
    let mut snapshots = state.personal_configs.lock();
    let previous = snapshots.get(&key);
    if let Some(snapshot) =
        previous.filter(|s| s.revision == revision && Arc::ptr_eq(&s.project, &project))
    {
        return snapshot.config.clone();
    }
    let Some(sources) = state.sources() else {
        return project;
    };
    let tiers: Vec<_> = [&sources.user, &sources.project]
        .into_iter()
        .filter_map(tier_for)
        .collect();
    let connection = ctx.app().subc_connection_file();
    let mode = ConfigMode::Subc(connection.as_deref());
    personal_settings::log_shared_overrides(&tiers, harness);
    let resolved = resolve_config_for_mode(&tiers, Some(harness), mode);
    let mut chat = if resolved.errors.is_empty() {
        let mut chat = resolved.config;
        let formatting_user = sources
            .approved_user
            .as_ref()
            .map(|settings| {
                let (tier, bash) = settings.snapshot_with_project_bash();
                if sources.user.text.as_ref() == Some(&tier.doc) {
                    if let Some(bash) = bash {
                        bash.apply(&mut chat, Some(harness));
                    }
                    settings.restore_head_profile_source(&mut chat, Some(harness));
                }
                settings.user_snapshot()
            })
            .or_else(|| tier_for(&sources.user));
        chat.user_formatting =
            crate::config::UserFormatting::resolve(formatting_user.as_ref(), Some(harness), mode);
        chat
    } else if let Some(snapshot) = previous {
        snapshot.config.as_ref().clone()
    } else {
        return project;
    };
    chat.harness = Some(harness.clone());
    if state.project_hold_active.load(Ordering::Acquire) {
        hold_project_loosening(&mut chat, &project);
    }
    let config = Arc::new(personal_settings::apply_chat_settings(&project, chat));
    snapshots.insert(
        key,
        Snapshot {
            revision,
            project,
            config: config.clone(),
        },
    );
    config
}
