use super::*;
use aft_base::config::Config;
use aft_base::config_resolve::{ConfigMode, ConfigTier};
use aft_db::access_policy::{AccessGrant, AccessOperation};
use aft_db::db::saved_authority::SavedAuthority;
use aft_db::db::{access_grants, open, remote_grant_rows, TrackedConnection};
use serde_json::{json, Value};

fn tier(sandbox: Value, harnesses: Value) -> ConfigTier {
    ConfigTier {
        tier: "user".into(),
        source: "user settings".into(),
        doc: json!({ "sandbox": sandbox, "harnesses": harnesses }).to_string(),
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
    storage: PathBuf,
    known_roots: Vec<PathBuf>,
    db: TrackedConnection,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let project = root.join("checkout");
        let storage = root.join("store");
        for dir in [&home, &project] {
            fs::create_dir(dir).unwrap();
        }
        let db = open(&root.join("aft.db")).unwrap();
        Self {
            _temp: temp,
            root,
            home,
            project,
            storage,
            known_roots: Vec::new(),
            db,
        }
    }

    fn saved(&self) -> SavedAuthority {
        SavedAuthority::read(&self.db).unwrap()
    }

    fn inputs<'a>(
        &'a self,
        tiers: &'a [ConfigTier],
        saved: &'a SavedAuthority,
    ) -> ProjectInputs<'a> {
        ProjectInputs {
            project_root: &self.project,
            tiers,
            config_mode: ConfigMode::Standalone,
            storage_root: &self.storage,
            task_roots: &[],
            known_roots: &self.known_roots,
            saved,
            managed_path: None,
        }
    }

    fn bounds(&self, tiers: &[ConfigTier]) -> io::Result<WriteBounds> {
        derive_with_home(self.inputs(tiers, &self.saved()), &self.home, |_| None)
    }
}

#[test]
fn checks_other_harnesses_and_forced_strict_with_off_roles() {
    let f = Fixture::new();
    let other = f.root.join("other-harness");
    let mcp = f.root.join("mcp-only");
    let fed = "fed:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let off = json!({"profile": {"worker": "off", "head": "off"}});
    let configs = [tier(
        off.clone(),
        json!({
            "pi": {"sandbox": {"write_allow": [other]}},
            "mcp:another-client": {"sandbox": {"write_allow": [mcp]}},
            (fed): {"sandbox": {"profile": {"head": "credentials"}}}
        }),
    )];
    let bounds = f.bounds(&configs).unwrap();
    assert!(bounds.broad);
    assert!(bounds.trees.contains(&other) && bounds.trees.contains(&mcp));
    let forced = f.bounds(&[tier(off, json!({}))]).unwrap();
    assert!(!forced.broad, "Off adds no broad authority");
    assert!(
        forced.trees.contains(&f.project),
        "untrusted routes retain Strict authority"
    );
    let warning = [tier(
        json!({"profile":{"head":"strict","worker":"strict"}}),
        json!({"runner": {"edit_mode": "future"}}),
    )];
    let resolution = aft_base::config_resolve::resolve_config_for_harness(
        &warning,
        Some(&aft_base::harness::Harness::Runner),
    );
    assert!(resolution.errors.is_empty(), "{:?}", resolution.errors);
    assert!(resolution
        .warnings
        .iter()
        .any(|warning| warning.code == "invalid_edit_mode"));
    assert!(f.bounds(&warning).is_err());
    let result = crate::bash_permissions::host_lane_analyzer::analyze_for_project(
        "/bin/ls",
        crate::bash_background::BashShell::Bash,
        Path::new("/bin/bash"),
        &f.project,
        &std::collections::BTreeMap::new(),
        f.inputs(&warning, &f.saved()),
    );
    use crate::bash_permissions::host_lane_analyzer::{NotProvable, ProgramRefusal};
    assert_eq!(
        result,
        Err(NotProvable::ProgramPolicy(
            ProgramRefusal::PolicyUnavailable
        ))
    );
}

#[test]
fn host_lane_counts_the_main_agents_level_that_nobody_wrote_down() {
    let f = Fixture::new();
    let broad = |profile| {
        let configs = [tier(json!({"profile": profile}), json!({}))];
        f.bounds(&configs).unwrap().broad
    };
    assert!(broad(json!({"worker": "strict"})));
    assert!(!broad(json!({"worker": "strict", "head": "strict"})));
    assert!(!broad(json!({"worker": "strict", "head": "off"})));
}

#[test]
fn host_lane_project_strict_modes_keep_the_user_broad_write_bound() {
    let f = Fixture::new();
    let configs = [
        tier(
            json!({"profile": {"head": "standard", "worker": "standard"}}),
            json!({}),
        ),
        ConfigTier {
            tier: "project".into(),
            source: "project settings".into(),
            doc: json!({"sandbox": {"profile": {"head": "strict", "worker": "strict"}}})
                .to_string(),
        },
    ];
    let effective = resolve_sandbox_for_all_harnesses(&configs, ConfigMode::Standalone).unwrap();
    assert!(effective.iter().all(|(_, sandbox)| {
        sandbox.profile.head == SandboxMode::Strict && sandbox.profile.worker == SandboxMode::Strict
    }));
    assert!(
        f.bounds(&configs).unwrap().broad,
        "the project is strict, but other projects can still use the user's standard profile"
    );
}

#[test]
fn enumerates_all_saved_writes_without_backfill_or_profile_setup() {
    let f = Fixture::new();
    let foreign = f.root.join("other-project");
    let folder = foreign.join("write-subtree");
    let file = foreign.join("exact-file");
    let read = foreign.join("read-only");
    let remote = f.root.join("remote");
    let scope = access_grants::ScopeKey {
        owner: "other-owner".into(),
        scope_ref: "other-project".into(),
        epoch: 1,
    };
    access_grants::register_scope(
        &f.db,
        &scope,
        None,
        &Config {
            project_root: Some(foreign.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    access_grants::register_agent(&f.db, &scope, "other-agent", true).unwrap();
    for (path, operation, kind) in [
        (&folder, AccessOperation::Write, GrantKind::Subtree),
        (&file, AccessOperation::Write, GrantKind::File),
        (&read, AccessOperation::Read, GrantKind::Subtree),
    ] {
        access_grants::insert(
            &f.db,
            &scope,
            &AccessGrant {
                path: path.clone(),
                kind,
                operation,
            },
        )
        .unwrap();
    }
    f.db.execute(
        "UPDATE access_grants SET grant_id=NULL,granted_at_ms=NULL",
        [],
    )
    .unwrap();
    assert_eq!(
        f.db.query_row(
            "SELECT count(*) FROM access_grants WHERE grant_id IS NULL",
            [],
            |row| row.get::<_, u32>(0)
        )
        .unwrap(),
        3
    );
    let remote_key = remote_grant_rows::Key {
        pairing_id: "pair".into(),
        caller_id: "remote-user".into(),
        project_id: "remote-project".into(),
        root_kind: "path",
        root_key: "remote-root".into(),
    };
    remote_grant_rows::save(
        &f.db,
        &remote_key,
        remote.to_str().unwrap(),
        remote_grant_rows::Mode::ReadWrite,
        "remote",
        "remote-card",
    )
    .unwrap();
    // Saving a remote grant can allocate ids; make the legacy local row
    // condition explicit immediately before checking the read-only projection.
    f.db.execute(
        "UPDATE access_grants SET grant_id=NULL,granted_at_ms=NULL",
        [],
    )
    .unwrap();
    let before = f.db.total_changes();
    let cargo = f.home.join(".cargo");
    fs::create_dir(&cargo).unwrap();
    let target = f.root.join("not-created-target");
    fs::write(
        cargo.join("config.toml"),
        format!("[build]\ntarget-dir = '{}'\n", target.display()),
    )
    .unwrap();
    let configs = [tier(
        json!({"profile":{"worker":"strict","head":"strict"},"read_deny":[folder]}),
        json!({}),
    )];
    let bounds = f.bounds(&configs).unwrap();
    assert!(!bounds.broad);
    assert!(bounds.trees.contains(&folder) && bounds.trees.contains(&remote));
    assert!(bounds.files.contains(&file));
    assert!(!bounds.trees.contains(&read));
    assert!(bounds.trees.contains(&target));
    assert!(!target.exists() && !f.storage.exists());
    assert_eq!(
        fs::read_dir(&f.home).unwrap().count(),
        1,
        "no canary or cache created"
    );
    assert_eq!(
        fs::read_dir(cargo).unwrap().count(),
        1,
        "no lock or registry created"
    );
    assert_eq!(
        f.db.total_changes(),
        before,
        "no side-effecting row backfill"
    );
}

#[test]
fn reads_worktree_registrations_and_refuses_an_unreadable_roster() {
    let f = Fixture::new();
    let git = f.project.join(".git");
    let registration = git.join("worktrees/linked");
    let linked = f.root.join("linked");
    fs::create_dir_all(&registration).unwrap();
    fs::create_dir(&linked).unwrap();
    fs::write(
        registration.join("gitdir"),
        linked.join(".git").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    let configs = [tier(
        json!({"profile":{"worker":"strict","head":"strict"}}),
        json!({}),
    )];
    let bounds = f.bounds(&configs).unwrap();
    assert!(bounds.trees.contains(&linked));
    assert!(bounds.trees.contains(&git.join("objects")));
    fs::remove_file(registration.join("gitdir")).unwrap();
    assert!(f.bounds(&configs).is_err());
}

#[test]
fn bounds_include_task_artifacts_and_linux_settings_without_a_backend_probe() {
    let f = Fixture::new();
    let artifact = f.storage.join("mcp--not-in-config/bash-tasks");
    fs::create_dir_all(&artifact).unwrap();
    let xdg = f.root.join("xdg");
    let configs = [tier(
        json!({"profile":{"worker":"strict","head":"strict"}}),
        json!({}),
    )];
    let derive = |bwrap_path: &str| {
        derive_with_home(f.inputs(&configs, &f.saved()), &f.home, |name| match name {
            "XDG_CONFIG_HOME" => Some(xdg.clone()),
            "PATH" => Some(PathBuf::from(bwrap_path)),
            _ => None,
        })
        .unwrap()
    };
    let bounds = derive("/usr/bin");
    assert_eq!(bounds, derive("/no-bwrap"));
    assert!(bounds.task_roots.contains(&artifact));
    assert!(bounds.trees.contains(&xdg.join("cortexkit")));
    assert!(!xdg.exists());
}

#[test]
fn refuses_a_managed_shim_even_when_its_canonical_target_is_protected() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{
        analyze_for_project, NotProvable, ProgramRefusal,
    };
    let f = Fixture::new();
    let task_shims = f
        .storage
        .join("bash-tasks/session/task/io/startup-image/shims");
    let legacy_shims = f.storage.join("shims");
    for (shims, expected) in [
        (task_shims, ProgramRefusal::AgentWritable),
        (legacy_shims, ProgramRefusal::PinOrTaskImage),
    ] {
        fs::create_dir_all(&shims).unwrap();
        std::os::unix::fs::symlink("/bin/ls", shims.join("gh")).unwrap();
        let configs = [tier(
            json!({"profile":{"head":"strict","worker":"strict"}}),
            json!({}),
        )];
        let environment =
            std::collections::BTreeMap::from([("PATH".into(), shims.into_os_string())]);
        let result = analyze_for_project(
            "gh",
            BashShell::Bash,
            Path::new("/bin/bash"),
            &f.project,
            &environment,
            f.inputs(&configs, &f.saved()),
        );
        assert_eq!(result, Err(NotProvable::ProgramPolicy(expected)));
    }
}

#[test]
fn refuses_a_launch_path_folder_the_agent_can_change() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{
        analyze_for_project, NotProvable, ProgramRefusal,
    };
    use std::ffi::OsString;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let f = Fixture::new();
    let configs = [tier(
        json!({"profile":{"head":"strict","worker":"strict"}}),
        json!({}),
    )];
    // An installed tool outside every write bound.
    let outside = f.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::copy("/bin/ls", outside.join("tool")).unwrap();
    fs::set_permissions(outside.join("tool"), fs::Permissions::from_mode(0o555)).unwrap();
    let venv = f.project.join(".venv/bin");
    fs::create_dir_all(&venv).unwrap();
    let link = f.project.join("tools-link");
    symlink(&outside, &link).unwrap();
    let analyze = |path: OsString| {
        analyze_for_project(
            "tool",
            BashShell::Bash,
            Path::new("/bin/bash"),
            &f.project,
            &std::collections::BTreeMap::from([("PATH".into(), path)]),
            f.inputs(&configs, &f.saved()),
        )
    };
    let join = |entries: &[&Path]| std::env::join_paths(entries).unwrap();
    assert!(analyze(outside.clone().into_os_string()).is_ok());
    // A folder that does not exist and that the agent cannot create is inert.
    assert!(analyze(join(&[&f.root.join("missing"), &outside])).is_ok());
    let writable = Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
    for path in [
        join(&[&venv, &outside]),
        join(&[&outside, &venv]),
        join(&[&f.project.join("not-yet-created"), &outside]),
        // The link itself lies in the project, so the agent can repoint it.
        join(&[&link, &outside]),
    ] {
        assert_eq!(analyze(path.clone()), writable, "{path:?}");
    }
    for relative in [".", "", "bin"] {
        let path = format!("{}:{relative}", outside.display());
        assert_eq!(
            analyze(path.clone().into()),
            Err(NotProvable::RelativePathEntry),
            "{path:?}"
        );
    }
}

#[test]
#[ignore = "requires a built aft launcher and working native sandbox"]
fn host_lane_native_writability_uses_configured_levels() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{
        analyze_for_project, NotProvable, ProgramRefusal,
    };
    use crate::sandbox_spawn::policy_fixture::SandboxFixture;
    use crate::sandbox_spawn::AuthenticatedPrincipal;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    let launcher = PathBuf::from(
        std::env::var_os("AFT_TEST_HOST_LANE_AFT")
            .expect("set AFT_TEST_HOST_LANE_AFT to the built launcher"),
    )
    .canonicalize()
    .unwrap();
    let f = Fixture::new();
    let allowed = f.root.join("extra-write-root");
    let outside = f.root.join("outside");
    let other = f.root.join("other-harness");
    let jail = f.root.join("worker-target");
    let granted = f.root.join("saved-grant");
    let deny = f.project.join(".cortexkit");
    let allowed_tool = allowed.join("tool");
    let outside_tool = outside.join("tool");
    let task_io = f
        .storage
        .join("bash-tasks/session/bash-0123456789abcdef/io");
    for folder in [&allowed, &outside, &other, &jail, &granted, &deny, &task_io] {
        fs::create_dir_all(folder).unwrap();
    }
    for folder in [&allowed, &outside, &other, &jail, &granted, &deny] {
        let path = folder.join("tool");
        fs::copy("/bin/ls", &path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let alias = allowed.join("alias");
    symlink(&outside_tool, &alias).unwrap();
    let cargo = f.root.join(".cargo");
    fs::create_dir(&cargo).unwrap();
    fs::write(
        cargo.join("config.toml"),
        format!("[build]\ntarget-dir = '{}'\n", jail.display()),
    )
    .unwrap();
    let scope = access_grants::ScopeKey {
        owner: "other-owner".into(),
        scope_ref: "other-scope".into(),
        epoch: 1,
    };
    access_grants::register_scope(
        &f.db,
        &scope,
        None,
        &Config {
            project_root: Some(granted.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    access_grants::register_agent(&f.db, &scope, "other-agent", true).unwrap();
    access_grants::insert(
        &f.db,
        &scope,
        &AccessGrant {
            path: granted.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        },
    )
    .unwrap();
    for mode in ["strict", "standard", "credentials"] {
        let tiers = [tier(
            json!({"profile":{"head":mode,"worker":"strict"},"write_allow":[allowed]}),
            json!({"pi":{"sandbox":{"write_allow":[other]}}}),
        )];
        let resolved = aft_base::config_resolve::resolve_config(&tiers);
        assert!(resolved.warnings.is_empty() && resolved.errors.is_empty());
        let ctx = SandboxFixture::new(Config {
            project_root: Some(f.project.clone()),
            storage_dir: Some(f.storage.clone()),
            ..resolved.config
        });
        let principal = AuthenticatedPrincipal::FirstParty;
        let level = super::super::effective_sandbox_mode(&ctx, &principal);
        assert_eq!(level.as_str(), mode);
        let profile =
            super::super::build_native_profile(&ctx, &principal, &task_io, level).unwrap();
        let quoted = |path: &Path| format!("'{}'", path.display());
        let check = |command: &str| {
            analyze_for_project(
                command,
                BashShell::Bash,
                Path::new("/bin/bash"),
                &f.project,
                &BTreeMap::new(),
                f.inputs(&tiers, &f.saved()),
            )
        };
        let output = Command::new(&launcher)
            .current_dir(&f.project)
            .args(["sandbox-launch", "--profile-json", &serde_json::to_string(&profile).unwrap(), "--", "/bin/bash", "-c",
                "printf allow > \"$1/marker\" || exit 74; if (printf probe > \"$2/marker\") 2>/dev/null; then printf outside-allowed; else printf outside-denied; fi",
                "writability-oracle"])
            .args([&allowed, &outside]).output().unwrap();
        let _ = super::super::cleanup_task_temp_dir(&profile.temp_dir);
        assert!(output.status.success(), "{mode} native launch: {output:?}");
        #[cfg(target_os = "linux")]
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("profile={mode} backend=bwrap")),
            "not bubblewrap: {output:?}"
        );
        assert_eq!(fs::read(allowed.join("marker")).unwrap(), b"allow");
        assert_eq!(
            output.stdout,
            if level == SandboxMode::Strict {
                b"outside-denied".as_slice()
            } else {
                b"outside-allowed".as_slice()
            }
        );
        assert!(
            check("/bin/ls").is_ok(),
            "root-owned command and launch shell: {mode}"
        );
        assert_eq!(
            check(&quoted(&allowed_tool)),
            Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
        );
        if level == SandboxMode::Strict {
            assert!(check(&quoted(&outside_tool)).is_ok());
            let refusal = Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
            for folder in [&other, &jail, &granted, &deny] {
                assert_eq!(
                    check(&quoted(&folder.join("tool"))),
                    refusal,
                    "{}",
                    folder.display()
                );
            }
            assert_eq!(
                check(&format!("{}; {}", quoted(&outside_tool), quoted(&alias))),
                refusal
            );
            let early = allowed.join("early-path");
            fs::create_dir(&early).unwrap();
            let path = BTreeMap::from([(
                "PATH".into(),
                std::env::join_paths([&early, &outside]).unwrap(),
            )]);
            // An earlier writable PATH entry, with the program found later.
            assert_eq!(
                analyze_for_project(
                    "tool",
                    BashShell::Bash,
                    Path::new("/bin/bash"),
                    &f.project,
                    &path,
                    f.inputs(&tiers, &f.saved())
                ),
                refusal
            );
            let second_link = allowed.join("second-link");
            fs::hard_link(&outside_tool, &second_link).unwrap();
            assert_eq!(check(&quoted(&outside_tool)), refusal);
            fs::remove_file(second_link).unwrap();

            let other_broad = [tier(
                json!({"profile":{"head":"strict","worker":"strict"}}),
                json!({"pi":{"sandbox":{"profile":{"head":"credentials"}}}}),
            )];
            assert_eq!(
                analyze_for_project(
                    &quoted(&outside_tool),
                    BashShell::Bash,
                    Path::new("/bin/bash"),
                    &f.project,
                    &BTreeMap::new(),
                    f.inputs(&other_broad, &f.saved())
                ),
                refusal
            );
        } else {
            assert_eq!(
                check(&quoted(&outside_tool)),
                Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
            );
        }
    }
}

#[test]
fn refuses_programs_and_path_folders_under_any_project_aft_knows_of() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{
        analyze_for_project, NotProvable, ProgramRefusal,
    };
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    let mut f = Fixture::new();
    let configs = [tier(
        json!({"profile":{"head":"strict","worker":"strict"}}),
        json!({}),
    )];
    let install = |folder: &Path| {
        fs::create_dir_all(folder).unwrap();
        fs::copy("/bin/ls", folder.join("tool")).unwrap();
        fs::set_permissions(folder.join("tool"), fs::Permissions::from_mode(0o555)).unwrap();
    };
    // Another project bound in this process, and a worktree registered to it.
    let bound = f.root.join("bound-project");
    let linked = f.root.join("bound-worktree");
    let registration = bound.join(".git/worktrees/linked");
    fs::create_dir_all(&registration).unwrap();
    fs::write(
        registration.join("gitdir"),
        linked.join(".git").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    // Projects the database records: a saved program grant's root and a
    // standing root. Neither is bound in this process.
    let granted = f.root.join("granted-project");
    let standing = f.root.join("standing-project");
    for folder in [&bound, &linked, &granted, &standing] {
        install(&folder.join("bin"));
    }
    let outside = f.root.join("outside");
    install(&outside);
    f.db.execute(
        "INSERT INTO program_grants(id,project_root,worktrees,programs,granted_at_ms,card_ref,
             scope_owner,scope_ref,scope_epoch,worker)
         VALUES ('aftg_000000000000000000000000',?1,'[]','[]',1,'el','o','r','1',0)",
        [granted.to_str().unwrap()],
    )
    .unwrap();
    f.db.execute(
        "INSERT INTO standing_roots(literal_path,resolved_target) VALUES ('~/standing',?1)",
        [standing.to_str().unwrap()],
    )
    .unwrap();
    let analyze = |f: &Fixture, command: &str, path: Option<&Path>| {
        let environment = path
            .map(|path| BTreeMap::from([("PATH".into(), path.as_os_str().to_owned())]))
            .unwrap_or_default();
        analyze_for_project(
            command,
            BashShell::Bash,
            Path::new("/bin/bash"),
            &f.project,
            &environment,
            f.inputs(&configs, &f.saved()),
        )
    };
    let quoted = |path: &Path| format!("'{}'", path.join("tool").display());
    assert!(analyze(&f, &quoted(&outside), None).is_ok());
    f.known_roots = vec![bound.clone()];
    let refusal = Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable));
    for folder in [&bound, &linked, &granted, &standing] {
        let bin = folder.join("bin");
        assert_eq!(analyze(&f, &quoted(&bin), None), refusal, "{bin:?}");
        assert_eq!(
            analyze(&f, &quoted(&outside), Some(&bin)),
            refusal,
            "PATH {bin:?}"
        );
    }
    assert!(analyze(&f, &quoted(&outside), Some(&outside)).is_ok());
}

#[test]
fn host_lane_bounds_read_each_repository_registry_once() {
    let mut f = Fixture::new();
    let registry = f.project.join(".git/worktrees");
    let linked = |name: &str| f.root.join(name);
    let names = (0..8).map(|index| format!("tree-{index}"));
    let names = names.collect::<Vec<_>>();
    for name in &names {
        let registration = registry.join(name);
        fs::create_dir_all(&registration).unwrap();
        fs::create_dir(linked(name)).unwrap();
        fs::write(registration.join("commondir"), "../..\n").unwrap();
        fs::write(
            registration.join("gitdir"),
            linked(name).join(".git").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        fs::write(
            linked(name).join(".git"),
            format!("gitdir: {}\n", registration.display()),
        )
        .unwrap();
    }
    // Every worktree is bound here and recorded in the database, one of them
    // under a second spelling, next to a recorded folder that is gone.
    let alias = f.root.join("alias");
    std::os::unix::fs::symlink(linked("tree-0"), &alias).unwrap();
    let gone = f.root.join("gone");
    f.known_roots = names.iter().map(|name| linked(name)).collect();
    for root in f.known_roots.iter().chain([&alias, &gone]) {
        f.db.execute(
            "INSERT INTO standing_roots(literal_path,resolved_target) VALUES (?1,?1)",
            [root.to_str().unwrap()],
        )
        .unwrap();
    }
    let configs = [tier(
        json!({"profile":{"head":"strict","worker":"strict"}}),
        json!({}),
    )];
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let bounds = {
        let reads = reads.clone();
        registration_reads::with_observer(
            move |_| reads.set(reads.get() + 1),
            || f.bounds(&configs).unwrap(),
        )
    };
    for name in &names {
        assert!(bounds.trees.contains(&linked(name)));
        assert!(bounds.trees.contains(&registry.join(name)));
    }
    assert!(bounds.trees.contains(&f.project));
    assert!(bounds.trees.contains(&gone), "a missing root still counts");
    assert_eq!(reads.get(), 8, "registrations read for eight worktrees");
    let mut trees = bounds.trees.clone();
    trees.sort_unstable();
    trees.dedup();
    assert_eq!(trees.len(), bounds.trees.len(), "repeated write bounds");
}
