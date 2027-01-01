#![cfg(unix)]

#[allow(dead_code)]
mod github_fixture;
mod npm_fixture;

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aft_lsp_install::github::{GithubInstallOptions, GithubInstaller, GithubOutcome};
use aft_lsp_install::lock::InstallLock;
use aft_lsp_install::npm_run::{NpmInstaller, NpmOutcome};
use aft_lsp_install::npm_select::{self, NpmCandidate};
use aft_lsp_install::registry::Registry;
use aft_lsp_install::tables::server;
use aft_lsp_install::validate::{CacheStatus, NpmMetadata};
use aft_lsp_install::version::VersionCheck;
use chrono::TimeDelta;
use github_fixture::{Fixture, Reply, API, UNLISTED};
use npm_fixture::*;
use sha2::{Digest, Sha256};

const PACKAGE_URL: &str = "/typescript-language-server";
const PIN: &str = "1.2.3";

#[tokio::test]
async fn npm_identity_fallback_installs_under_anchor_and_stamps_binary() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let ancestor = root.join("package.json");
    fs::write(&ancestor, b"{\"name\":\"ancestor\"}\n").unwrap();
    let preferred = root.join("wrapper");
    executable(&preferred, "touch preferred-was-run; exit 92");
    let preferred = NpmCandidate {
        command: preferred,
        bin_dir: root.to_owned(),
    };
    let fallback = real_layout(&root.join("real"), "7.0.0", INSTALL_BODY);
    let installer = offline(vec![preferred.clone(), preferred, fallback]);
    let validator = validator(root);
    let spec = server("typescript").unwrap();
    let paths = validator.paths();
    let result = installer
        .install(&validator, spec, options(Some(PIN)), || false, || {})
        .await
        .unwrap();
    let NpmOutcome::Installed {
        install,
        recheck_at: None,
    } = result
    else {
        panic!("{result:?}")
    };
    assert_eq!(install.version, PIN);
    assert_eq!(install.folder, paths.npm_bin(PKG));
    assert_eq!(fs::read(install.folder.join(PKG)).unwrap(), PAYLOAD);
    assert_eq!(fs::read(&ancestor).unwrap(), b"{\"name\":\"ancestor\"}\n");
    assert!(!root.join("node_modules").exists());
    assert!(!paths.package(PKG).join("preferred-was-run").exists());
    assert!(!paths.version_check(PKG).exists());
    assert_eq!(
        fs::read_to_string(paths.package(PKG).join("install.log")).unwrap(),
        "install --no-save --ignore-scripts --silent typescript-language-server@1.2.3\n"
    );
    let meta = NpmMetadata::read(&paths.package(PKG)).unwrap();
    assert_eq!(
        meta.sha256.unwrap(),
        format!("{:x}", Sha256::digest(PAYLOAD))
    );
    assert!(matches!(
        validator
            .validate(spec, HOST, Some(PIN), now(), || false)
            .await
            .unwrap(),
        CacheStatus::Hit(_)
    ));
}

#[tokio::test]
async fn npm_shim_bypasses_batch_file_and_runs_adjacent_node_with_declared_cli() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("node");
    fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let body = format!(
        "test \"$1\" = '{}'\nshift\n{INSTALL_BODY}",
        root.join("node_modules/npm/bin/npm-cli.js").display()
    );
    let shim = shim_layout(&root, &body);
    // Both Windows shim suffixes take the Node path even in a Unix fixture.
    let bat = root.join("npm.bat");
    fs::copy(&shim.command, &bat).unwrap();
    for candidate in [
        shim,
        NpmCandidate {
            command: bat,
            bin_dir: root.clone(),
        },
    ] {
        let selected = npm_select::select(&[candidate.clone()], || false).unwrap();
        assert_eq!(selected.command, root.join("node.exe"));
        let cache = tempfile::tempdir().unwrap();
        let result = offline(vec![candidate])
            .install(
                &validator(cache.path()),
                server("typescript").unwrap(),
                options(Some(PIN)),
                || false,
                || {},
            )
            .await
            .unwrap();
        assert!(matches!(result, NpmOutcome::Installed { .. }), "{result:?}");
    }
}

#[tokio::test]
async fn npm_old_and_non_npm_candidates_are_refused_with_preferred_reason() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let old = real_layout(&root.join("old"), "6.2.1", "exit 93");
    let good = real_layout(&root.join("valid"), "8.0.0", "exit 94");
    let wrong = good
        .command
        .canonicalize()
        .unwrap()
        .with_file_name("not-the-cli");
    executable(&wrong, "exit 95");
    let wrong = NpmCandidate {
        command: wrong,
        bin_dir: good.bin_dir,
    };
    for (preferred, fallback, reason) in [
        (
            old.clone(),
            wrong.clone(),
            "old npm: 6.2.1 (requires npm 7 or newer)",
        ),
        (wrong, old, "not npm: command is not npm's declared CLI"),
    ] {
        let expected = format!("AFT can't install language servers with the npm at {} ({reason}). Put a real npm 7 or newer first on PATH; pinning a server version won't help.", preferred.command.display());
        let result = offline(vec![preferred, fallback])
            .install(
                &validator(root),
                server("typescript").unwrap(),
                options(Some(PIN)),
                || false,
                || {},
            )
            .await
            .unwrap();
        assert!(matches!(result, NpmOutcome::Skipped { reason } if reason == expected));
    }
    assert!(!validator(root)
        .paths()
        .package(PKG)
        .join("package.json")
        .exists());
}

#[tokio::test]
async fn npm_registry_redirects_restrict_scheme_host_and_count() {
    let mut fixture = Fixture::new().await;
    let registry = Registry::new(
        fixture.client.clone(),
        format!("https://{API}/registry").parse().unwrap(),
    )
    .unwrap();
    for (count, rejection) in [(5, None), (6, Some("too many"))] {
        let registry = registry.clone();
        let task = tokio::spawn(async move { registry.probe("@scope/name", &|| false).await });
        let mut path = "/registry/@scope%2Fname".to_owned();
        for hop in 0..count {
            let next = format!("/hop-{hop}");
            let request = fixture.next(&path).await;
            assert_eq!(request.headers["accept"], "application/json");
            request.respond(Reply::redirect(&next));
            path = next;
        }
        if let Some(rejection) = rejection {
            assert!(task
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains(rejection));
        } else {
            fixture
                .next(&path)
                .await
                .respond(Reply::ok(br#"{"time":{}}"#.to_vec()));
            assert_eq!(
                task.await.unwrap().unwrap(),
                serde_json::json!({"time": {}})
            );
        }
        fixture.assert_no_request();
    }
    for destination in [
        format!("https://{UNLISTED}/off-host"),
        format!("http://{API}/downgrade"),
    ] {
        let registry = registry.clone();
        let task = tokio::spawn(async move { registry.probe("@scope/name", &|| false).await });
        fixture
            .next("/registry/@scope%2Fname")
            .await
            .respond(Reply::redirect(&destination));
        assert!(task
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("must use HTTPS on the registry host"));
        fixture.assert_no_request();
    }
}

#[tokio::test]
async fn npm_registry_deadline_covers_redirect_and_stalled_body() {
    let mut fixture = Fixture::new().await;
    let registry = Registry::new(
        fixture.client.clone(),
        format!("https://{API}").parse().unwrap(),
    )
    .unwrap();
    let task = tokio::spawn(async move { registry.probe(PKG, &|| false).await });
    let request = fixture.next(PACKAGE_URL).await;
    shift_clock(7).await;
    request.respond(Reply::redirect("/late-body"));
    let (started, sent) = tokio::sync::oneshot::channel();
    let (closed, stopped) = tokio::sync::oneshot::channel();
    fixture
        .next("/late-body")
        .await
        .respond(Reply::Stall { started, closed });
    sent.await.unwrap();
    shift_clock(4).await;
    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("10 s"));
    tokio::time::timeout(Duration::from_secs(1), stopped)
        .await
        .unwrap()
        .unwrap();
}

async fn shift_clock(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn npm_empty_candidates_do_not_block_github_install() {
    let mut fixture = Fixture::new().await;
    let temp = tempfile::tempdir().unwrap();
    let validator = validator(temp.path());
    let npm = installer(&fixture, vec![]);
    let result = npm
        .install(
            &validator,
            server("typescript").unwrap(),
            options(None),
            || false,
            || {},
        )
        .await
        .unwrap();
    assert!(
        matches!(result, NpmOutcome::Skipped { reason } if reason == "npm not found on PATH or known locations")
    );
    assert!(!validator.paths().package(PKG).exists());
    fixture.assert_no_request();

    let github = GithubInstaller::new(fixture.client.clone(), None).unwrap();
    let asset_host = github_fixture::ASSET;
    let job = github.install(
        validator.paths(),
        server("texlab").unwrap(),
        GithubInstallOptions {
            host: HOST,
            pin: Some("v1"),
            grace_days: 7,
            now: &now,
        },
        || false,
        || {},
    );
    let serve = async {
        fixture.next("/repos/latex-lsp/texlab/releases/tags/v1").await.respond(Reply::ok(serde_json::json!({
            "tag_name": "v1",
            "assets": [{"name": "texlab-x86_64-linux.tar.gz", "browser_download_url": format!("https://{asset_host}/texlab")}],
        }).to_string().into_bytes()));
        let payload = b"#!/bin/sh\necho texlab 1\n";
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(payload.len() as u64);
        header.set_cksum();
        archive
            .append_data(&mut header, "texlab", &payload[..])
            .unwrap();
        let bytes = archive.into_inner().unwrap().finish().unwrap();
        fixture.next("/texlab").await.respond(Reply::ok(bytes));
    };
    let (result, ()) = tokio::join!(job, serve);
    let result = result.unwrap();
    assert!(
        matches!(result, GithubOutcome::Installed { .. }),
        "{result:?}"
    );
}

fn installer(fixture: &Fixture, candidates: Vec<NpmCandidate>) -> NpmInstaller {
    NpmInstaller::new(
        fixture.client.clone(),
        format!("https://{API}").parse().unwrap(),
        candidates,
    )
    .unwrap()
}

fn registry_versions() -> Reply {
    Reply::ok(
        br#"{"time":{"1.2.3":"2026-03-01T00:00:00Z","2.0.0":"2026-03-14T00:00:00Z"}}"#.to_vec(),
    )
}

#[tokio::test]
async fn npm_unpinned_uses_eligible_version_cutoff_and_writes_probe_record() {
    let mut fixture = Fixture::new().await;
    let root = tempfile::tempdir().unwrap();
    let body = format!("if test \"$1\" = --version; then echo 10.1.0; exit 0; fi\n{INSTALL_BODY}");
    let installer = installer(
        &fixture,
        vec![real_layout(&root.path().join("npm"), "10.1.0", &body)],
    );
    let validator = validator(root.path());
    let install = installer.install(
        &validator,
        server("typescript").unwrap(),
        options(None),
        || false,
        || {},
    );
    let reply = async {
        fixture.next(PACKAGE_URL).await.respond(registry_versions());
    };
    let (result, ()) = tokio::join!(install, reply);
    assert!(
        matches!(result.unwrap(), NpmOutcome::Installed { recheck_at: Some(at), .. } if at == now() + TimeDelta::days(7))
    );
    let paths = validator.paths();
    assert_eq!(
        VersionCheck::read(&paths.version_check(PKG)).unwrap(),
        VersionCheck::npm(now(), Some(PIN), 7)
    );
    assert_eq!(fs::read_to_string(paths.package(PKG).join("install.log")).unwrap(),
        "install --no-save --ignore-scripts --silent --before=2026-03-08T00:00:00.000Z typescript-language-server@1.2.3\n");
}

#[tokio::test]
async fn npm_failed_registry_probe_does_not_write_and_keeps_legacy_install() {
    let mut fixture = Fixture::new().await;
    let root = tempfile::tempdir().unwrap();
    let real = real_layout(&root.path().join("npm"), "10.1.0", INSTALL_BODY);
    let validator = validator(root.path());
    let spec = server("typescript").unwrap();
    assert!(matches!(
        offline(vec![real.clone()])
            .install(&validator, spec, options(Some(PIN)), || false, || {})
            .await
            .unwrap(),
        NpmOutcome::Installed { .. }
    ));
    let version_path = validator.paths().version_check(PKG);
    let legacy = VersionCheck {
        grace_days: None,
        ..VersionCheck::npm(now(), Some(PIN), 7)
    };
    legacy.write(&version_path).unwrap();
    let old = fs::read(&version_path).unwrap();
    let installer = installer(&fixture, vec![real]);
    let no_write = |_: &std::path::Path, _: &VersionCheck| panic!("failed probe wrote a check");
    for check in [Some(old.as_slice()), None] {
        if check.is_none() {
            fs::remove_file(&version_path).unwrap();
        }
        let install = installer.install(
            &validator,
            spec,
            aft_lsp_install::npm_run::NpmInstallOptions {
                write_version_check: &no_write,
                ..options(None)
            },
            || false,
            || {},
        );
        let reply = async {
            fixture.next(PACKAGE_URL).await.respond(Reply::missing());
        };
        let (result, ()) = tokio::join!(install, reply);
        let NpmOutcome::Failed { reason, .. } = result.unwrap() else {
            panic!("expected a failed registry probe")
        };
        assert!(reason.contains("registry probe failed"));
        assert_eq!(
            reason.contains("keeping the previously validated install"),
            check.is_some()
        );
        assert_eq!(fs::read(&version_path).ok().as_deref(), check);
    }
    assert_eq!(
        fs::read_to_string(validator.paths().package(PKG).join("install.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(matches!(
        validator
            .validate(spec, HOST, None, now(), || false)
            .await
            .unwrap(),
        CacheStatus::Hit(_)
    ));
}

#[tokio::test]
async fn npm_cutoff_failed_probe_uses_selected_command() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let preferred = root.join("not-npm");
    executable(&preferred, "exit 90");
    let genuine = real_layout(
        &root.join("genuine"),
        "10.0.0",
        "test \"$1\" = --version; exit 1",
    );
    let command = genuine.command.canonicalize().unwrap();
    let validator = validator(root);
    VersionCheck::npm(now(), Some(PIN), 7)
        .write(&validator.paths().version_check(PKG))
        .unwrap();
    let result = offline(vec![
        NpmCandidate {
            command: preferred,
            bin_dir: root.to_owned(),
        },
        genuine,
    ])
    .install(
        &validator,
        server("typescript").unwrap(),
        options(None),
        || false,
        || {},
    )
    .await
    .unwrap();
    let expected = format!("AFT can't install language servers with the npm at {} (probe failed: cannot verify publication-cutoff support). Put a real npm 7 or newer first on PATH; pinning a server version won't help.", command.display());
    assert!(
        matches!(result, NpmOutcome::Failed { reason, retry_at: Some(at) } if reason == expected && at == now() + TimeDelta::minutes(5))
    );
    assert!(!validator.paths().package(PKG).join("package.json").exists());
}

#[tokio::test]
async fn npm_success_waits_for_process_group_to_empty() {
    check_npm_group_drain(true).await;
}

#[tokio::test]
async fn npm_success_fails_and_terminates_a_group_that_does_not_empty() {
    check_npm_group_drain(false).await;
}

async fn check_npm_group_drain(release_group_member: bool) {
    let temp = tempfile::tempdir().unwrap();
    let body = format!(
        r#"{INSTALL_BODY}
(
    trap ': > group-member-terminated; exit 0' TERM
    : > group-member-started
    attempts=0
    while ! test -f release-group-member; do
        attempts=$((attempts + 1))
        test "$attempts" -lt 400 || exit 1
        sleep 0.02
    done
    : > group-member-finished
) &
while ! test -f group-member-started; do sleep 0.02; done
printf '%s\n' "$$" > leader-pid
: > leader-exiting
"#
    );
    let installer = offline(vec![real_layout(&temp.path().join("npm"), "10.0.0", &body)]);
    let validator = validator(temp.path());
    let paths = validator.paths().clone();
    let dir = paths.package(PKG);
    let task = tokio::spawn(async move {
        installer
            .install(
                &validator,
                server("typescript").unwrap(),
                options(Some(PIN)),
                || false,
                || {},
            )
            .await
    });
    // Keep a group member alive after npm exits. Its unreaped leader must
    // still pin the group number while the installer can signal the group.
    await_file(&dir.join("leader-exiting")).await;
    let pid = fs::read_to_string(dir.join("leader-pid"))
        .unwrap()
        .trim()
        .parse::<libc::pid_t>()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !aft_base::process::process_group_identities(pid)
            .is_ok_and(|members| !members.iter().any(|member| member.pid == pid as u32))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("npm leader did not exit");
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "leader reaped before group drained"
    );
    let lock_still_held = InstallLock::try_acquire(&paths, PKG, now())
        .unwrap()
        .is_none();
    if release_group_member {
        fs::write(dir.join("release-group-member"), b"").unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if release_group_member {
        assert!(matches!(result, NpmOutcome::Installed { .. }), "{result:?}");
        assert!(dir.join("group-member-finished").is_file());
    } else {
        assert!(
            matches!(&result, NpmOutcome::Failed { retry_at: None, reason } if reason == "npm install exited before its process group"),
            "{result:?}"
        );
        assert!(dir.join("group-member-terminated").is_file());
    }
    assert!(lock_still_held);
    assert!(aft_base::process::process_group_is_clean(pid));
    assert!(!paths.install_lock(PKG).exists());
}

// Announce worker startup only after both TERM traps are installed; use shell
// redirections so the startup marker cannot outlive a killed `touch` process.
const SLOW_EXIT: &str = r#"
(
    trap ': > worker-exited; exit 0' TERM
    while ! test -f parent-ready; do sleep 0.02; done
    : > worker-started
    while :; do sleep 0.02; done
) &
worker=$!
trap ': > terminating; wait "$worker"; while ! test -f release; do sleep 0.02; done; exit 1' TERM
: > parent-ready
wait "$worker"
"#;

#[tokio::test]
async fn npm_deadline_terminates_tree_before_releasing_lock() {
    let temp = tempfile::tempdir().unwrap();
    let installer = offline(vec![real_layout(
        &temp.path().join("npm"),
        "10.0.0",
        SLOW_EXIT,
    )]);
    let validator = validator(temp.path());
    let paths = validator.paths().clone();
    let dir = paths.package(PKG);
    let task = tokio::spawn(async move {
        installer
            .install(
                &validator,
                server("typescript").unwrap(),
                options(Some(PIN)),
                || false,
                || {},
            )
            .await
    });
    await_file(&dir.join("worker-started")).await;
    // A slow download still runs after 14 minutes; one more ends it.
    shift_clock(14 * 60).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!dir.join("terminating").exists());
    shift_clock(60).await;
    await_file(&dir.join("terminating")).await;
    await_file(&dir.join("worker-exited")).await;
    assert!(InstallLock::try_acquire(&paths, PKG, now())
        .unwrap()
        .is_none());
    fs::write(dir.join("release"), b"").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(7), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, NpmOutcome::Failed { reason, .. } if reason == "npm install exceeded its 15-minute deadline")
    );
    assert!(!paths.install_lock(PKG).exists());
    assert!(InstallLock::try_acquire(&paths, PKG, now())
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn npm_cancel_after_probe_preserves_written_and_existing_records() {
    let mut fixture = Fixture::new().await;
    let temp = tempfile::tempdir().unwrap();
    let body = format!("if test \"$1\" = --version; then echo 10.1.0; exit 0; fi\n{SLOW_EXIT}");
    let installer = installer(
        &fixture,
        vec![real_layout(&temp.path().join("npm"), "10.0.0", &body)],
    );
    let validator = Arc::new(validator(temp.path()));
    let check = validator.paths().version_check(PKG);
    let dir = validator.paths().package(PKG);
    for pinned in [false, true] {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let validator = validator.clone();
        let installer = installer.clone();
        let task = tokio::spawn(async move {
            installer
                .install(
                    &validator,
                    server("typescript").unwrap(),
                    options(pinned.then_some(PIN)),
                    move || stop.load(Ordering::Relaxed),
                    || {},
                )
                .await
        });
        if !pinned {
            fixture.next(PACKAGE_URL).await.respond(registry_versions());
        }
        await_file(&dir.join("worker-started")).await;
        let record = fs::read(&check).unwrap();
        cancelled.store(true, Ordering::Relaxed);
        await_file(&dir.join("terminating")).await;
        await_file(&dir.join("worker-exited")).await;
        fs::write(dir.join("release"), b"").unwrap();
        assert_eq!(
            task.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read(&check).unwrap(), record);
        for marker in [
            "parent-ready",
            "worker-started",
            "worker-exited",
            "terminating",
            "release",
        ] {
            fs::remove_file(dir.join(marker)).unwrap();
        }
    }
}

#[tokio::test]
async fn npm_two_processes_make_one_install_and_valid_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let real = real_layout(&root.join("npm"), "10.0.0", INSTALL_BODY);
    let validator = validator(root);
    let dir = validator.paths().package(PKG);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("gate"), b"").unwrap();
    let worker = |busy: &str| {
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "npm_peer_worker", "--ignored", "--nocapture"])
            .env("AFT_NPM_FIXTURE_ROOT", root)
            .env("AFT_NPM_FIXTURE_COMMAND", &real.command)
            .env("AFT_NPM_FIXTURE_BIN_DIR", &real.bin_dir)
            .env("AFT_NPM_FIXTURE_BUSY", dir.join(busy))
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut owner = worker("owner-busy");
    await_file(&dir.join("install.log")).await;
    let mut peer = worker("peer-busy");
    await_file(&dir.join("peer-busy")).await;
    fs::write(dir.join("release"), b"").unwrap();
    for child in [&mut owner, &mut peer] {
        assert!(tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    assert_eq!(
        fs::read_to_string(dir.join("install.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(
        fs::read(validator.paths().npm_bin(PKG).join(PKG)).unwrap(),
        PAYLOAD
    );
    assert!(matches!(
        validator
            .validate(
                server("typescript").unwrap(),
                HOST,
                Some(PIN),
                now(),
                || false
            )
            .await
            .unwrap(),
        CacheStatus::Hit(_)
    ));
}

#[tokio::test]
#[ignore = "spawned by npm_two_processes_make_one_install_and_valid_metadata"]
async fn npm_peer_worker() {
    let root = PathBuf::from(std::env::var_os("AFT_NPM_FIXTURE_ROOT").unwrap());
    let busy = PathBuf::from(std::env::var_os("AFT_NPM_FIXTURE_BUSY").unwrap());
    let installer = offline(vec![NpmCandidate {
        command: std::env::var_os("AFT_NPM_FIXTURE_COMMAND").unwrap().into(),
        bin_dir: std::env::var_os("AFT_NPM_FIXTURE_BIN_DIR").unwrap().into(),
    }]);
    let validator = validator(&root);
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            match installer
                .install(
                    &validator,
                    server("typescript").unwrap(),
                    options(Some(PIN)),
                    || false,
                    || {},
                )
                .await
                .unwrap()
            {
                NpmOutcome::Installed { .. } | NpmOutcome::Current { .. } => break,
                NpmOutcome::Busy => {
                    fs::write(&busy, b"").unwrap();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                other => panic!("unexpected worker outcome: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
}
