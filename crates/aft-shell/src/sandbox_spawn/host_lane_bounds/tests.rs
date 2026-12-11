use super::*;
use aft_base::config::Config;
use aft_base::config_resolve::{ConfigMode, ConfigTier};
use aft_db::access_policy::{AccessGrant, AccessOperation};
use aft_db::db::{access_grants, run_migrations};
use rusqlite::Connection;
use serde_json::{json, Value};

fn db() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    run_migrations(&mut db).unwrap();
    db
}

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
    db: Connection,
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
        Self {
            _temp: temp,
            root,
            home,
            project,
            storage,
            db: db(),
        }
    }

    fn inputs<'a>(&'a self, tiers: &'a [ConfigTier]) -> ProjectInputs<'a> {
        ProjectInputs {
            project_root: &self.project,
            tiers,
            config_mode: ConfigMode::Standalone,
            storage_root: &self.storage,
            task_roots: &[],
            db: &self.db,
        }
    }

    fn bounds(&self, tiers: &[ConfigTier]) -> io::Result<WriteBounds> {
        derive_with_home(self.inputs(tiers), &self.home, |_| None)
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
        json!({"runner": false}),
    )];
    assert!(f
        .bounds(&warning)
        .unwrap_err()
        .to_string()
        .contains("non-object harness override"));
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
#[ignore = "requires a built aft launcher and working native sandbox"]
fn host_lane_native_writability_uses_configured_levels() {
    use crate::bash_background::BashShell;
    use crate::bash_permissions::host_lane_analyzer::{
        analyze_for_project, NotProvable, ProgramRefusal,
    };
    use crate::sandbox_spawn::policy_fixture::SandboxFixture;
    use crate::sandbox_spawn::AuthenticatedPrincipal;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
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
    let allowed_tool = allowed.join("tool");
    let outside_tool = outside.join("tool");
    let task_io = f
        .storage
        .join("bash-tasks/session/bash-0123456789abcdef/io");
    for folder in [&allowed, &outside, &task_io] {
        fs::create_dir_all(folder).unwrap();
    }
    for path in [&allowed_tool, &outside_tool] {
        fs::copy("/bin/ls", path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    for mode in ["strict", "standard", "credentials"] {
        let tiers = [tier(
            json!({"profile":{"head":mode,"worker":"strict"},"write_allow":[allowed]}),
            json!({}),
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
                f.inputs(&tiers),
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
        } else {
            assert_eq!(
                check(&quoted(&outside_tool)),
                Err(NotProvable::ProgramPolicy(ProgramRefusal::AgentWritable))
            );
        }
    }
}
