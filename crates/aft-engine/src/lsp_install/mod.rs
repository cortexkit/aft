//! App-owned installer runtime and request boundary.

mod coordinator;
mod schedule;

use std::path::{Path, PathBuf};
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
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::config::Config;
use schedule::Settings;

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

enum Request {
    Bind(PathBuf, BindTicket),
    Settings(u64, Settings),
    Unbind(PathBuf),
    Shutdown,
}

#[derive(Default)]
struct Installers {
    npm: Option<NpmInstaller>,
    github: Option<GithubInstaller>,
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
        }
    }

    fn enabled(&self) -> bool {
        self.npm.is_some() || self.github.is_some()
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
    posts: Mutex<()>,
    owner: Mutex<Option<JoinHandle<()>>>,
}

impl InstallCoordinator {
    #[cfg(test)]
    pub(crate) fn validation_only(root: PathBuf) -> Self {
        Self::start(
            Some(root),
            Installers::default(),
            PASS_WINDOW,
            Arc::new(|| std::time::SystemTime::now().into()),
        )
    }

    pub(crate) fn from_environment(test_storage: Option<&Path>) -> Self {
        let explicit = std::env::var_os("AFT_CACHE_DIR").filter(|root| !root.is_empty());
        let root = explicit
            .map(PathBuf::from)
            .or_else(|| test_storage.map(|storage| storage.join("lsp-cache")))
            .or_else(cache_paths::cache_root);
        let disabled = std::env::var("AFT_TEST_DISABLE_LSP_AUTO_INSTALL").as_deref() == Ok("1");
        let installers = if test_storage.is_some() || disabled || root.is_none() {
            Installers::default()
        } else {
            Installers::from_environment()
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
        installers: Installers,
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
                    installers,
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
            posts: Mutex::new(()),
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

    pub(crate) fn unbind(&self, root: PathBuf) {
        let _post = self.posts.lock();
        self.writer.unbind(&root);
        let _ = self.tx.send(Request::Unbind(root));
    }

    pub(crate) fn shutdown(&self) {
        {
            let _post = self.posts.lock();
            self.writer.shutdown();
            let _ = self.tx.send(Request::Shutdown);
        }
        if let Some(owner) = self.owner.lock().take() {
            if owner.join().is_err() {
                log::warn!("[lsp] installer owner thread panicked");
            }
        }
    }
}
