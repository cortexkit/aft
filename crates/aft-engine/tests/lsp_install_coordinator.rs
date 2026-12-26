use super::*;
use crate::config::Config;
use crate::lsp_install::{write_cache_fixture, InstallCoordinator, LspInstallerInputs};
use aft_base::lsp_install_state::{InstallerSnapshot, InstallerStateHandle};
#[cfg(unix)]
use aft_lsp_install::cache_paths::FAILED_FILE;
use aft_lsp_install::{
    cache_paths::INSTALLED_FILE,
    digest::DigestCache,
    http,
    lease::PASS_WINDOW,
    lock::InstallLock,
    tables::{server, Host, InstallSource, Layout},
    validate::{GithubMetadata, NpmMetadata, SmokeVerdict},
};
use chrono::{DateTime, Utc};
use std::time::Instant;
use std::{fs, thread};

const NPM: &str = "pyright";
const NPM_BIN: &str = "pyright-langserver";
const REPO: &str = "latex-lsp/texlab";
const TEXLAB: &str = "texlab";

fn now() -> DateTime<Utc> {
    "2026-03-01T00:00:00Z".parse().unwrap()
}

fn clock() -> (Arc<Mutex<DateTime<Utc>>>, Clock) {
    let time = Arc::new(Mutex::new(now()));
    let read = Arc::clone(&time);
    (time, Arc::new(move || *read.lock()))
}

fn wait_for(limit: Duration, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !check() {
        assert!(Instant::now() < deadline, "installer state did not settle");
        thread::sleep(Duration::from_millis(5));
    }
}

fn snapshot(handle: &InstallerStateHandle, ticket: &BindTicket) -> Arc<InstallerSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(15);
    handle.wait_settled(ticket, || Instant::now() < deadline);
    assert!(Instant::now() < deadline, "bind ticket did not settle");
    handle.snapshot()
}

fn project(file: &str) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(file), "fixture\n").unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    (temp, root)
}

fn discovery_coordinator() -> Coordinator {
    Coordinator::new(
        Arc::new(InstallerStateWriter::new()),
        None,
        Installers::default(),
        PASS_WINDOW,
        Arc::new(now),
    )
}

fn bind_root(coordinator: &mut Coordinator, root: &Path) {
    let ticket = coordinator.writer.bind(root.to_owned()).unwrap();
    coordinator.bind(root.to_owned(), ticket);
}

fn unbind_root(coordinator: &mut Coordinator, root: &Path) {
    coordinator.writer.unbind(root);
    coordinator.unbind(root.to_owned());
}

async fn finish_discovery(coordinator: &mut Coordinator) {
    assert_eq!(coordinator.discoveries.len(), 1);
    let (path, result) = coordinator.discoveries.join_next().await.unwrap().unwrap();
    coordinator.discovered(path, result);
    coordinator.drive();
}

#[tokio::test(start_paused = true)]
async fn lsp_install_rebinds_reuse_discovery_until_it_expires() {
    let (_project, root) = project("main.py");
    let mut coordinator = discovery_coordinator();
    bind_root(&mut coordinator, &root);
    finish_discovery(&mut coordinator).await;
    fs::remove_file(root.join("main.py")).unwrap();
    fs::write(root.join("main.ts"), "fixture\n").unwrap();

    for sequence in 1..=5 {
        unbind_root(&mut coordinator, &root);
        let config = Config {
            lsp_auto_install: sequence % 2 == 0,
            ..Config::default()
        };
        coordinator.change_settings(sequence, Settings::from(&config));
        bind_root(&mut coordinator, &root);
        assert!(coordinator.discoveries.is_empty(), "rebind walked the root");
        assert_eq!(coordinator.roots[&root].relevant, HashSet::from(["python"]));
    }

    let tick = Duration::from_secs(1);
    tokio::time::advance(DISCOVERY_TTL - tick).await;
    unbind_root(&mut coordinator, &root);
    bind_root(&mut coordinator, &root);
    assert!(coordinator.discoveries.is_empty());
    unbind_root(&mut coordinator, &root);

    tokio::time::advance(tick).await;
    bind_root(&mut coordinator, &root);
    finish_discovery(&mut coordinator).await;
    let relevant = &coordinator.roots[&root].relevant;
    assert!(relevant.contains("typescript"));
    assert!(!relevant.contains("python"));
}

#[tokio::test(start_paused = true)]
async fn lsp_install_concurrent_binds_share_one_discovery() {
    let (_project, root) = project("main.py");
    let mut coordinator = discovery_coordinator();
    let state = coordinator.writer.handle();

    bind_root(&mut coordinator, &root);
    bind_root(&mut coordinator, &root);
    unbind_root(&mut coordinator, &root);
    bind_root(&mut coordinator, &root);
    coordinator.drive();
    assert!(!state.wait_root_validated(&root, Instant::now()));

    finish_discovery(&mut coordinator).await;
    assert!(state.wait_root_validated(&root, Instant::now()));
    assert_eq!(coordinator.roots[&root].relevant, HashSet::from(["python"]));

    tokio::time::advance(DISCOVERY_TTL).await;
    bind_root(&mut coordinator, &root);
    finish_discovery(&mut coordinator).await;
}

#[tokio::test(start_paused = true)]
async fn lsp_install_discovery_completing_after_unbind_can_be_reused() {
    let (_project, root) = project("main.py");
    let mut coordinator = discovery_coordinator();
    bind_root(&mut coordinator, &root);
    unbind_root(&mut coordinator, &root);
    finish_discovery(&mut coordinator).await;
    assert!(coordinator.roots.is_empty());

    bind_root(&mut coordinator, &root);
    assert!(coordinator.discoveries.is_empty());
    assert_eq!(coordinator.roots[&root].relevant, HashSet::from(["python"]));
}

#[tokio::test(start_paused = true)]
async fn lsp_install_idle_discovery_evicts_earliest_expiry_at_cap() {
    let mut coordinator = discovery_coordinator();
    let deadline = tokio::time::Instant::now() + DISCOVERY_TTL;
    for i in 0..=MAX_IDLE_DISCOVERIES {
        coordinator.remember_discovery(
            PathBuf::from(i.to_string()),
            RecentDiscovery {
                discovery: Discovery::default(),
                expires: deadline + Duration::from_secs(i as u64),
            },
        );
    }
    assert_eq!(coordinator.idle_discoveries.len(), MAX_IDLE_DISCOVERIES);
    assert!(!coordinator.idle_discoveries.contains_key(Path::new("0")));
    assert!(coordinator.idle_discoveries.contains_key(Path::new("1")));
}

fn client() -> reqwest::Client {
    aft_base::platform_tls::install_default_provider();
    http::client_builder().no_proxy().build().unwrap()
}

#[cfg(unix)]
fn config(pins: &[(&str, &str)]) -> Config {
    Config {
        lsp_versions: pins
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Config::default()
    }
}

fn seed_npm(paths: &CachePaths, package: &str, binary: &str, version: &str) -> PathBuf {
    let folder = paths.npm_bin(package);
    fs::create_dir_all(&folder).unwrap();
    let name = Host::detect().unwrap().platform.executable_name(binary);
    let binary = folder.join(name);
    write_cache_fixture(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
    NpmMetadata {
        version: version.into(),
        installed_at: now().to_rfc3339(),
        sha256: Some(DigestCache::default().sha256(&binary).unwrap()),
    }
    .write(&paths.package(package))
    .unwrap();
    folder
}

fn new_app(root: &Path, client: reqwest::Client) -> Arc<crate::context::App> {
    Arc::new(
        crate::context::App::new_with_lsp_installer_for_test(LspInstallerInputs {
            client,
            registry: "https://npm-fixture.invalid".parse().unwrap(),
            npm_candidates: Vec::new(),
            cache_root: root.to_owned(),
            github_token: None,
            lease_window: PASS_WINDOW,
            clock: Arc::new(now),
        })
        .unwrap(),
    )
}

#[test]
fn app_installer_rebind_does_not_repeat_policy_skip_logs() {
    let (_project, root) = project("main.py");
    let writer = Arc::new(InstallerStateWriter::new());
    let (tx, rx) = mpsc::unbounded_channel();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let requests = async {
                    let mut config = Config {
                        lsp_auto_install: false,
                        ..Config::default()
                    };
                    for sequence in 1..=4 {
                        if sequence == 3 {
                            config.lsp_auto_install = true;
                            config.lsp_install_disabled.insert("python".into());
                        }
                        tx.send(Request::Settings(sequence, Settings::from(&config)))
                            .unwrap();
                        let ticket = writer.bind(root.clone()).unwrap();
                        tx.send(Request::Bind(root.clone(), ticket.clone()))
                            .unwrap();
                        let state = writer.handle();
                        tokio::task::spawn_blocking(move || snapshot(&state, &ticket))
                            .await
                            .unwrap();
                    }
                    tx.send(Request::Shutdown).unwrap();
                };
                tokio::join!(
                    run(
                        Arc::clone(&writer),
                        None,
                        Installers::default(),
                        PASS_WINDOW,
                        Arc::new(now),
                        rx,
                    ),
                    requests,
                );
            });
    });

    let python = lines
        .iter()
        .filter(|line| line.contains("server=python "))
        .collect::<Vec<_>>();
    let prefix = format!(
        "WARN [lsp] install skipped server=python root={:?}",
        root.to_string_lossy()
    );
    assert_eq!(
        python,
        [
            &format!(r#"{prefix} reason="lsp.auto_install is off""#),
            &format!(r#"{prefix} reason="server is disabled by lsp.disabled""#),
        ]
    );
}

#[test]
fn app_installer_two_apps_publish_from_independent_caches_without_a_lease() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (_project, root) = project("main.py");
    let a_paths = CachePaths::new(a.path());
    let b_paths = CachePaths::new(b.path());
    let a_bin = seed_npm(&a_paths, NPM, NPM_BIN, "1.0.0");
    let a_app = new_app(a.path(), client());
    let b_app = new_app(b.path(), client());
    let settings = Config {
        lsp_auto_install: false,
        ..Config::default()
    };
    a_app.post_lsp_install_settings(1, &settings);
    b_app.post_lsp_install_settings(1, &settings);
    let a_state = a_app.installer_state();
    let b_state = b_app.installer_state();
    assert_eq!(
        snapshot(&a_state, &a_app.request_lsp_install(root.clone()).unwrap()).folders,
        [a_bin.clone()]
    );
    assert!(
        snapshot(&b_state, &b_app.request_lsp_install(root.clone()).unwrap())
            .folders
            .is_empty()
    );

    let b_bin = seed_npm(&b_paths, NPM, NPM_BIN, "2.0.0");
    assert_eq!(
        snapshot(&b_state, &b_app.request_lsp_install(root).unwrap()).folders,
        [b_bin]
    );
    assert_eq!(a_state.snapshot().folders, [a_bin]);
    for path in [a.path(), b.path()] {
        assert!(!path.join("last-lsp-autoinstall.json").exists());
        assert!(!path.join("last-lsp-autoinstall.json.lock").exists());
    }
}

#[test]
fn app_installer_guard_only_writer_is_observed_before_github_payload_exists() {
    let cache = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(cache.path());
    let (_project, root) = project("main.tex");
    let (time, clock) = clock();
    let reader = InstallCoordinator::start(
        Some(cache.path().into()),
        Installers::default,
        PASS_WINDOW,
        clock,
    );
    let state = reader.handle();
    let guard_path = paths.install_guard(REPO);
    fs::create_dir_all(guard_path.parent().unwrap()).unwrap();
    let guard = fs::File::create(guard_path).unwrap();
    guard.lock().unwrap();
    assert!(!paths.install_lock(REPO).exists());
    assert!(!paths.github(TEXLAB).exists());
    let initial = snapshot(&state, &reader.bind(root.clone()).unwrap());
    assert!(initial.inflight_by_root[&root].contains(TEXLAB));
    assert!(initial.folders.is_empty());

    let InstallSource::Github(github) = server(TEXLAB).unwrap().source else {
        unreachable!()
    };
    let pkg = paths.github(TEXLAB);
    let platform = Host::detect().unwrap().platform;
    let binary = paths.github_binary(TEXLAB, TEXLAB, github, platform, Some("v1"));
    let folder = binary.parent().unwrap().to_path_buf();
    fs::create_dir_all(&folder).unwrap();
    write_cache_fixture(&binary, b"fixture github payload\n").unwrap();
    let digest = DigestCache::default().sha256(&binary).unwrap();
    GithubMetadata::certified(
        now(),
        "v1".into(),
        digest,
        None,
        Layout::Standalone,
        SmokeVerdict::Passed,
    )
    .write(&pkg)
    .unwrap();
    drop(guard);
    *time.lock() += TimeDelta::seconds(1);
    wait_for(Duration::from_secs(5), || {
        let current = state.snapshot();
        current.folders == [folder.clone()] && current.inflight_by_root.is_empty()
    });
    assert!(!cache.path().join("last-lsp-autoinstall.json").exists());
}

#[test]
fn app_installer_peer_rewrite_keeps_only_the_last_validated_folder_until_recheck() {
    let cache = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(cache.path());
    let (_project, root) = project("main.py");
    let (time, clock) = clock();
    let coordinator = InstallCoordinator::start(
        Some(cache.path().into()),
        Installers::default,
        PASS_WINDOW,
        clock,
    );
    let state = coordinator.handle();
    let folder = seed_npm(&paths, NPM, NPM_BIN, "1.0.0");
    let before = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
    assert_eq!(before.folders, [folder.clone()]);

    let lock = InstallLock::try_acquire(&paths, NPM, now())
        .unwrap()
        .unwrap();
    fs::remove_file(paths.package(NPM).join(INSTALLED_FILE)).unwrap();
    let held = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
    assert_eq!(held.folders, before.folders);
    assert_eq!(held.folders_epoch, before.folders_epoch);
    assert!(held.inflight_by_root[&root].contains(NPM_BIN));
    assert!(
        folder.is_dir(),
        "validation must not quarantine a peer's payload"
    );

    drop(lock);
    *time.lock() += TimeDelta::seconds(1);
    wait_for(Duration::from_secs(5), || {
        let current = state.snapshot();
        current.folders.is_empty() && current.inflight_by_root.is_empty()
    });
    assert!(
        !folder.exists(),
        "invalid payload is quarantined after revalidation"
    );
}

#[cfg(unix)]
#[path = "../../aft-lsp-install/tests/github_fixture/mod.rs"]
#[allow(dead_code)]
mod github_fixture;

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::lsp_install::{GithubInstaller, NpmCandidate, NpmInstaller};
    use aft_lsp_install::validate::GithubFailureMarker;
    use github_fixture::{Fixture, Reply, ASSET};
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    fn npm(root: &Path, body: &str) -> NpmInstaller {
        let package = root.join("node_modules/npm");
        let cli = package.join("bin/npm-cli.js");
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(
            package.join("package.json"),
            br#"{"name":"npm","version":"10.1.0","bin":{"npm":"bin/npm-cli.js"}}"#,
        )
        .unwrap();
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let command = bin_dir.join("npm");
        crate::executable_cache::write_executable(
            &cli,
            format!("#!/bin/sh\nset -eu\n{body}\n").as_bytes(),
        )
        .unwrap();
        symlink(cli, &command).unwrap();
        NpmInstaller::new(
            client(),
            "https://npm-fixture.invalid".parse().unwrap(),
            vec![NpmCandidate { command, bin_dir }],
        )
        .unwrap()
    }

    fn npm_coordinator(cache: &Path, npm: NpmInstaller, clock: Clock) -> InstallCoordinator {
        InstallCoordinator::start(
            Some(cache.to_owned()),
            move || Installers {
                npm: Some(npm),
                ..Installers::default()
            },
            PASS_WINDOW,
            clock,
        )
    }

    #[tokio::test]
    async fn install_retries_after_peer_releases_lock_with_cache_still_missing() {
        async fn next_task(coordinator: &mut Coordinator) -> Event {
            tokio::time::timeout(Duration::from_secs(30), coordinator.tasks.join_next())
                .await
                .expect("installer task did not finish")
                .expect("installer task was not scheduled")
                .unwrap()
        }

        let cache = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let (_project, root) = project("main.py");
        let paths = CachePaths::new(cache.path());
        let writer = Arc::new(InstallerStateWriter::new());
        let state = writer.handle();
        let (time, clock) = clock();
        let spec = server("python").unwrap();
        let mut coordinator = Coordinator::new(
            Arc::clone(&writer),
            Some(paths.clone()),
            Installers {
                npm: Some(npm(
                    tool.path(),
                    r#"
                        test "$1" = install
                        printf 'installed\n' >> runs
                        mkdir -p node_modules/.bin
                        printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/pyright-langserver
                        chmod +x node_modules/.bin/pyright-langserver
                    "#,
                )),
                ..Installers::default()
            },
            PASS_WINDOW,
            clock,
        );
        coordinator.change_settings(1, Settings::from(&config(&[(NPM, "1.0.0")])));
        coordinator.bind(root.clone(), writer.bind(root.clone()).unwrap());
        let (path, discovery) = coordinator.discoveries.join_next().await.unwrap().unwrap();
        coordinator.discovered(path, discovery);
        coordinator.drive();
        assert!(coordinator.pass.is_some());
        while !coordinator.tasks.is_empty() {
            let event = next_task(&mut coordinator).await;
            coordinator.complete(event);
        }

        // A peer wins the package lock between the post-lease scan and install.
        let peer = InstallLock::try_acquire(&paths, NPM, now())
            .unwrap()
            .unwrap();
        coordinator.drive();
        let event = next_task(&mut coordinator).await;
        assert!(matches!(event, Event::Installed(s, Outcome::Busy) if s.id == spec.id));
        coordinator.complete(event);

        *time.lock() += LOCK_POLL;
        coordinator.drive();
        let event = next_task(&mut coordinator).await;
        assert!(
            matches!(event, Event::Validated(s, _, Ok(CacheStatus::Busy), None) if s.id == spec.id)
        );
        coordinator.complete(event);
        coordinator.drive();
        assert!(coordinator.tasks.is_empty(), "must wait for the next poll");

        drop(peer);
        *time.lock() += LOCK_POLL;
        coordinator.drive();
        let event = next_task(&mut coordinator).await;
        assert!(
            matches!(event, Event::Validated(s, _, Ok(CacheStatus::Miss), None) if s.id == spec.id)
        );
        coordinator.complete(event);
        assert!(
            coordinator.due(spec, *time.lock()),
            "lock contention must not consume the install attempt"
        );

        coordinator.drive();
        let event = next_task(&mut coordinator).await;
        assert!(matches!(event, Event::Installed(s, Outcome::Success(_)) if s.id == spec.id));
        coordinator.complete(event);
        let event = next_task(&mut coordinator).await;
        assert!(
            matches!(event, Event::Validated(s, _, Ok(CacheStatus::Hit(_)), None) if s.id == spec.id)
        );
        coordinator.complete(event);
        coordinator.drive();
        assert_eq!(state.snapshot().folders, [paths.npm_bin(NPM)]);
        assert_eq!(
            fs::read_to_string(paths.package(NPM).join("runs")).unwrap(),
            "installed\n"
        );
        assert!(coordinator.tasks.is_empty());
    }

    fn pass_counts(coordinator: &InstallCoordinator) -> (u64, u64) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        coordinator.tx.send(Request::PassCounts(tx)).unwrap();
        rx.recv_timeout(Duration::from_secs(30)).unwrap()
    }

    const TEXLAB_LIST: &str = "/repos/latex-lsp/texlab/releases?per_page=30";
    const TEXLAB_V1: &str = "/repos/latex-lsp/texlab/releases/tags/v1";
    const TEXLAB_V2: &str = "/repos/latex-lsp/texlab/releases/tags/v2";

    fn texlab_asset(version: &str) -> String {
        let InstallSource::Github(github) = server(TEXLAB).unwrap().source else {
            unreachable!()
        };
        github.asset(Host::detect().unwrap(), version).unwrap().name
    }

    fn texlab_release(version: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": format!("v{version}"),
            "published_at": "2026-01-01T00:00:00Z",
            "assets": [{ "name": texlab_asset(version), "browser_download_url": format!("https://{ASSET}/download") }],
        })
    }

    fn texlab_archive() -> Vec<u8> {
        let dist = tempfile::tempdir().unwrap();
        crate::executable_cache::write_executable(
            &dist.path().join(TEXLAB),
            b"#!/bin/sh\necho 'texlab 1'\n",
        )
        .unwrap();
        let archive = std::process::Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["--format", "ustar", "-czf", "-", "-C"])
            .arg(dist.path())
            .arg(TEXLAB)
            .output()
            .unwrap();
        assert!(
            archive.status.success(),
            "fixture tar failed: {:?}",
            archive.stderr
        );
        archive.stdout
    }

    struct TexlabDownload {
        coordinator: InstallCoordinator,
        fixture: Fixture,
        paths: CachePaths,
        root: PathBuf,
        _cache: tempfile::TempDir,
        _project: tempfile::TempDir,
        release: oneshot::Sender<()>,
        closed: oneshot::Receiver<()>,
    }

    impl TexlabDownload {
        async fn start(settings: &Config, endpoint: &str, reply: serde_json::Value) -> Self {
            let cache = tempfile::tempdir().unwrap();
            let paths = CachePaths::new(cache.path());
            let (project, root) = project("main.tex");
            let mut fixture = Fixture::new().await;
            let github = GithubInstaller::new(fixture.client.clone(), None).unwrap();
            let coordinator = InstallCoordinator::start(
                Some(cache.path().into()),
                move || Installers {
                    github: Some(github),
                    ..Installers::default()
                },
                PASS_WINDOW,
                Arc::new(now),
            );
            coordinator.settings(1, settings);
            coordinator.bind(root.clone()).unwrap();
            fixture
                .next(endpoint)
                .await
                .respond(Reply::ok(reply.to_string()));
            let (release, gate) = oneshot::channel();
            let (closed_tx, closed) = oneshot::channel();
            fixture.next("/download").await.respond(Reply::Gated {
                body: texlab_archive(),
                release: gate,
                closed: closed_tx,
            });
            let partial = paths.github(TEXLAB).join(texlab_asset("1"));
            wait_for(Duration::from_secs(5), || {
                fs::metadata(&partial).is_ok_and(|meta| meta.len() == 1)
            });
            assert!(paths.install_lock(REPO).is_file());
            Self {
                coordinator,
                fixture,
                paths,
                root,
                _cache: cache,
                _project: project,
                release,
                closed,
            }
        }

        async fn pinned() -> Self {
            Self::start(&config(&[(REPO, "v1")]), TEXLAB_V1, texlab_release("1")).await
        }

        fn assert_no_payload(&self) {
            let package = self.paths.github(TEXLAB);
            assert!(!package.join(texlab_asset("1")).exists());
            assert!(!self.paths.github_extracted(TEXLAB).exists());
            assert!(GithubMetadata::read(&package).is_none());
            assert!(GithubFailureMarker::read(&package).is_none());
            assert!(self.coordinator.handle().snapshot().folders.is_empty());
        }

        async fn wait_closed(&mut self) {
            tokio::time::timeout(Duration::from_secs(30), &mut self.closed)
                .await
                .expect("settings change should cancel the stalled download")
                .unwrap();
        }
    }

    async fn wait_finished(state: &InstallerStateHandle) {
        let mut updates = state.subscribe();
        tokio::time::timeout(Duration::from_secs(15), async {
            while !state.snapshot().inflight_by_root.is_empty() {
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("installation should finish");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_turning_off_auto_install_cancels_stalled_download() {
        let mut install = TexlabDownload::pinned().await;
        let mut settings = config(&[(REPO, "v1")]);
        settings.lsp_auto_install = false;
        install.coordinator.settings(2, &settings);
        install.wait_closed().await;
        install.coordinator.shutdown();
        install.assert_no_payload();
        assert!(!install.paths.install_lock(REPO).exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_disabling_server_cancels_stalled_download() {
        let mut install = TexlabDownload::pinned().await;
        let mut settings = config(&[(REPO, "v1")]);
        settings.lsp_install_disabled.insert(TEXLAB.into());
        install.coordinator.settings(2, &settings);
        install.wait_closed().await;
        install.coordinator.shutdown();
        install.assert_no_payload();
        assert!(!install.paths.install_lock(REPO).exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_unrelated_settings_keep_stalled_download_in_flight() {
        let install = TexlabDownload::pinned().await;
        let state = install.coordinator.handle();
        let generation = pass_counts(&install.coordinator).0;
        let mut settings = config(&[(REPO, "v1"), (NPM, "2.0.0")]);
        settings.lsp_grace_days += 1;
        install.coordinator.settings(2, &settings);
        assert_eq!(pass_counts(&install.coordinator).0, generation + 1);
        assert!(state.snapshot().inflight_by_root[&install.root].contains(TEXLAB));

        install.release.send(()).unwrap();
        wait_finished(&state).await;
        assert_eq!(state.snapshot().folders.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_replacement_waits_for_cancelled_download_cleanup() {
        let mut install = TexlabDownload::pinned().await;
        let state = install.coordinator.handle();
        let generation = pass_counts(&install.coordinator).0;
        install.coordinator.settings(2, &config(&[(REPO, "v2")]));
        assert_eq!(pass_counts(&install.coordinator).0, generation + 1);
        assert!(state.snapshot().inflight_by_root[&install.root].contains(TEXLAB));

        let next = install.fixture.next(TEXLAB_V2).await;
        install.assert_no_payload();
        next.respond(Reply::ok(texlab_release("2").to_string()));
        install
            .fixture
            .next("/download")
            .await
            .respond(Reply::ok(texlab_archive()));
        wait_finished(&state).await;
        assert_eq!(state.snapshot().folders.len(), 1);
        assert_eq!(
            GithubMetadata::read(&install.paths.github(TEXLAB))
                .unwrap()
                .installed
                .version,
            "v2"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_stricter_grace_cancels_download_and_rechecks_cached_github_tag() {
        let mut settings = Config {
            lsp_grace_days: 0,
            ..Config::default()
        };
        let releases = serde_json::json!([texlab_release("1")]);
        let mut install = TexlabDownload::start(&settings, TEXLAB_LIST, releases.clone()).await;
        let state = install.coordinator.handle();
        settings.lsp_grace_days = 90;
        install.coordinator.settings(2, &settings);

        install
            .fixture
            .next(TEXLAB_LIST)
            .await
            .respond(Reply::ok(releases.to_string()));
        wait_finished(&state).await;
        install.assert_no_payload();
        install.fixture.assert_no_request();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_uses_a_server_on_path_and_downloads_once_it_is_gone() {
        let cache = tempfile::tempdir().unwrap();
        let (project, root) = project("main.tex");
        let binary = project.path().join(TEXLAB);
        std::fs::write(&binary, b"external server").unwrap();
        let program = PathProgram::read(binary).unwrap();
        let mut fixture = Fixture::new().await;
        let github = GithubInstaller::new(fixture.client.clone(), None).unwrap();
        let present = Arc::new(AtomicBool::new(true));
        let seen = Arc::clone(&present);
        let coordinator = InstallCoordinator::start(
            Some(cache.path().into()),
            move || Installers {
                github: Some(github),
                on_path: Arc::new(move |binary: &str| {
                    (binary == TEXLAB && seen.load(Ordering::Relaxed)).then(|| program.clone())
                }),
                ..Installers::default()
            },
            PASS_WINDOW,
            Arc::new(now),
        );
        coordinator.settings(1, &Config::default());
        let state = coordinator.handle();
        let found = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
        assert!(found.inflight_by_root.is_empty(), "nothing to download");
        assert!(found.folders.is_empty());
        fixture.assert_no_request();

        present.store(false, Ordering::Relaxed);
        coordinator.bind(root.clone()).unwrap();
        fixture.next(TEXLAB_LIST).await.respond(Reply::ok(
            serde_json::json!([texlab_release("1")]).to_string(),
        ));
        fixture
            .next("/download")
            .await
            .respond(Reply::ok(texlab_archive()));
        let published = || {
            let current = state.snapshot();
            current.folders.len() == 1 && current.inflight_by_root.is_empty()
        };
        wait_for(Duration::from_secs(15), published);

        // Keep the managed copy ready as a fallback without replacing PATH.
        present.store(true, Ordering::Relaxed);
        let back = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
        assert_eq!(back.folders.len(), 1);
        assert!(back.path_first_binaries.contains(TEXLAB));
        fixture.assert_no_request();

        coordinator.settings(2, &config(&[(REPO, "v1")]));
        fixture
            .next(TEXLAB_V1)
            .await
            .respond(Reply::ok(texlab_release("1").to_string()));
        wait_for(Duration::from_secs(15), published);
        assert!(!state.snapshot().path_first_binaries.contains(TEXLAB));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_downloads_after_path_start_failure_without_a_rebind() {
        let cache = tempfile::tempdir().unwrap();
        let (project, root) = project("main.tex");
        let binary = project.path().join(TEXLAB);
        std::fs::write(&binary, b"unusable external server").unwrap();
        let program = PathProgram::read(binary).unwrap();
        let observed = program.clone();
        let mut fixture = Fixture::new().await;
        let github = GithubInstaller::new(fixture.client.clone(), None).unwrap();
        let coordinator = InstallCoordinator::start(
            Some(cache.path().into()),
            move || Installers {
                github: Some(github),
                on_path: Arc::new(move |binary| (binary == TEXLAB).then(|| observed.clone())),
                ..Installers::default()
            },
            PASS_WINDOW,
            Arc::new(now),
        );
        coordinator.settings(1, &Config::default());
        let state = coordinator.handle();
        let found = snapshot(&state, &coordinator.bind(root).unwrap());
        assert!(found.folders.is_empty() && found.inflight_by_root.is_empty());
        fixture.assert_no_request();

        state.record_path_failure(TEXLAB, program);
        fixture.next(TEXLAB_LIST).await.respond(Reply::ok(
            serde_json::json!([texlab_release("1")]).to_string(),
        ));
        fixture
            .next("/download")
            .await
            .respond(Reply::ok(texlab_archive()));
        wait_for(Duration::from_secs(15), || {
            !state.snapshot().folders.is_empty()
        });
    }

    #[test]
    fn app_installer_two_roots_share_one_generation_and_pass_for_a_versions_edit() {
        use crate::subc_config::PreparedBindConfig;

        let cache = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(cache.path());
        let (_a, a) = project("main.py");
        let (_b, b) = project("main.py");
        let coordinator =
            npm_coordinator(cache.path(), npm(tool.path(), GATED_UPDATE), Arc::new(now));
        let state = coordinator.handle();
        let settings_path = cache.path().join("config.json");
        let read = |root: &Path| {
            PreparedBindConfig::read(
                Some(&settings_path),
                root,
                &crate::harness::Harness::Opencode,
            )
            .unwrap()
        };
        fs::write(
            &settings_path,
            r#"{"lsp":{"versions":{"pyright":"1.0.0"}}}"#,
        )
        .unwrap();
        seed_npm(&paths, NPM, NPM_BIN, "1.0.0");
        for root in [&a, &b] {
            let prepared = read(root);
            coordinator.settings(prepared.installer_read_sequence(), prepared.resolved());
            snapshot(&state, &coordinator.bind(root.clone()).unwrap());
        }
        let lease = cache.path().join("last-lsp-autoinstall.json.lock");
        wait_for(Duration::from_secs(5), || {
            !lease.exists() && state.snapshot().inflight_by_root.is_empty()
        });
        let before = pass_counts(&coordinator);
        assert_eq!(before.1, 1);

        fs::write(
            &settings_path,
            r#"{"lsp":{"versions":{"pyright":"2.0.0"}}}"#,
        )
        .unwrap();
        for root in [&a, &b] {
            let prepared = read(root);
            coordinator.settings(prepared.installer_read_sequence(), prepared.resolved());
        }
        wait_for(Duration::from_secs(5), || {
            paths.package(NPM).join("started").exists()
        });
        let inflight = &state.snapshot().inflight_by_root;
        assert!(inflight[&a].contains(NPM_BIN) && inflight[&b].contains(NPM_BIN));
        fs::write(paths.package(NPM).join("release"), "").unwrap();
        wait_for(Duration::from_secs(5), || {
            !lease.exists() && state.snapshot().inflight_by_root.is_empty()
        });
        assert_eq!(pass_counts(&coordinator), (before.0 + 1, before.1 + 1));
        assert_eq!(
            NpmMetadata::read(&paths.package(NPM)).unwrap().version,
            "2.0.0"
        );
    }

    const GATED_UPDATE: &str = r#"
        test "$1" = install
        touch started
        while ! test -f release; do sleep 0.02; done
        mkdir -p node_modules/.bin
        printf '#!/bin/sh\nexit 1\n' > node_modules/.bin/pyright-langserver
        chmod +x node_modules/.bin/pyright-langserver
    "#;

    #[test]
    fn app_installer_withdraws_own_npm_folder_before_update_and_republishes_after_validation() {
        use crate::lsp::manager::{LspManager, ServerAttemptResult};

        let cache = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(cache.path());
        let (_project, root) = project("main.py");
        let folder = seed_npm(&paths, NPM, NPM_BIN, "1.0.0");
        let binary = "aft-test-managed-pyright";
        fs::write(root.join("pyproject.toml"), "").unwrap();
        crate::executable_cache::write_executable(&folder.join(binary), b"#!/bin/sh\nexit 0\n")
            .unwrap();
        let coordinator =
            npm_coordinator(cache.path(), npm(tool.path(), GATED_UPDATE), Arc::new(now));
        let state = coordinator.handle();
        let pin = config(&[(NPM, "2.0.0")]);
        coordinator.settings(
            1,
            &Config {
                lsp_auto_install: false,
                ..pin.clone()
            },
        );
        let before = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
        assert_eq!(before.folders, [folder.clone()]);

        coordinator.settings(2, &pin);
        wait_for(Duration::from_secs(5), || {
            paths.package(NPM).join("started").exists()
        });
        let during = state.snapshot();
        assert!(during.folders.is_empty());
        assert_eq!(during.folders_epoch, before.folders_epoch + 1);
        assert!(during.inflight_by_root[&root].contains(NPM_BIN));
        assert!(
            folder.join(binary).is_file(),
            "the payload has not moved yet"
        );
        let mut manager = LspManager::with_installer_state(state.clone());
        let project_config = Config {
            project_root: Some(root.clone()),
            lsp_servers: vec![crate::config::UserServerDef {
                id: "aft-npm-update".into(),
                binary: binary.into(),
                extensions: vec!["py".into()],
                args: Vec::new(),
                root_markers: vec!["pyproject.toml".into()],
                env: Default::default(),
                initialization_options: None,
                disabled: false,
            }],
            ..Config::default()
        };
        let attempts =
            manager.ensure_server_for_file_detailed(&root.join("main.py"), &project_config);
        assert!(attempts
            .attempts
            .iter()
            .any(|attempt| matches!(&attempt.result,
            ServerAttemptResult::BinaryNotInstalled { binary: missing } if missing == binary)));

        fs::write(paths.package(NPM).join("release"), "").unwrap();
        wait_for(Duration::from_secs(5), || {
            let current = state.snapshot();
            current.folders == [folder.clone()] && current.inflight_by_root.is_empty()
        });
        assert_eq!(state.snapshot().folders_epoch, during.folders_epoch + 1);
        assert_eq!(
            NpmMetadata::read(&paths.package(NPM)).unwrap().version,
            "2.0.0"
        );
    }

    #[test]
    fn app_installer_markerless_failure_retries_only_after_six_hours() {
        let cache = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(cache.path());
        let (_project, root) = project("main.py");
        let (time, clock) = clock();
        let npm = npm(tool.path(), "printf 'attempt\\n' >> attempts\nexit 1");
        let coordinator = npm_coordinator(cache.path(), npm, clock);
        coordinator.settings(1, &config(&[(NPM, "2.0.0")]));
        let state = coordinator.handle();
        let attempts = paths.package(NPM).join("attempts");
        let count = || {
            fs::read_to_string(&attempts)
                .unwrap_or_default()
                .lines()
                .count()
        };
        coordinator.bind(root.clone()).unwrap();
        wait_for(Duration::from_secs(5), || {
            count() == 1 && state.snapshot().inflight_by_root.is_empty()
        });
        assert!(!paths.package(NPM).join(FAILED_FILE).exists());
        *time.lock() += TimeDelta::hours(6) - TimeDelta::seconds(1);
        let backed_off = snapshot(&state, &coordinator.bind(root.clone()).unwrap());
        assert!(backed_off.inflight_by_root.is_empty());
        assert!(backed_off.folders.is_empty());
        assert_eq!(count(), 1);

        *time.lock() += TimeDelta::seconds(1);
        coordinator.bind(root).unwrap();
        wait_for(Duration::from_secs(5), || {
            count() == 2 && state.snapshot().inflight_by_root.is_empty()
        });
    }

    #[tokio::test]
    async fn app_installer_unconfirmed_npm_at_unload_stays_busy_after_reload() {
        let cache = tempfile::tempdir().unwrap();
        let tool = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(cache.path());
        let (_project, root) = project("main.py");
        let npm = npm(tool.path(), GATED_UPDATE).with_unconfirmed_termination_for_test();
        let coordinator = npm_coordinator(cache.path(), npm, Arc::new(now));
        let settings = config(&[(NPM, "2.0.0")]);
        coordinator.settings(1, &settings);
        coordinator.bind(root.clone()).unwrap();
        wait_for(Duration::from_secs(5), || {
            paths.package(NPM).join("started").exists()
        });
        let owner_record = fs::read(paths.install_lock(NPM)).unwrap();
        let start = Instant::now();
        // An App can drop its coordinator inside Tokio, but the installer
        // runtime must shut down on its dedicated synchronous thread.
        drop(coordinator);
        assert!(start.elapsed() < Duration::from_secs(11));
        assert_eq!(fs::read(paths.install_lock(NPM)).unwrap(), owner_record);
        assert!(InstallLock::is_busy(&paths, NPM, now() + TimeDelta::hours(1)).unwrap());

        let (time, clock) = clock();
        let reloaded = InstallCoordinator::start(
            Some(cache.path().into()),
            Installers::default,
            PASS_WINDOW,
            clock,
        );
        let state = reloaded.handle();
        let busy = snapshot(&state, &reloaded.bind(root.clone()).unwrap());
        assert!(busy.inflight_by_root[&root].contains(NPM_BIN));
        assert!(busy.folders.is_empty());
        *time.lock() += TimeDelta::minutes(20);
        wait_for(Duration::from_secs(5), || {
            state.snapshot().inflight_by_root.is_empty()
        });
        assert_eq!(fs::read(paths.install_lock(NPM)).unwrap(), owner_record);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_installer_last_route_cancels_stalled_github_and_rebind_installs_at_once() {
        let cache = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(cache.path());
        let (_project_a, root_a) = project("main.tex");
        let (_project_b, root_b) = project("main.tex");
        let mut fixture = Fixture::new().await;
        let app = new_app(cache.path(), fixture.client.clone());
        app.post_lsp_install_settings(1, &config(&[(REPO, "v1")]));
        let open = |root: &Path| {
            let ctx = crate::context::AppContext::from_app(Arc::clone(&app), Config::default());
            ctx.set_canonical_cache_root(root.to_owned());
            ctx.mark_subc_bound();
            let ticket = app.request_lsp_install(root.to_owned()).unwrap();
            (ctx, ticket)
        };
        let (a, _) = open(&root_a);
        let release = || Reply::ok(texlab_release("1").to_string());
        fixture.next(TEXLAB_V1).await.respond(release());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        fixture.next("/download").await.respond(Reply::Stall {
            started: started_tx,
            closed: closed_tx,
        });
        tokio::time::timeout(Duration::from_secs(30), started_rx)
            .await
            .unwrap()
            .unwrap();

        let (b, b_ticket) = open(&root_b);
        let state = app.installer_state();
        let shared = snapshot(&state, &b_ticket);
        assert!(shared.inflight_by_root[&root_a].contains(TEXLAB));
        assert!(shared.inflight_by_root[&root_b].contains(TEXLAB));
        a.mark_subc_unbound();
        wait_for(Duration::from_secs(2), || {
            !state.snapshot().inflight_by_root.contains_key(&root_a)
        });
        assert!(state.snapshot().inflight_by_root[&root_b].contains(TEXLAB));
        assert!(paths.install_lock(REPO).is_file());

        let cancellation_bound = Duration::from_secs(2);
        let start = Instant::now();
        b.mark_subc_unbound();
        tokio::time::timeout(Duration::from_secs(30), closed_rx)
            .await
            .unwrap()
            .unwrap();
        wait_for(cancellation_bound.saturating_sub(start.elapsed()), || {
            !paths.install_lock(REPO).exists()
        });
        let elapsed = start.elapsed();
        assert!(
            elapsed < cancellation_bound,
            "last-route cancellation did not close the download and release the lock within {cancellation_bound:?}: {elapsed:?}"
        );
        assert!(GithubFailureMarker::read(&paths.github(TEXLAB)).is_none());
        assert!(!paths.github(TEXLAB).join(texlab_asset("1")).exists());

        b.mark_subc_bound();
        app.request_lsp_install(root_b.clone()).unwrap();
        fixture.next(TEXLAB_V1).await.respond(release());
        fixture
            .next("/download")
            .await
            .respond(Reply::ok(texlab_archive()));
        wait_for(Duration::from_secs(5), || {
            let current = state.snapshot();
            current.folders.len() == 1 && current.inflight_by_root.is_empty()
        });
        assert_eq!(
            GithubMetadata::read(&paths.github(TEXLAB))
                .unwrap()
                .installed
                .version,
            "v1"
        );
        assert!(!paths.install_lock(REPO).exists());
    }
}
