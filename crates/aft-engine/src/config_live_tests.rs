use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::config::{Config, OutsideProject, ProjectFilters};
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;

struct OutsideProjectFiles {
    dir: tempfile::TempDir,
    ctx: AppContext,
    user: PathBuf,
    project: PathBuf,
}

impl OutsideProjectFiles {
    fn new(initial: OutsideProject) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.jsonc");
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let project = root.join("aft.jsonc");
        let user_doc = Self::doc(initial);
        std::fs::write(&user, &user_doc).unwrap();
        std::fs::write(&project, "{}").unwrap();
        let mut config = crate::config_resolve::resolve_config(&[approved_tier(
            json!({"file_access": {"outside_project": initial}}),
        )])
        .config;
        config.project_root = Some(root);
        config.storage_dir = Some(dir.path().join("store"));
        let sources = ConfigSources {
            prepared_bind_snapshot_id: None,
            approved_user: None,
            user: TierSource {
                tier: "user",
                path: Some(user.clone()),
                text: Some(user_doc),
                from_file: true,
            },
            project: TierSource {
                tier: "project",
                path: Some(project.clone()),
                text: Some("{}".into()),
                from_file: true,
            },
            connected: config.clone(),
            owns_user_watch: false,
        };
        let ctx = AppContext::new(Box::new(crate::language::StubProvider), config);
        *ctx.config_live().sources.lock() = Some(sources);
        Self {
            dir,
            ctx,
            user,
            project,
        }
    }

    fn doc(value: OutsideProject) -> String {
        json!({"file_access": {"outside_project": value}}).to_string()
    }

    fn write_user(&self, value: OutsideProject) {
        std::fs::write(&self.user, Self::doc(value)).unwrap();
    }
}

#[test]
fn outside_project_reload_holds_all_concurrent_project_loosenings() {
    for (before, after) in [
        (OutsideProject::Ask, OutsideProject::Allow),
        (OutsideProject::Refuse, OutsideProject::Ask),
        (OutsideProject::Refuse, OutsideProject::Allow),
    ] {
        for delete in [false, true] {
            let f = OutsideProjectFiles::new(before);
            f.write_user(after);
            if delete {
                std::fs::remove_file(&f.project).unwrap();
            } else {
                std::fs::write(&f.project, r#"{"format_on_edit":true}"#).unwrap();
            }
            let outcome = reload_config_now(&f.ctx);
            assert!(
                matches!(&outcome, ReloadOutcome::Reloaded { held, .. } if held == &["file_access.outside_project"]),
                "{before:?} -> {after:?}, deleted={delete}: {outcome:?}"
            );
            assert_eq!(f.ctx.config().file_access.outside_project, before);

            std::fs::write(&f.project, "{}").unwrap();
            let outcome = reload_config_now(&f.ctx);
            assert!(
                matches!(&outcome, ReloadOutcome::Reloaded { applied, held, .. } if applied.contains(&"file_access.outside_project") && held.is_empty()),
                "{outcome:?}"
            );
            assert_eq!(f.ctx.config().file_access.outside_project, after);
        }
    }
}

#[test]
fn project_filters_change_the_next_compression_after_reload_or_configure() {
    use crate::harness::Harness;
    use aft_compress::compress::{
        compress, compress_with_registry_exit_code, project_filter_dir, user_filter_dir,
    };

    const PROJECT_COMMAND: &str = "project-filter-fixture";
    const USER_COMMAND: &str = "user-filter-fixture";
    const RAW: &str = "fixture chatter\nkeep this line\n";
    let doc = |policy| json!({"bash": {"compress": true, "project_filters": policy}});
    let resolve =
        |policy| crate::config_resolve::resolve_config(&[approved_tier(doc(policy))]).config;

    for subc in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.jsonc");
        let root = dir.path().join("project");
        let storage = dir.path().join("store");
        for (command, filters) in [
            (PROJECT_COMMAND, project_filter_dir(&root)),
            (USER_COMMAND, user_filter_dir(&storage, Harness::Pi)),
        ] {
            std::fs::create_dir_all(&filters).unwrap();
            std::fs::write(
                filters.join("fixture.toml"),
                format!("[filter]\nmatches = [\"{command}\"]\n[strip]\npatterns = ['^fixture chatter$']\n"),
            )
            .unwrap();
        }
        let mut initial = resolve(ProjectFilters::Always);
        initial.harness = Some(Harness::Pi);
        initial.project_root = Some(root.clone());
        initial.storage_dir = Some(storage.clone());
        let ctx = AppContext::new(Box::new(crate::language::StubProvider), initial.clone());
        if subc {
            let user_doc = doc(ProjectFilters::Always).to_string();
            std::fs::write(&user, &user_doc).unwrap();
            *ctx.config_live().sources.lock() = Some(ConfigSources {
                prepared_bind_snapshot_id: None,
                approved_user: None,
                user: TierSource {
                    tier: "user",
                    path: Some(user.clone()),
                    text: Some(user_doc),
                    from_file: true,
                },
                project: TierSource {
                    tier: "project",
                    path: None,
                    text: None,
                    from_file: false,
                },
                connected: initial,
                owns_user_watch: false,
            });
        }

        let foreground = || {
            compress(
                PROJECT_COMMAND,
                RAW.into(),
                ctx.config().experimental_bash_compress,
                &ctx.filter_registry(),
            )
            .text
        };
        // The watchdog captures the shared handle once; it never asks the
        // context to load filters when it compresses a completion.
        let shared = ctx.shared_filter_registry();
        let enabled = ctx.bash_compress_flag();
        let watchdog = move |command| {
            assert!(enabled.load(std::sync::atomic::Ordering::Relaxed));
            compress_with_registry_exit_code(command, RAW, Some(0), &shared.read().unwrap()).text
        };
        assert!(!watchdog(PROJECT_COMMAND).contains("fixture chatter"));
        for policy in [ProjectFilters::TrustedOnly, ProjectFilters::Always] {
            let rebuilds = ctx.filter_registry_rebuild_count_for_test();
            if subc {
                std::fs::write(&user, doc(policy).to_string()).unwrap();
                let outcome = reload_config_now(&ctx);
                assert!(
                    matches!(&outcome, ReloadOutcome::Reloaded { applied, .. }
                    if applied == &["bash.project_filters"]),
                    "{outcome:?}"
                );
            } else {
                let _pin = ctx.pin_config();
                let mut next = (*ctx.config()).clone();
                next.bash.project_filters = resolve(policy).bash.project_filters;
                // Plugin configure publishes on a pinned request before
                // it enqueues deferred maintenance.
                ctx.set_config(next);
            }
            let published = ctx.config();
            assert_eq!(published.bash.project_filters, policy);
            assert_eq!(published.project_root.as_deref(), Some(root.as_path()));
            assert!(!aft_compress::compress::trust::is_project_trusted(
                published.storage_dir.as_deref(),
                &root
            ));
            assert_eq!(ctx.filter_registry_rebuild_count_for_test(), rebuilds);
            assert!(!ctx.filter_registry_loaded());

            // Read the captured handle first, with no foreground or
            // maintenance call to warm the registry for the watchdog.
            let expected_chatter = policy == ProjectFilters::TrustedOnly;
            for output in [watchdog(PROJECT_COMMAND), foreground()] {
                assert!(output.contains("keep this line"), "{output:?}");
                assert_eq!(
                    output.contains("fixture chatter"),
                    expected_chatter,
                    "{output:?}"
                );
            }
            assert!(!watchdog(USER_COMMAND).contains("fixture chatter"));
            assert_eq!(ctx.filter_registry_rebuild_count_for_test(), rebuilds + 1);
        }
    }
}

#[test]
fn outside_project_user_file_edit_changes_the_next_request() {
    use crate::access_policy::{ask_route_guard, AskRoute, ACCESS_ASK_REQUIRED};

    let f = OutsideProjectFiles::new(OutsideProject::Ask);
    let target = f.dir.path().join("outside.txt");
    std::fs::write(&target, "outside the project").unwrap();
    let _route = ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }));
    let read = |id| {
        let _pin = f.ctx.pin_config();
        f.ctx.validate_read_path(id, "session", &target)
    };
    assert_eq!(read("ask").unwrap_err().data["code"], ACCESS_ASK_REQUIRED);
    for (setting, code) in [
        (OutsideProject::Allow, None),
        (OutsideProject::Refuse, Some("path_outside_root")),
    ] {
        f.write_user(setting);
        let outcome = reload_config_now(&f.ctx);
        assert!(
            matches!(&outcome, ReloadOutcome::Reloaded { applied, held, .. } if applied == &["file_access.outside_project"] && held.is_empty()),
            "{outcome:?}"
        );
        let result = read("after-reload");
        match code {
            Some(code) => assert_eq!(result.unwrap_err().data["code"], code),
            None => assert!(result.is_ok(), "{result:?}"),
        }
        assert_eq!(
            f.ctx.build_status_snapshot()["features"]["file_access"]["outside_project"],
            json!(setting)
        );
    }
}

fn approved_tier(doc: serde_json::Value) -> ConfigTier {
    ConfigTier {
        tier: "user".into(),
        source: "approved settings".into(),
        doc: doc.to_string(),
    }
}

#[test]
fn local_history_daemon_commit_pins_host_and_base_generation_separately() {
    use crate::backup::boundary::with_history_admission;
    use crate::context::App;
    use crate::error::AftError;
    use crate::harness::Harness::{Opencode, Pi};
    use crate::subc_config::{ApprovedUser, UserViewProvenance};

    let root = tempfile::tempdir().unwrap();
    let app = App::default_shared();
    let user = ApprovedUser::new(approved_tier(json!({})));
    let project = ApprovedUser::project(&user);
    project.replace(approved_tier(
        json!({"backup":{"enabled":true,"max_file_size":0}}),
    ));
    let ctx = stack_context(app.clone(), root.path(), &project);
    let process = AppContext::from_app(app, ctx.config_unpinned().as_ref().clone());
    commit_daemon_history(&process, &user, false).unwrap();
    stage_configure_sources(ctx.config_live().sources().unwrap());
    finish_configure(&ctx, true);
    let initial = ctx.admit_local_history(Some(&Opencode));
    assert!(initial.require_generation().unwrap().is_initial());
    assert!(!ctx.storage_dir().join(".history-boundary.lock").exists());

    let publish = |doc| {
        replace_daemon_history(
            &process,
            &user,
            approved_tier(doc),
            UserViewProvenance::VERIFIED,
            false,
        )
        .unwrap()
    };
    with_history_admission(initial, || {
        publish(json!({"harnesses":{"pi":{"backup":{"enabled":false}}}}));
        assert_eq!(
            ctx.admit_local_history(Some(&Opencode))
                .require_generation()
                .unwrap(),
            initial.generation()
        );
    });
    let off = |host| {
        assert!(matches!(
            ctx.admit_local_history(Some(&host)).require_named(),
            Err(AftError::BackupsDisabled)
        ))
    };
    off(Pi);
    assert!(!ctx.storage_dir().join("history-boundary.json").exists());

    publish(json!({"backup":{"enabled":false}, "harnesses":{"pi":{"backup":{"enabled":false}}}}));
    off(Opencode);
    off(Pi);
    assert!(ctx.build_status_snapshot()["checkpoints_total"].is_null());
    publish(json!({"harnesses":{"pi":{"backup":{"enabled":false}}}}));
    off(Pi);
    let now = ctx
        .admit_local_history(Some(&Opencode))
        .require_generation()
        .unwrap();
    assert_ne!(now, initial.generation());

    publish(json!({}));
    assert_eq!(
        ctx.admit_local_history(Some(&Pi))
            .require_generation()
            .unwrap(),
        now
    );
    publish(json!({"harnesses":{"pi":{"backup":{"enabled":5}}}}));
    off(Pi);
    assert_eq!(
        ctx.admit_local_history(Some(&Opencode))
            .require_generation()
            .unwrap(),
        now
    );
}

#[test]
fn local_history_daemon_retry_finishes_enable_before_next_operation() {
    use crate::error::AftError;
    use crate::harness::Harness::Pi;
    use crate::subc_config::{ApprovedUser, UserViewProvenance};

    let fixture = OutsideProjectFiles::new(OutsideProject::Ask);
    let ctx = &fixture.ctx;
    let user = ApprovedUser::new(approved_tier(json!({"backup":{"enabled":false}})));
    commit_daemon_history(ctx, &user, false).unwrap();
    let path = ctx.storage_dir().join("history-boundary.json");
    let saved = path.with_extension("saved");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(
        ctx.admit_local_history(Some(&Pi)).require_named(),
        Err(AftError::BackupsDisabled)
    ));
    assert!(replace_daemon_history(
        ctx,
        &user,
        approved_tier(json!({})),
        UserViewProvenance::VERIFIED,
        false
    )
    .is_err());
    assert!(matches!(
        ctx.admit_local_history(Some(&Pi)).require_named(),
        Err(AftError::UndoHistoryUnavailable)
    ));
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();
    assert!(!ctx
        .admit_local_history(Some(&Pi))
        .require_generation()
        .unwrap()
        .is_initial());
}

#[test]
fn local_history_losing_reload_cannot_fence_a_newer_bind() {
    let fixture = OutsideProjectFiles::new(OutsideProject::Ask);
    let ctx = &fixture.ctx;
    reload_file_history(ctx, Some(fixture.user.clone()));
    let current = ctx.config_unpinned();
    let before = ctx.admit_local_history(None).require_generation().unwrap();
    let mut user = ctx.config_live().sources().unwrap().user;
    user.text = Some(r#"{"backup":{"enabled":false}}"#.into());
    let observed = local_history::HistoryReload::read(
        &TierRead::Use(user),
        None,
        current.harness.as_ref(),
        ConfigMode::Standalone,
        ctx.config_live()
            .bind_config_revision
            .load(Ordering::Acquire),
    );
    let mut next = current.as_ref().clone();
    next.format_on_edit = !next.format_on_edit;
    ctx.set_config(next);
    let _reload = ctx.config_live().reload_lock.lock();
    observed.keep_off(ctx, &ctx.config_unpinned(), false);
    assert_eq!(
        ctx.admit_local_history(None).require_generation().unwrap(),
        before
    );
    assert!(!ctx.storage_dir().join("history-boundary.json").exists());
}

#[test]
fn local_history_failed_reload_applies_only_off() {
    for (bad_setting, reason_fragment) in [
        (json!({"backup":{"max_depth":0}}), "positive"),
        (json!({"inspect":false}), "invalid setting"),
    ] {
        let fixture = OutsideProjectFiles::new(OutsideProject::Ask);
        let original = fixture.ctx.config_unpinned();
        let mut candidate = bad_setting;
        candidate["backup"]["enabled"] = json!(false);
        candidate["format_on_edit"] = json!(!original.format_on_edit);
        std::fs::write(&fixture.user, candidate.to_string()).unwrap();
        let outcome = reload_config_now(&fixture.ctx);
        assert!(
            matches!(&outcome, ReloadOutcome::Kept { reason } if reason.contains(reason_fragment)),
            "{outcome:?}"
        );
        let off = fixture.ctx.config_unpinned();
        assert_eq!(off.backup.enabled, Some(false));
        assert_eq!(off.backup.max_depth, original.backup.max_depth);
        assert_eq!(off.format_on_edit, original.format_on_edit);

        candidate["backup"]["enabled"] = json!(true);
        std::fs::write(&fixture.user, candidate.to_string()).unwrap();
        assert!(matches!(
            reload_config_now(&fixture.ctx),
            ReloadOutcome::Kept { .. }
        ));
        assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(false));

        std::fs::write(
            &fixture.user,
            r#"{"backup":{"enabled":true,"max_depth":3}}"#,
        )
        .unwrap();
        let outcome = reload_config_now(&fixture.ctx);
        assert!(
            matches!(outcome, ReloadOutcome::Reloaded { applied, deferred, .. }
            if applied.contains(&"backup.enabled") && deferred.contains(&"backup.max_depth"))
        );
        assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(true));
        assert_eq!(
            fixture.ctx.config_unpinned().backup.max_depth,
            original.backup.max_depth
        );
        assert!(matches!(
            reload_config_now(&fixture.ctx),
            ReloadOutcome::Unchanged
        ));
    }
}

#[test]
fn local_history_reload_uses_approved_user_even_when_project_view_is_unchanged() {
    use crate::subc_config::{ApprovedUser, UserViewProvenance};

    let temp = tempfile::tempdir().unwrap();
    let user = ApprovedUser::new(approved_tier(json!({"backup": {"enabled": true}})));
    let project = ApprovedUser::project(&user);
    project.replace(approved_tier(
        json!({"backup": {"enabled": true, "max_file_size": 0}}),
    ));
    let ctx = stack_context(crate::context::App::default_shared(), temp.path(), &project);
    user.replace(approved_tier(json!({"backup": {"enabled": false}})));
    let outcome = reload_daemon_settings(&ctx, &user);
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { applied, .. } if applied == ["backup.enabled"])
    );
    assert_eq!(ctx.config_unpinned().backup.enabled, Some(false));
    assert_eq!(ctx.config_unpinned().backup.max_file_size, Some(0));

    user.replace_with_provenance(
        approved_tier(json!({})),
        UserViewProvenance {
            verified: false,
            backup_enabled_omitted: false,
        },
    );
    assert!(matches!(
        reload_daemon_settings(&ctx, &user),
        ReloadOutcome::Unchanged
    ));
    assert_eq!(ctx.config_unpinned().backup.enabled, Some(false));

    user.replace(approved_tier(json!({})));
    let outcome = reload_daemon_settings(&ctx, &user);
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { applied, .. } if applied == ["backup.enabled"])
    );
    assert_eq!(ctx.config_unpinned().backup.enabled, Some(true));
    assert_eq!(ctx.config_unpinned().backup.max_file_size, Some(0));

    ctx.update_config(|config| config.harness = Some(crate::harness::Harness::Pi));
    let before = ctx.config_unpinned();
    user.replace(approved_tier(json!({"harnesses": {"pi": {
        "backup": {"enabled": false}, "inspect": false, "sandbox": {"profile": {"head": "strict"}}
    }}})));
    project.replace(approved_tier(
        json!({"format_on_edit": !before.format_on_edit}),
    ));
    let outcome = reload_daemon_settings(&ctx, &user);
    assert!(
        matches!(outcome, ReloadOutcome::Kept { reason } if reason.contains("invalid_security_config:harnesses.pi"))
    );
    let after = ctx.config_unpinned();
    assert_eq!(after.backup.enabled, Some(false));
    assert_eq!(after.backup.max_file_size, Some(0));
    assert_eq!(after.format_on_edit, before.format_on_edit);
}

#[test]
fn local_history_reload_keeps_off_after_user_file_deletion() {
    let fixture = OutsideProjectFiles::new(OutsideProject::Ask);
    std::fs::write(&fixture.user, r#"{"backup":{"enabled":false}}"#).unwrap();
    let outcome = reload_config_now(&fixture.ctx);
    assert!(
        matches!(outcome, ReloadOutcome::Reloaded { applied, .. } if applied.contains(&"backup.enabled"))
    );
    assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(false));

    std::fs::remove_file(&fixture.user).unwrap();
    let outcome = reload_config_now(&fixture.ctx);
    assert!(matches!(outcome, ReloadOutcome::Kept { reason } if reason.contains("was deleted")));
    assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(false));
}

#[test]
fn local_history_reload_of_pi_block_does_not_weaken_hardening_or_enable_on_discard() {
    let fixture = OutsideProjectFiles::new(OutsideProject::Ask);
    fixture
        .ctx
        .update_config(|config| config.harness = Some(crate::harness::Harness::Pi));
    let write = |doc: serde_json::Value| std::fs::write(&fixture.user, doc.to_string()).unwrap();

    let discarded = |enabled| {
        json!({
            "harnesses": {"pi": {"inspect": false, "backup": {"enabled": enabled}}}
        })
    };
    write(discarded(false));
    assert!(matches!(
        reload_config_now(&fixture.ctx),
        ReloadOutcome::Reloaded { .. }
    ));
    assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(false));
    write(discarded(true));
    reload_config_now(&fixture.ctx);
    assert_eq!(fixture.ctx.config_unpinned().backup.enabled, Some(false));

    write(json!({"sandbox": {"profile": {"head": "strict"}}}));
    assert!(matches!(
        reload_config_now(&fixture.ctx),
        ReloadOutcome::Reloaded { .. }
    ));
    let before = fixture.ctx.config_unpinned();
    assert_ne!(before.backup.enabled, Some(false));
    assert_eq!(
        before.sandbox.profile.head,
        crate::config::SandboxMode::Strict
    );
    write(json!({"harnesses": {"pi": {
        "backup": {"enabled": false}, "inspect": false, "sandbox": {"profile": {"head": "strict"}}
    }}}));
    let outcome = reload_config_now(&fixture.ctx);
    assert!(
        matches!(outcome, ReloadOutcome::Kept { reason } if reason.contains("invalid_security_config:harnesses.pi"))
    );
    let after = fixture.ctx.config_unpinned();
    assert_eq!(after.backup.enabled, Some(false));
    assert_eq!(after.sandbox.profile, before.sandbox.profile);
    assert_eq!(after.inspect, before.inspect);
}

fn stack_context(
    app: Arc<crate::context::App>,
    root: &Path,
    settings: &crate::subc_config::ApprovedUser,
) -> AppContext {
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode};

    let connection = root.join("connection.json");
    app.set_subc_connection_file(connection.clone());
    let tier = settings.snapshot();
    let tiers = std::slice::from_ref(&tier);
    let resolved = resolve_config_for_mode(tiers, None, ConfigMode::Subc(Some(&connection)));
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    let mut config = resolved.config;
    config.project_root = Some(root.to_path_buf());
    let mut sources = ConfigSources::from_configure(None, root, tiers, &config);
    sources.approved_user = Some(settings.clone());
    let ctx = AppContext::from_app(app, config);
    *ctx.config_live().sources.lock() = Some(sources);
    ctx
}

#[test]
fn vault_references_do_not_block_managed_index_switches() {
    let temp = tempfile::tempdir().unwrap();
    let mut doc = json!({
        "semantic": {"api_key": "{vault:embed}"},
        "search": {"rerank": {"api_key": "{vault:rerank}"}},
        "indexes": {"trigram": true, "semantic": true, "callgraph": true},
    });
    let settings = crate::subc_config::ApprovedUser::new(approved_tier(doc.clone()));
    let ctx = stack_context(
        crate::context::App::default_shared(),
        temp.path(),
        &settings,
    );
    assert!(managed_index_update(&ctx, &settings).is_none());

    for switch in ["trigram", "semantic", "callgraph"] {
        doc["indexes"][switch] = json!(false);
        settings.replace(approved_tier(doc.clone()));
        let next = managed_index_update(&ctx, &settings).expect("index change must schedule work");
        assert_eq!(next.trigram, switch != "trigram");
        assert_eq!(next.semantic, switch != "semantic");
        assert_eq!(next.callgraph, switch != "callgraph");
        doc["indexes"][switch] = json!(true);
    }
}

#[test]
fn vault_key_reaches_parent_folder_query_on_live_reload() {
    use aft_base::provider_vault::{ProviderVault, VaultCredential, VaultFuture, VaultSource};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use crate::parent_search::Plane;

    const WAIT: Duration = Duration::from_secs(30);

    struct Vault;
    impl VaultSource for Vault {
        fn read_key<'a>(&'a self, id: &'a str) -> VaultFuture<'a, VaultCredential> {
            Box::pin(async move { VaultCredential::from_payload(id.as_bytes(), 1) })
        }

        fn report_auth_failure<'a>(&'a self, _: &'a str, _: u64) -> VaultFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let provider = std::thread::spawn(move || {
        for (key, body) in [
            ("first", r#"{"data":[{"embedding":[1.0,0.0]}]}"#),
            ("second", r#"{"data":[{"embedding":[0.0,1.0]}]}"#),
            ("first", r#"{"data":[{"embedding":[1.0,0.0]}]}"#),
        ] {
            let deadline = Instant::now() + WAIT * 2;
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "provider request never arrived");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("provider accept failed: {error}"),
                }
            };
            // On Windows, accepted sockets can inherit the listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut authorized = false;
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    authorized |= name.eq_ignore_ascii_case("authorization")
                        && value.trim() == format!("Bearer {key}");
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            assert!(authorized, "provider did not receive the expected key");
            reader.read_exact(&mut vec![0; length]).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });

    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::create_dir_all(root.join("child/.git")).unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut doc = json!({"semantic": {
        "backend": "openai_compatible",
        "base_url": format!("http://{address}/v1"),
        "model": "test-model",
        "api_key": "{vault:first}",
    }});
    let settings = crate::subc_config::ApprovedUser::new(approved_tier(doc.clone()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let app = crate::context::App::default_shared();
    app.install_provider_vault(ProviderVault::new(
        Arc::new(Vault),
        runtime.handle().clone(),
    ));
    let ctx = stack_context(app, &root, &settings);
    let planes = crate::parent_search::RequestedPlanes {
        semantic: true,
        trigram: false,
        callgraph: false,
    };
    assert!(
        crate::parent_search::prepare_for_test(&root, planes),
        "parent fixture must contain a discoverable checkout"
    );
    assert!(crate::parent_search::activate(
        &ctx,
        &root,
        storage.path(),
        &ctx.config_unpinned().semantic,
    ));
    let session = crate::parent_search::session_for(&ctx).unwrap();
    assert!(ctx.data_checkout().is_none());
    let (previous, previous_key) = session.embedding_for_query();
    // The parent can finish its first load pass while still waiting for the Vault key.
    let deadline = Instant::now() + WAIT;
    let previous_model = loop {
        match previous.semantic() {
            Plane::Ready(model) => break model,
            Plane::Gap(reason) => panic!("parent's meaning model failed to load: {reason}"),
            Plane::Loading => {
                assert!(
                    Instant::now() < deadline,
                    "parent's meaning model never loaded"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let mut in_flight = previous_model.model.lock().unwrap().take().unwrap();

    doc["semantic"]["api_key"] = json!("{vault:second}");
    settings.replace(approved_tier(doc));
    let outcome = reload_daemon_settings(&ctx, &settings);
    assert!(
        matches!(&outcome, ReloadOutcome::Reloaded { applied, .. } if applied.contains(&"semantic.api_key")),
        "{outcome:?}"
    );
    let (embedding, embedding_key) = session.embedding_for_query();
    let semantic = embedding.semantic();
    let model = semantic.ready().expect("parent's meaning model is ready");
    // A warm reload can prepare the query model before the replacement key arrives.
    let embedding_key = embedding_key.expect("parent query holds the replacement Vault key");
    let deadline = Instant::now() + WAIT;
    while embedding_key.current().is_none() {
        assert!(
            Instant::now() < deadline,
            "replacement Vault key never loaded"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let vector = model
        .model
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .embed_query_cached(
            "query after key change",
            crate::semantic_index::QueryBudget::from_config(&embedding.config),
        )
        .expect("parent query must use the replacement credential");
    assert_eq!(vector, [0.0, 1.0]);
    let vector = in_flight
        .embed_query_cached(
            "query admitted before key change",
            crate::semantic_index::QueryBudget::from_config(&previous.config),
        )
        .expect("an in-flight parent query keeps its original credential");
    assert_eq!(vector, [1.0, 0.0]);
    drop(previous_key);
    provider.join().unwrap();
    crate::parent_search::deactivate(&root);
}

#[test]
fn local_secret_setting_live_change_requires_restart() {
    use crate::config_resolve::resolve_config_for_harness;
    use aft_base::feature_config::LOCAL_SECRET_ENABLED_PATH;
    use aft_net::local_secret::setting::enabled;

    for (before, after) in [(false, true), (true, false)] {
        let resolve = |value| {
            resolve_config_for_harness(
                &[ConfigTier {
                    tier: "user".into(),
                    source: "user.jsonc".into(),
                    doc: json!({"secrets":{"local":{"enabled": value}}}).to_string(),
                }],
                None,
            )
        };
        let published = resolve(before);
        let candidate = resolve(after);
        assert!(published.errors.is_empty());
        assert!(candidate.errors.is_empty());
        let live = apply_live_config(&published.config, &candidate.config, &published.config);
        assert!(live.applied.is_empty());
        assert_eq!(live.deferred, vec![LOCAL_SECRET_ENABLED_PATH]);
        assert_eq!(enabled(&live.next), before);
        let log = reload_log_line("project", &live.applied, &live.deferred, &[]);
        assert!(log.contains(LOCAL_SECRET_ENABLED_PATH));
        assert!(log.contains("next connect/restart"));
        assert_eq!(enabled(&resolve(after).config), after);
    }
}

#[test]
fn remote_switch_and_project_refusal_apply_live_but_demand_waits_for_reconnect() {
    let mut published = Config::default();
    published.remote_exec.enabled = true;
    published.remote_exec.default_demand = Some("linux".into());
    let mut candidate = published.clone();
    candidate.remote_exec.enabled = false;
    candidate.remote_exec.project_off = true;
    candidate.remote_exec.default_demand = Some("windows".into());
    let off = apply_live_config(&published, &candidate, &published);
    assert!(!off.next.remote_exec.enabled);
    assert!(off.next.remote_exec.project_off);
    assert_eq!(
        off.next.remote_exec.default_demand.as_deref(),
        Some("linux")
    );
    assert_eq!(
        off.applied,
        ["remote_exec.enabled", "remote_exec.project_off"]
    );
    assert_eq!(off.deferred, ["remote_exec.default_demand"]);
    let on = apply_live_config(&off.next, &published, &published);
    assert!(on.next.remote_exec.enabled);
    assert!(!on.next.remote_exec.project_off);
    assert!(on.deferred.is_empty());
}

#[test]
fn sandbox_profile_explicit_default_publishes_on_live_reload() {
    let implicit = Config::default();
    assert_eq!(
        implicit.sandbox.profile.worker,
        crate::config::SandboxMode::Standard
    );
    let mut explicit = implicit.clone();
    explicit.sandbox.profile_explicit.worker = true;

    let added = apply_live_config(&implicit, &explicit, &implicit);
    assert!(added.should_publish(&implicit));
    assert_eq!(added.applied, ["sandbox.profile.worker"]);
    assert_eq!(added.next.sandbox, explicit.sandbox);

    let removed = apply_live_config(&added.next, &implicit, &implicit);
    assert!(removed.should_publish(&added.next));
    assert_eq!(removed.applied, ["sandbox.profile.worker"]);
    assert_eq!(removed.next.sandbox, implicit.sandbox);
    assert!(!apply_live_config(&explicit, &explicit, &implicit).should_publish(&explicit));
}

const EXPLICIT_WORKER_STANDARD: &str = r#"{"sandbox":{"profile":{"worker":"standard"}}}"#;
const WORKER_SANDBOX_KEY: &str = "sandbox.profile.worker";

fn sandbox_profile_context(
    root: &Path,
    user: &str,
    project: &str,
) -> (AppContext, PathBuf, PathBuf) {
    let user_path = root.join("user.jsonc");
    let project_path = project_config_path(root);
    std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
    let tiers = [
        ("user", &user_path, user),
        ("project", &project_path, project),
    ]
    .map(|(tier, path, text)| {
        std::fs::write(path, text).unwrap();
        ConfigTier {
            tier: tier.into(),
            source: path.display().to_string(),
            doc: text.into(),
        }
    });
    let resolved = crate::config_resolve::resolve_config(&tiers);
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    let mut config = resolved.config;
    config.project_root = Some(root.to_path_buf());
    let sources = ConfigSources::from_configure(Some(user_path.clone()), root, &tiers, &config);
    let ctx = AppContext::new(Box::new(TreeSitterProvider::new()), config);
    *ctx.config_live().sources.lock() = Some(sources);
    (ctx, user_path, project_path)
}

fn reload_worker_sandbox(ctx: &AppContext, applied_keys: &[&str], held_keys: &[&str]) {
    let outcome = reload_config_now(ctx);
    let ReloadOutcome::Reloaded { applied, held, .. } = outcome else {
        panic!("expected a reload, got {outcome:?}");
    };
    assert_eq!(held, held_keys);
    assert_eq!(applied, applied_keys);
}

fn assert_worker_sandbox(ctx: &AppContext, explicit: bool, mode: crate::config::SandboxMode) {
    use crate::config::SandboxMode;
    use crate::sandbox_spawn::{effective_sandbox_mode, with_worker_jail, AuthenticatedPrincipal};

    assert_eq!(ctx.config().sandbox.profile.worker, SandboxMode::Standard);
    assert_eq!(ctx.config().sandbox.profile_explicit.worker, explicit);
    assert_eq!(
        with_worker_jail(true, || effective_sandbox_mode(
            ctx,
            &AuthenticatedPrincipal::FirstParty
        )),
        mode
    );
}

#[test]
fn sandbox_close_cortexkit_data_reloads_live_without_project_loosening() {
    const KEY: &str = "sandbox.close_cortexkit_data";
    const CLOSE: &str = r#"{"sandbox":{"close_cortexkit_data":true}}"#;
    const OPEN: &str = r#"{"sandbox":{"close_cortexkit_data":false}}"#;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, project) = sandbox_profile_context(dir.path(), "{}", "{}");
    assert!(!ctx.config().sandbox.close_cortexkit_data);
    std::fs::write(&project, CLOSE).unwrap();
    reload_worker_sandbox(&ctx, &[KEY], &[]);
    assert!(ctx.config().sandbox.close_cortexkit_data);
    std::fs::write(&project, OPEN).unwrap();
    reload_worker_sandbox(&ctx, &[], &[KEY]);
    assert!(ctx.config().sandbox.close_cortexkit_data);

    let dir = tempfile::tempdir().unwrap();
    let (ctx, user, _) = sandbox_profile_context(dir.path(), CLOSE, "{}");
    std::fs::write(&user, OPEN).unwrap();
    reload_worker_sandbox(&ctx, &[KEY], &[]);
    assert!(!ctx.config().sandbox.close_cortexkit_data);
}

#[test]
fn project_cannot_remove_explicit_worker_default_when_sandbox_is_unavailable() {
    use crate::config::SandboxMode;
    use crate::sandbox_spawn::with_implicit_profile_availability_for_test;

    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, project_path) = sandbox_profile_context(dir.path(), "{}", "{}");
    with_implicit_profile_availability_for_test(false, || {
        assert_worker_sandbox(&ctx, false, SandboxMode::Off);

        std::fs::write(&project_path, EXPLICIT_WORKER_STANDARD).unwrap();
        reload_worker_sandbox(&ctx, &[WORKER_SANDBOX_KEY], &[]);
        assert_worker_sandbox(&ctx, true, SandboxMode::Standard);

        std::fs::write(&project_path, "{}").unwrap();
        reload_worker_sandbox(&ctx, &[], &[WORKER_SANDBOX_KEY]);
        assert_worker_sandbox(&ctx, true, SandboxMode::Standard);
    });
}

#[test]
fn project_can_remove_explicit_worker_default_when_sandbox_is_available() {
    use crate::config::SandboxMode;
    use crate::sandbox_spawn::with_implicit_profile_availability_for_test;

    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, project_path) =
        sandbox_profile_context(dir.path(), "{}", EXPLICIT_WORKER_STANDARD);
    with_implicit_profile_availability_for_test(true, || {
        assert_worker_sandbox(&ctx, true, SandboxMode::Standard);
        std::fs::write(&project_path, "{}").unwrap();
        reload_worker_sandbox(&ctx, &[WORKER_SANDBOX_KEY], &[]);
        assert_worker_sandbox(&ctx, false, SandboxMode::Standard);
    });
}

#[test]
fn user_can_remove_their_explicit_worker_default_when_sandbox_is_unavailable() {
    use crate::config::SandboxMode;
    use crate::sandbox_spawn::with_implicit_profile_availability_for_test;

    let dir = tempfile::tempdir().unwrap();
    let (ctx, user_path, _) = sandbox_profile_context(dir.path(), EXPLICIT_WORKER_STANDARD, "{}");
    with_implicit_profile_availability_for_test(false, || {
        assert_worker_sandbox(&ctx, true, SandboxMode::Standard);
        std::fs::write(&user_path, "{}").unwrap();
        reload_worker_sandbox(&ctx, &[WORKER_SANDBOX_KEY], &[]);
        assert_worker_sandbox(&ctx, false, SandboxMode::Off);
    });
}

#[test]
fn project_cannot_remove_person_worker_escape_route_until_reconnect() {
    use crate::config::SandboxWorkerEscapeRoute::{Head, Person};

    const KEY: &str = "sandbox.worker_escape_route";
    const USER: &str = r#"{"sandbox":{"worker_escape_route":"head"}}"#;
    const PROJECT: &str = r#"{"sandbox":{"worker_escape_route":"person"}}"#;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, _, project_path) = sandbox_profile_context(dir.path(), USER, "{}");
    assert_eq!(ctx.config().sandbox.worker_escape_route, Head);

    std::fs::write(&project_path, PROJECT).unwrap();
    reload_worker_sandbox(&ctx, &[KEY], &[]);
    assert_eq!(ctx.config().sandbox.worker_escape_route, Person);

    for edit in [None, Some("{}"), Some(r#"{"format_on_edit":true}"#)] {
        match edit {
            None => std::fs::remove_file(&project_path).unwrap(),
            Some(doc) => std::fs::write(&project_path, doc).unwrap(),
        }
        let outcome = reload_config_now(&ctx);
        assert!(
            matches!(&outcome, ReloadOutcome::Reloaded { held, .. } if held == &[KEY]),
            "{outcome:?}"
        );
        assert_eq!(ctx.config().sandbox.worker_escape_route, Person);
    }

    let (reconnected, _, _) = sandbox_profile_context(dir.path(), USER, "{}");
    assert_eq!(reconnected.config().sandbox.worker_escape_route, Head);
}

#[test]
fn sandbox_programs_reload_replaces_the_user_map() {
    use crate::config::SandboxProgramPolicy::{Ask, Inside};

    const KEY: &str = "sandbox.programs";
    let dir = tempfile::tempdir().unwrap();
    let (ctx, user_path, _) = sandbox_profile_context(
        dir.path(),
        r#"{"sandbox":{"programs":{"docker":"inside","custom":"ask"}}}"#,
        r#"{"sandbox":{"programs":{"docker":"ask","project-tool":"ask"}}}"#,
    );
    assert_eq!(
        ctx.config().sandbox.programs,
        std::collections::BTreeMap::from([("custom".into(), Ask), ("docker".into(), Inside)])
    );

    std::fs::write(&user_path, r#"{"sandbox":{"programs":{"custom":"ask"}}}"#).unwrap();
    reload_worker_sandbox(&ctx, &[KEY], &[]);
    assert_eq!(
        ctx.config().sandbox.programs,
        std::collections::BTreeMap::from([("custom".into(), Ask)])
    );

    std::fs::write(&user_path, "{}").unwrap();
    reload_worker_sandbox(&ctx, &[KEY], &[]);
    assert!(ctx.config().sandbox.programs.is_empty());
}

#[test]
fn shell_env_provider_changes_apply_to_the_next_call() {
    let published = Config::default();
    let mut candidate = published.clone();
    candidate.shell = serde_json::from_value(json!({"env_provider":{"kind":"mise"}})).unwrap();
    let applied = apply_live_config(&published, &candidate, &published);
    assert_eq!(applied.next.shell, candidate.shell);
    assert!(applied.applied.contains(&"shell.env_provider"));
    let disabled = apply_live_config(&applied.next, &published, &published);
    assert!(disabled.next.shell.env_provider.is_none());
    assert!(disabled.applied.contains(&"shell.env_provider"));
}

use super::test_config_file::write;

#[test]
fn bash_env_updates_live_while_cache_dir_waits_for_reconfigure() {
    let published = Config::default();
    let mut candidate = published.clone();
    candidate.bash.env.insert("TZ".into(), "UTC".into());
    candidate.cache_dir = Some("/cache/next".into());
    let result = super::apply_live_config(&published, &candidate, &published);
    assert_eq!(result.applied, vec!["bash.env"]);
    assert_eq!(result.deferred, vec!["storage.cache_dir"]);
    assert_eq!(result.next.bash.env["TZ"], "UTC");
    assert_eq!(result.next.cache_dir, published.cache_dir);
}

#[test]
fn reload_log_line_names_applied_and_deferred_keys() {
    let line = reload_log_line(
        "/p",
        &["bash.enabled"],
        &["disabled_tools"],
        &["file_access.outside_project (user-only)".to_string()],
    );
    assert_eq!(
        line,
        "config reload root=/p applied=[bash.enabled] deferred=[disabled_tools] \
         (deferred keys apply on next connect/restart) \
         dropped=[file_access.outside_project (user-only)] (project may only tighten)"
    );
}

#[test]
fn a_user_file_edit_asks_every_live_root_to_reload() {
    let first = Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ));
    let second = Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ));
    request_reload_for_roots(&[Arc::clone(&first), Arc::clone(&second)]);
    assert!(first.config_live().signal().is_pending());
    assert!(second.config_live().signal().is_pending());
}

#[test]
fn config_file_watch_sees_edits_and_a_directory_created_later() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = std::fs::canonicalize(temp.path()).expect("canonical temp");
    let file = project_config_path(&root);
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let _watch = ConfigFileWatch::start_with(
        file.clone(),
        Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }),
    );
    // Each wait compares against a count taken BEFORE the write: a watch that
    // fires between the write and a count taken afterwards would otherwise be
    // folded into the baseline and read as a miss.
    let wait_for_hit_after = |before: usize, label: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if hits.load(std::sync::atomic::Ordering::SeqCst) > before {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("config watch missed {label}");
    };
    // Let the watch attach to the root before `.cortexkit` exists.
    std::thread::sleep(Duration::from_millis(500));
    let before = hits.load(std::sync::atomic::Ordering::SeqCst);
    write(&file, "{}");
    wait_for_hit_after(before, "the directory and file being created");
    std::thread::sleep(Duration::from_millis(500));
    let before = hits.load(std::sync::atomic::Ordering::SeqCst);
    write(&file, r#"{ "format_on_edit": true }"#);
    wait_for_hit_after(before, "an edit");
}

#[test]
fn project_watcher_signals_a_config_edit_under_a_target_ancestor() {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    let temp = tempfile::tempdir().expect("temp dir");
    // A root whose own path passes through `target`, which the corpus filters
    // treat as build output.
    let root = std::fs::canonicalize(temp.path())
        .expect("canonical temp")
        .join("target")
        .join("repo");
    let config_file = project_config_path(&root);
    write(&config_file, "{}");
    let signal = Arc::new(ConfigReloadSignal::default());
    let shutdown = Arc::new(AtomicBool::new(false));
    let (dispatch_tx, _dispatch_rx) = crossbeam_channel::bounded(8);
    let (raw_sender_tx, raw_sender_rx) = crossbeam_channel::bounded(1);
    let filter_config = crate::watcher_filter::WatcherFilterConfig::new(root.clone(), None)
        .with_config_reload_signal(Arc::clone(&signal));
    let filter_shutdown = Arc::clone(&shutdown);
    let filter = std::thread::spawn(move || {
        crate::watcher_filter::run_watcher_thread(
            filter_config,
            Vec::new(),
            Arc::new(std::sync::RwLock::new(None)),
            Arc::new(AtomicU64::new(0)),
            dispatch_tx,
            filter_shutdown,
            move |_root, _extra, raw_tx| {
                raw_sender_tx.send(raw_tx).unwrap();
                Ok::<(), std::io::Error>(())
            },
        );
    });
    let raw_tx: crate::watcher_filter::RawEventSender =
        raw_sender_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    raw_tx
        .send(Ok(notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Any,
        ))
        .add_path(config_file)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !signal.is_pending() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    drop(raw_tx);
    filter.join().unwrap();
    assert!(signal.is_pending(), "the config edit never raised a reload");
}

#[test]
fn a_directory_replaced_under_the_same_name_is_attached_again() {
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path().join(".cortexkit");
    std::fs::create_dir_all(&dir).unwrap();
    let mut attachment = DirAttachment::new(dir.clone());
    let mut watched = Vec::new();
    let mut op = |op: WatchOp<'_>| {
        if let WatchOp::Watch(path) = op {
            watched.push(path.to_path_buf());
        }
        Ok(())
    };
    assert!(attachment.attach(&mut op), "first attach checks the file");
    assert!(
        !attachment.attach(&mut op),
        "an unchanged directory is left alone"
    );

    // Rename the directory aside and put a new one under the same name.
    std::fs::rename(&dir, temp.path().join(".cortexkit-old")).unwrap();
    std::fs::create_dir_all(&dir).unwrap();

    assert!(
        attachment.attach(&mut op),
        "the replacement must be attached and its file checked"
    );
    drop(op);
    assert_eq!(watched, vec![dir.clone(), dir]);
}

#[test]
fn reading_config_inside_update_config_panics_instead_of_deadlocking() {
    let ctx = Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_ctx = Arc::clone(&ctx);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            worker_ctx.update_config(|config| {
                config.format_on_edit = worker_ctx.config().format_on_edit;
            });
        }));
        let message = result.err().and_then(|payload| {
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        });
        let _ = tx.send(message);
    });
    let message = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("a config read inside update_config hung instead of panicking")
        .expect("a config read inside update_config did not panic");
    assert!(
        message.contains("config read inside update_config closure would deadlock"),
        "{message}"
    );
    // The lock and the flag are released: config is readable and writable.
    ctx.update_config(|config| config.format_on_edit = true);
    assert!(ctx.config().format_on_edit);
}

#[test]
fn a_forced_reattach_watches_the_same_directory_again() {
    // A directory deleted and recreated can get its inode back; an event
    // naming the directory, or a backend error, forces the re-attach.
    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp.path().join(".cortexkit");
    std::fs::create_dir_all(&dir).unwrap();
    let mut attachment = DirAttachment::new(dir.clone());
    let mut watched = Vec::new();
    let mut unwatched = Vec::new();
    let mut op = |op: WatchOp<'_>| {
        match op {
            WatchOp::Watch(path) => watched.push(path.to_path_buf()),
            WatchOp::Unwatch(path) => unwatched.push(path.to_path_buf()),
        }
        Ok(())
    };
    assert!(attachment.attach(&mut op));
    assert!(!attachment.attach(&mut op));
    assert_eq!(attachment.watched(), Some(dir.as_path()));

    attachment.force_reattach();
    assert!(
        attachment.attach(&mut op),
        "a forced re-attach must watch again and check the file"
    );
    assert!(!attachment.attach(&mut op), "and only once");
    drop(op);
    assert_eq!(watched, vec![dir.clone(), dir.clone()]);
    assert_eq!(unwatched, vec![dir]);
}

#[cfg(target_os = "macos")]
#[test]
fn watcher_config_user_dropped_rescans_without_creating_streams() {
    use notify::{event::Flag, Event, EventKind, RecursiveMode};
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    // Fresh worktrees have no .cortexkit directory. The config fallback watches
    // the root until that directory appears, without recursive exclusions.
    let dir = root.join(".cortexkit");
    let counters = crate::context::watcher_counters_for_root(&root);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut watcher = crate::watcher_backend::DirectoryWatcher::new(tx, Arc::clone(&counters));
    let mut attachment = DirAttachment::new(dir.clone());
    let mut attach = |attachment: &mut DirAttachment| {
        attachment.attach(&mut |op| match op {
            WatchOp::Watch(path) => watcher
                .watch(path, RecursiveMode::NonRecursive)
                .map_err(|e| e.to_string()),
            WatchOp::Unwatch(path) => watcher.unwatch(path).map_err(|e| e.to_string()),
        })
    };
    assert!(!attach(&mut attachment)); // attached to root, not yet to config dir
    let initial = counters.snapshot().fsevents_stream_creations_total;
    assert_eq!(initial, 1, "the counter must reach FSEventStreamCreate");
    let rescans = std::cell::Cell::new(0);
    let rescan = || rescans.set(rescans.get() + 1);
    for _ in 0..8 {
        let event = Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .set_info("rescan: user dropped")
            .add_path(root.clone());
        handle_config_watch_event(&dir.join("aft.jsonc"), &event, &mut attachment, &rescan);
        attach(&mut attachment);
    }
    assert_eq!(
        counters.snapshot().fsevents_stream_creations_total - initial,
        0,
        "user_dropped must not reattach the config fallback stream"
    );
    assert_eq!(rescans.get(), 8, "every drop must request a content rescan");
}

#[test]
fn publishing_inside_update_config_panics_instead_of_deadlocking() {
    let ctx = Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ));
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_ctx = Arc::clone(&ctx);
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            worker_ctx.update_config(|config| {
                config.format_on_edit = true;
                // A setter that publishes on its own.
                worker_ctx.update_config(|inner| inner.validate_on_edit = None);
            });
        }));
        let message = result.err().and_then(|payload| {
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        });
        let _ = tx.send(message);
    });
    let message = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("a nested publication hung instead of panicking")
        .expect("a nested publication did not panic");
    assert!(
        message.contains("config read inside update_config closure would deadlock"),
        "{message}"
    );
    ctx.update_config(|config| config.format_on_edit = true);
    assert!(ctx.config().format_on_edit);
}

#[test]
fn config_watch_idle_tick_observes_an_attached_directory_once() {
    let dir = PathBuf::from("settings");
    let mut attachment = DirAttachment::new(dir.clone());
    let observe = |path: &Path| {
        assert_eq!(path, dir);
        Some(Some((1, 2)))
    };
    assert!(attachment.attach_with_observation(&mut |_| Ok(()), observe));

    let mut reads = 0;
    let start = Instant::now();
    let mut now = start;
    let deadline = start + Duration::from_secs(2);
    while now < deadline {
        let wait = config_watch_wait(now, deadline);
        assert_eq!(wait, Duration::from_secs(1));
        now += wait;
        assert!(!attachment.attach_with_observation(
            &mut |_| panic!("the directory did not change"),
            |path| {
                reads += 1;
                observe(path)
            },
        ));
    }
    assert_eq!(reads, 2);
    assert_eq!(
        config_watch_wait(deadline - Duration::from_millis(100), deadline),
        Duration::from_millis(100),
        "an event between ticks must not delay the target recheck"
    );
}

#[test]
fn idle_regular_config_checks_symlinks_only_once_per_two_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let file = std::fs::canonicalize(dir.path()).unwrap().join("aft.jsonc");
    std::fs::write(&file, "{}").unwrap();
    let start = Instant::now();
    let mut next_check = start;
    let mut checks = 0;
    for tick in 0..=6 {
        let now = start + CONFIG_WATCH_POLL * tick;
        recheck_config_target(&mut next_check, now, false, |poll_content| {
            checks += 1;
            assert!(!config_path_is_symlink(&file));
            assert!(poll_content);
            false
        });
        assert_eq!(checks, 1 + tick / 2, "symlink checks at idle tick {tick}");
    }
    assert_eq!(checks, 4, "startup plus three two-second revalidations");
}

#[test]
fn config_target_events_refresh_immediately_without_extra_fingerprint_polls() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.jsonc");
    std::fs::write(&file, "{}").unwrap();
    let mut attachment = DirAttachment::new(dir.path().to_path_buf());
    assert!(attachment.attach(&mut |_| Ok(())));
    let event = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(file.clone());
    let start = Instant::now();
    let mut next_check = start;
    let mut refreshes = 0;
    let mut polls = 0;
    for tick in 0..=10 {
        let now = start + Duration::from_millis(200) * tick;
        let relevant = handle_config_watch_event(&file, &event, &mut attachment, &|| {});
        assert!(
            relevant,
            "the target's actual filename must trigger discovery"
        );
        recheck_config_target(&mut next_check, now, relevant, |poll_content| {
            refreshes += 1;
            polls += u32::from(poll_content);
            false
        });
    }
    assert_eq!(refreshes, 11, "events bypass the idle discovery deadline");
    assert_eq!(
        polls, 2,
        "fingerprints are polled only at startup and two seconds"
    );
    let unrelated = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(dir.path().join("unrelated"));
    assert!(!handle_config_watch_event(
        &file,
        &unrelated,
        &mut attachment,
        &|| {}
    ));
}

#[test]
fn config_target_fallback_hashes_bounded_content_and_stops_when_attached() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.jsonc");
    std::fs::write(&file, "before").unwrap();
    let modified =
        filetime::FileTime::from_last_modification_time(&std::fs::metadata(&file).unwrap());
    let mut target = ConfigTargetWatch {
        file: file.clone(),
        watcher: None,
        attachment: DirAttachment::new(dir.path().to_path_buf()),
        fingerprint: None,
    };
    assert!(target.poll_if_unattached(&file));
    assert!(!target.poll_if_unattached(&file));
    std::fs::write(&file, "after!").unwrap();
    filetime::set_file_mtime(&file, modified).unwrap();
    assert!(
        target.poll_if_unattached(&file),
        "same size and mtime still need a hash"
    );
    std::fs::remove_file(&file).unwrap();
    assert!(target.poll_if_unattached(&file));
    std::fs::write(&file, "return").unwrap();
    assert!(target.poll_if_unattached(&file));

    let bytes = vec![b'a'; CONFIG_READ_LIMIT + 32];
    std::fs::write(&file, &bytes).unwrap();
    let before = config_file_fingerprint(&file).unwrap();
    let mut bytes = bytes;
    bytes[CONFIG_READ_LIMIT] = b'b';
    std::fs::write(&file, bytes).unwrap();
    filetime::set_file_mtime(
        &file,
        filetime::FileTime::from_system_time(before.modified.unwrap()),
    )
    .unwrap();
    assert_eq!(
        config_file_fingerprint(&file).unwrap().hash,
        before.hash,
        "fallback reads no more than the config size limit"
    );

    assert!(target.attachment.attach(&mut |_| Ok(())));
    assert!(!target.poll_if_unattached(&file));
    assert!(
        target.fingerprint.is_none(),
        "an attached target does not retain a polling snapshot"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn config_target_shares_canonical_directory_watch_and_keeps_actual_filename() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    let alias = dir.path().join("config-alias");
    std::fs::create_dir(&config_dir).unwrap();
    let original = config_dir.join("aft.jsonc");
    std::fs::write(&original, "{}").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&config_dir, &alias).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&config_dir, &alias).unwrap();
    let file = alias.join("aft.jsonc");
    let mut attachment = DirAttachment::new(alias.clone());
    assert!(attachment.attach(&mut |_| Ok(())));
    let (tx, _rx) = config_watch_event_channel();
    let counters = Arc::new(crate::context::WatcherCounters::default());
    let mut target = None;
    assert!(refresh_config_target_watch(
        &file,
        &mut target,
        &attachment,
        &tx,
        &counters,
        true,
    ));
    {
        let target = target.as_ref().unwrap();
        assert!(
            target.watcher.is_none(),
            "an ancestor alias shares the link's watch"
        );
        assert!(target.attachment.watched().is_none());
        assert!(
            target.fingerprint.is_none(),
            "the shared watch needs no content poll"
        );
    }

    let actual = config_dir.join("settings.jsonc");
    std::fs::write(&actual, r#"{"bash":{"enabled":false}}"#).unwrap();
    std::fs::remove_file(&original).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&actual, &original).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&actual, &original).unwrap();
    assert!(refresh_config_target_watch(
        &file,
        &mut target,
        &attachment,
        &tx,
        &counters,
        true,
    ));
    {
        let target = target.as_mut().unwrap();
        assert!(
            target.watcher.is_none(),
            "a same-folder file link also shares the watch"
        );
        assert_eq!(target.file, std::fs::canonicalize(&actual).unwrap());
        let changes = std::cell::Cell::new(0);
        let event = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(target.file.clone());
        assert!(handle_config_watch_event(
            &target.file,
            &event,
            &mut target.attachment,
            &|| changes.set(changes.get() + 1),
        ));
        assert_eq!(
            changes.get(),
            1,
            "the shared watch recognizes the target's actual name"
        );
    }

    let unattached = DirAttachment::new(alias);
    assert!(refresh_config_target_watch(
        &file,
        &mut target,
        &unattached,
        &tx,
        &counters,
        true,
    ));
    assert!(target.as_ref().unwrap().watcher.is_none());
    assert!(
        target.as_ref().unwrap().fingerprint.is_some(),
        "a failed shared attachment still polls"
    );
    refresh_config_target_watch(&file, &mut target, &attachment, &tx, &counters, true);
    assert!(target.as_ref().unwrap().fingerprint.is_none());
}

#[test]
fn legacy_project_sources_keep_actual_file_paths() {
    for (directory, harness) in [
        (".opencode", crate::harness::Harness::Opencode),
        (".pi", crate::harness::Harness::Pi),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(directory).join("aft.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = "{\"format_on_edit\":false}";
        std::fs::write(&path, text).unwrap();
        let config = crate::config::Config {
            harness: Some(harness),
            ..Default::default()
        };
        let tiers = [crate::config_resolve::ConfigTier {
            tier: "project".to_string(),
            source: path.to_string_lossy().into_owned(),
            doc: text.to_string(),
        }];
        let sources = super::ConfigSources::from_configure(None, dir.path(), &tiers, &config);
        assert_eq!(sources.project.path.as_deref(), Some(path.as_path()));
        assert!(sources.project.from_file);
        assert_eq!(sources.project.text.as_deref(), Some(text));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(!dir.path().join(".cortexkit/aft.jsonc").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn config_watch_read_does_not_queue_an_event_or_reload() {
    use notify::Watcher;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aft.jsonc");
    std::fs::write(&file, "{}").unwrap();
    let (tx, rx) = config_watch_event_channel();
    let mut watcher = new_config_directory_watcher(tx, Default::default()).unwrap();
    let mut attachment = DirAttachment::new(dir.path().to_path_buf());
    assert!(attach_config_directory(&mut watcher, &mut attachment).0);

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
    let queued = rx.recv_timeout(CONFIG_WATCH_POLL);
    let reload = std::cell::Cell::new(false);
    if let Ok(Ok(event)) = &queued {
        handle_config_watch_event(&file, event, &mut attachment, &|| reload.set(true));
    }
    assert!(
        !reload.get(),
        "reading the config triggered a reload: {queued:?}"
    );
    assert!(matches!(queued, Err(mpsc::RecvTimeoutError::Timeout)));
    watcher.unwatch(dir.path()).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn config_watch_bounds_a_burst_and_applies_the_last_change() {
    use notify::event::{CreateKind, ModifyKind, RenameMode};
    use notify::{Event, EventKind};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aft.jsonc");
    let (tx, rx) = config_watch_event_channel();
    let mut attachment = DirAttachment::new(dir.path().to_path_buf());

    // Feed the watcher inbox directly so it gets the entire burst before the
    // consumer runs. Only the last event names the watched file.
    const SAVES: usize = 128;
    for version in 1..=SAVES {
        let next = dir.path().join(format!("save-{version}"));
        std::fs::write(&next, version.to_string()).unwrap();
        tx.send(Ok(
            Event::new(EventKind::Create(CreateKind::File)).add_path(next)
        ))
        .unwrap();
    }
    std::fs::rename(dir.path().join(format!("save-{SAVES}")), &file).unwrap();
    tx.send(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
        RenameMode::To,
    )))
    .add_path(file.clone())))
        .unwrap();

    let applied = std::cell::RefCell::new(None);
    assert_eq!(
        receive_config_watch_change(&rx, Duration::ZERO, &file, &mut attachment, None, &|| {
            applied.replace(Some(std::fs::read_to_string(&file).unwrap()));
        }),
        Some(true)
    );
    assert_eq!(applied.into_inner(), Some(SAVES.to_string()));
    assert!(attachment.stale);
    let queued = std::iter::from_fn(|| rx.try_recv().ok()).count();
    assert_eq!(queued + 1, CONFIG_WATCH_PENDING_EVENTS);
    assert!(!rx.take_overflow(), "the rescan request was acknowledged");
}

/// Stopping a config directory watch must never stall another thread's file
/// I/O. notify 8's Windows backend could re-arm `ReadDirectoryChangesW` from
/// a completion that arrived just before its stop cancelled the read, on the
/// directory handle it had just closed. Windows may reuse a freed handle value
/// for a later handle opened by any thread. When that was a synchronous handle on
/// a quiet directory, the re-armed read blocked inside the kernel on it, and
/// the owner's next call on that handle waited behind the read forever. A
/// test whose `TempDir` removal listed directories while a parent folder's
/// config watch stopped hung that way.
///
/// `assert_watch_restarts_never_stall_file_io` keeps changing the watched
/// directory so reads complete all the time and keeps opening synchronous
/// handles on a quiet directory, while this test starts and stops the watch.
#[cfg(windows)]
#[test]
fn stopping_a_config_directory_watch_never_stalls_other_file_io() {
    let counters = Arc::new(crate::context::WatcherCounters::default());
    crate::watcher_backend::assert_watch_restarts_never_stall_file_io(
        "config directory",
        move |watched| {
            let (tx, rx) = config_watch_event_channel();
            let mut watcher =
                new_config_directory_watcher(tx, Arc::clone(&counters)).expect("watcher");
            watcher
                .watch(watched, notify::RecursiveMode::NonRecursive)
                .expect("watch");
            let _ = rx.recv_timeout(Duration::from_millis(2));
            let _ = watcher.unwatch(watched);
        },
    );
}
