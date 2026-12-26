//! App-owned installer runtime and request boundary.

mod cancel;
mod coordinator;
mod schedule;
mod warnings;

pub(crate) use cancel::unbind_context;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use aft_base::lsp_install_state::{BindTicket, InstallerStateHandle, InstallerStateWriter};
use aft_lsp_install::{
    cache_paths::{self, CachePaths},
    github::GithubInstaller,
    http,
    lease::PASS_WINDOW,
    npm_run::NpmInstaller,
    npm_select::npm_candidates,
    registry::DEFAULT_REGISTRY,
    tables::{InstallSource, ServerSpec},
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};

use crate::config::Config;
use schedule::Settings;

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[cfg(any(test, feature = "test-support"))]
pub use aft_lsp_install::npm_select::NpmCandidate;

/// Fixture-owned inputs; passing these opts a test App into installation.
#[cfg(any(test, feature = "test-support"))]
pub struct LspInstallerInputs {
    /// Like the production client, this client must disable automatic redirects.
    pub client: reqwest::Client,
    pub registry: reqwest::Url,
    pub npm_candidates: Vec<NpmCandidate>,
    pub cache_root: PathBuf,
    pub github_token: Option<String>,
    pub lease_window: Duration,
    pub clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

enum Request {
    Bind(PathBuf, BindTicket),
    Settings(u64, Settings),
    Unbind(PathBuf),
    Observe(Pin<Box<dyn Future<Output = ()> + Send>>),
    #[cfg(all(test, unix))]
    PassCounts(std::sync::mpsc::SyncSender<(u64, u64)>),
    Shutdown,
}

struct Installers {
    npm: Option<NpmInstaller>,
    github: Option<GithubInstaller>,
    on_path: OnPath,
}

/// Whether a server program found on the search path could be started.
type OnPath = Arc<dyn Fn(&str) -> bool + Send + Sync>;

impl Default for Installers {
    /// Finds nothing on the search path, so that a test doesn't depend on the
    /// language servers of the machine it runs on.
    fn default() -> Self {
        Self {
            npm: None,
            github: None,
            on_path: Arc::new(|_: &str| false),
        }
    }
}

/// The lookup that starts a server, without AFT's own folders. The installer has
/// to agree with it: it withholds AFT's copy when this finds a program.
fn on_search_path(binary: &str) -> bool {
    crate::lsp::registry::resolve_lsp_binary(binary, None, &[]).is_some()
}

impl Installers {
    fn from_environment() -> Self {
        let client = match http::platform_client() {
            Ok(client) => client,
            Err(error) => {
                log::warn!("[lsp] could not build installer HTTP client: {error}");
                return Self::default();
            }
        };
        let npm = DEFAULT_REGISTRY.parse().expect("valid npm registry URL");
        let npm = NpmInstaller::new(client.clone(), npm, npm_candidates());
        let github = GithubInstaller::new(client, std::env::var("GITHUB_TOKEN").ok());
        Self {
            npm: log_input_error(npm),
            github: log_input_error(github),
            ..Self::default()
        }
    }

    fn enabled(&self) -> bool {
        self.npm.is_some() || self.github.is_some()
    }

    fn available(&self, spec: &ServerSpec) -> bool {
        match spec.source {
            InstallSource::Npm(_) => self.npm.is_some(),
            InstallSource::Github(_) => self.github.is_some(),
        }
    }
}

fn log_input_error<T>(input: std::io::Result<T>) -> Option<T> {
    input
        .map_err(|error| log::warn!("[lsp] could not configure installer: {error}"))
        .ok()
}

pub(crate) struct InstallCoordinator {
    writer: Arc<InstallerStateWriter>,
    tx: mpsc::UnboundedSender<Request>,
    // Order ticket creation with posting, including a concurrent last-route unbind.
    posts: Mutex<Posts>,
    owner: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct Posts {
    warning_routes: HashMap<PathBuf, HashMap<Option<String>, watch::Sender<()>>>,
}

impl InstallCoordinator {
    /// An empty installer state for one-shot commands that neither validate
    /// nor install language servers. No worker starts or accepts project roots.
    pub(crate) fn disabled() -> Self {
        let writer = Arc::new(InstallerStateWriter::new());
        writer.shutdown();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        Self {
            writer,
            tx,
            posts: Mutex::default(),
            owner: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn validation_only(root: PathBuf) -> Self {
        Self::start(
            Some(root),
            Installers::default,
            PASS_WINDOW,
            Arc::new(|| std::time::SystemTime::now().into()),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn from_test_inputs(inputs: LspInstallerInputs) -> std::io::Result<Self> {
        let installers = if installs_disabled() {
            Installers::default()
        } else {
            Installers {
                npm: Some(NpmInstaller::new(
                    inputs.client.clone(),
                    inputs.registry,
                    inputs.npm_candidates,
                )?),
                github: Some(GithubInstaller::new(inputs.client, inputs.github_token)?),
                ..Installers::default()
            }
        };
        Ok(Self::start(
            Some(inputs.cache_root),
            move || installers,
            inputs.lease_window,
            inputs.clock,
        ))
    }

    pub(crate) fn from_environment(test_storage: Option<&Path>) -> Self {
        // Isolated Apps use their own cache unless a fixture supplies one
        // explicitly. Spawned children are not isolated here and still honor
        // the AFT_CACHE_DIR passed in their environment.
        let root = test_storage
            .map(|storage| storage.join("lsp-cache"))
            .or_else(cache_paths::cache_root);
        let disabled = test_storage.is_some() || installs_disabled() || root.is_none();
        let installers = move || {
            let mut installers = if disabled {
                Installers::default()
            } else {
                Installers::from_environment()
            };
            installers.on_path = Arc::new(on_search_path);
            installers
        };
        Self::start(
            root,
            installers,
            PASS_WINDOW,
            Arc::new(|| std::time::SystemTime::now().into()),
        )
    }

    fn start(
        root: Option<PathBuf>,
        installers: impl FnOnce() -> Installers + Send + 'static,
        window: Duration,
        clock: Clock,
    ) -> Self {
        let writer = Arc::new(InstallerStateWriter::new());
        let state_writer = Arc::clone(&writer);
        let (tx, rx) = mpsc::unbounded_channel();
        // A dedicated synchronous owner can join cleanup and shut down Tokio
        // even when the last App reference is released from an async context.
        let owner = thread::Builder::new()
            .name("aft-lsp-install-owner".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .thread_name("aft-lsp-install")
                    .worker_threads(2)
                    .max_blocking_threads(4)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        log::warn!("[lsp] could not start installer runtime: {error}");
                        state_writer.shutdown();
                        return;
                    }
                };
                runtime.block_on(coordinator::run(
                    state_writer,
                    root.map(CachePaths::new),
                    installers(),
                    window,
                    clock,
                    rx,
                ));
                runtime.shutdown_timeout(Duration::from_secs(1));
            })
            .expect("start language server installer owner thread");
        Self {
            writer,
            tx,
            posts: Mutex::default(),
            owner: Mutex::new(Some(owner)),
        }
    }

    pub(crate) fn handle(&self) -> InstallerStateHandle {
        self.writer.handle()
    }

    pub(crate) fn bind(&self, root: PathBuf) -> Option<BindTicket> {
        let _post = self.posts.lock();
        let ticket = self.writer.bind(root.clone())?;
        if self.tx.send(Request::Bind(root, ticket.clone())).is_err() {
            self.writer.settle(&ticket);
        }
        Some(ticket)
    }

    pub(crate) fn settings(&self, sequence: u64, config: &Config) {
        let _ = self
            .tx
            .send(Request::Settings(sequence, Settings::from(config)));
    }

    pub(crate) fn warning_route(
        &self,
        root: PathBuf,
        session_id: Option<String>,
    ) -> watch::Receiver<()> {
        let (sender, receiver) = watch::channel(());
        let mut posts = self.posts.lock();
        let routes = posts.warning_routes.entry(root).or_default();
        routes.retain(|_, previous| !previous.is_closed());
        routes.insert(session_id, sender);
        receiver
    }

    pub(crate) fn cancel_warning_route(&self, root: &Path, session: &Option<String>) {
        if let Some(routes) = self.posts.lock().warning_routes.get_mut(root) {
            routes.remove(session);
        }
    }

    pub(crate) fn observe(&self, work: impl Future<Output = ()> + Send + 'static) {
        let _ = self.tx.send(Request::Observe(Box::pin(work)));
    }

    pub(crate) fn unbind(&self, root: PathBuf) {
        let mut posts = self.posts.lock();
        posts.warning_routes.remove(&root);
        self.writer.unbind(&root);
        let _ = self.tx.send(Request::Unbind(root));
    }

    pub(crate) fn shutdown(&self) {
        let mut owner = self.owner.lock();
        let Some(thread) = owner.take() else { return };
        {
            let _post = self.posts.lock();
            self.writer.shutdown();
            let _ = self.tx.send(Request::Shutdown);
        }
        if thread.join().is_err() {
            log::warn!("[lsp] installer owner thread panicked");
        }
    }
}

impl Drop for InstallCoordinator {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn installs_disabled() -> bool {
    std::env::var("AFT_TEST_DISABLE_LSP_AUTO_INSTALL").as_deref() == Ok("1")
}

#[cfg(test)]
pub(crate) fn write_cache_fixture(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    return crate::executable_cache::write_executable(path, contents);
    #[cfg(not(unix))]
    std::fs::write(path, contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_lsp_install::lease::{PassClaim, PassLease};
    use chrono::TimeDelta;
    use std::fs;
    use std::time::{Instant, SystemTime};

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "installer did not reach expected state"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn stamp(root: &Path) -> Option<i64> {
        let text = fs::read(root.join("last-lsp-autoinstall.json")).ok()?;
        serde_json::from_slice::<serde_json::Value>(&text).ok()?["lastRunMs"].as_i64()
    }

    #[test]
    fn managed_lsp_discovery_extensions_match_builtin_registry() {
        use aft_base::managed_lsp::{TYPESCRIPT, TYPESCRIPT_SDK_ID};
        use aft_lsp_install::tables::SERVERS;
        use std::collections::BTreeSet;

        let builtins = crate::lsp::registry::builtin_servers();
        for managed in SERVERS {
            let id = if managed.id == TYPESCRIPT_SDK_ID {
                assert!(builtins
                    .iter()
                    .all(|server| server.kind.id_str() != TYPESCRIPT_SDK_ID));
                TYPESCRIPT.id
            } else {
                managed.id
            };
            let server = builtins
                .iter()
                .find(|server| server.kind.id_str() == id)
                .unwrap_or_else(|| panic!("{} has no built-in server", managed.id));
            assert_eq!(
                managed.extensions.iter().copied().collect::<BTreeSet<_>>(),
                server
                    .extensions
                    .iter()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
                "{}",
                managed.id,
            );
        }
    }

    #[test]
    fn app_installer_retries_peer_stamp_and_exempts_own_followup() {
        let cache = tempfile::tempdir().unwrap();
        let ts = tempfile::tempdir().unwrap();
        let py = tempfile::tempdir().unwrap();
        fs::write(ts.path().join("sample.ts"), "export {};\n").unwrap();
        fs::write(py.path().join("sample.py"), "print(1)\n").unwrap();
        let initial: DateTime<Utc> = SystemTime::now().into();
        let now = Arc::new(Mutex::new(initial));
        let clock: Clock = {
            let now = Arc::clone(&now);
            Arc::new(move || *now.lock())
        };
        let paths = CachePaths::new(cache.path());
        let PassClaim::Claimed(lease) =
            PassLease::try_acquire(&paths, initial, PASS_WINDOW, None).unwrap()
        else {
            panic!("empty cache should not have a lease");
        };
        drop(lease);
        let npm = NpmInstaller::new(
            http::platform_client().unwrap(),
            DEFAULT_REGISTRY.parse().unwrap(),
            Vec::new(),
        )
        .unwrap();
        let coordinator = InstallCoordinator::start(
            Some(cache.path().to_owned()),
            move || Installers {
                npm: Some(npm),
                ..Installers::default()
            },
            PASS_WINDOW,
            clock,
        );
        let handle = coordinator.handle();
        let ticket = coordinator.bind(ts.path().to_owned()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        handle.wait_settled(&ticket, || Instant::now() < deadline);
        assert!(Instant::now() < deadline);
        assert_eq!(stamp(cache.path()), Some(initial.timestamp_millis()));
        assert!(handle.snapshot().inflight_by_root.is_empty());

        let retry = initial + TimeDelta::seconds(60);
        *now.lock() = retry;
        let config = Config::default();
        // Wake the loop after advancing the clock, without rebinding the root.
        coordinator.settings(1, &config);
        let no_lease = || !cache.path().join("last-lsp-autoinstall.json.lock").exists();
        wait_for(|| stamp(cache.path()) == Some(retry.timestamp_millis()) && no_lease());

        let followup = retry + TimeDelta::seconds(1);
        *now.lock() = followup;
        coordinator.bind(py.path().to_owned()).unwrap();
        wait_for(|| stamp(cache.path()) == Some(followup.timestamp_millis()) && no_lease());

        let changed = followup + TimeDelta::seconds(1);
        *now.lock() = changed;
        let config = Config {
            lsp_grace_days: 2,
            ..config
        };
        coordinator.settings(2, &config);
        wait_for(|| stamp(cache.path()) == Some(changed.timestamp_millis()) && no_lease());

        *now.lock() = changed + TimeDelta::seconds(1);
        coordinator.settings(3, &config);
        let ticket = coordinator.bind(py.path().to_owned()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        handle.wait_settled(&ticket, || Instant::now() < deadline);
        assert!(Instant::now() < deadline);
        assert_eq!(stamp(cache.path()), Some(changed.timestamp_millis()));
        coordinator.shutdown();
    }
}
