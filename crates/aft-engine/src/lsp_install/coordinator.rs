use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aft_base::lsp_install_state::{BindTicket, InstallerStateWriter};
use aft_lsp_install::{
    cache_paths::CachePaths,
    github::GithubInstallOptions,
    lease::{PassClaim, PassLease},
    npm_run::NpmInstallOptions,
    relevance::{self, Discovery},
    tables::{Host, InstallSource, ServerSpec},
    validate::{CacheStatus, CacheValidator, LOCK_TIMEOUT_REASON},
};
use chrono::TimeDelta;
use parking_lot::Mutex;
use tokio::{sync::mpsc, task::JoinSet};

use super::schedule::{ordered, At, Attempts, Outcome, Publication, Server, Settings};
use super::{Clock, Installers, Request};

const LOCK_POLL: TimeDelta = TimeDelta::seconds(1);
const LOCK_WAIT: TimeDelta = TimeDelta::minutes(10);

pub(super) async fn run(
    writer: Arc<InstallerStateWriter>,
    paths: Option<CachePaths>,
    installers: Installers,
    window: Duration,
    clock: Clock,
    mut rx: mpsc::UnboundedReceiver<Request>,
) {
    let mut coordinator = Coordinator {
        publication: Arc::new(Publication::new(Arc::clone(&writer))),
        writer,
        validator: paths.map(|paths| Arc::new(CacheValidator::new(paths))),
        installers: Arc::new(installers),
        clock,
        host: Host::detect(),
        window,
        settings: Settings::from(&crate::config::Config::default()),
        read_sequence: 0,
        generation: Arc::default(),
        roots: HashMap::new(),
        next_request: 0,
        unsupported: HashSet::new(),
        tasks: JoinSet::new(),
        pass: None,
        own_stamp: None,
        lease_retry: None,
        probes: HashMap::new(),
        busy: HashMap::new(),
        installing: HashMap::new(),
        finishing: HashSet::new(),
        attempts: Attempts::default(),
        attempted: HashSet::new(),
    };
    coordinator.publish_settings();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            request = rx.recv() => match request {
                Some(Request::Bind(root, ticket)) => coordinator.bind(root, ticket),
                Some(Request::Settings(sequence, settings)) => coordinator.change_settings(sequence, settings),
                Some(Request::Unbind(root)) => coordinator.unbind(root),
                Some(Request::Shutdown) | None => break,
            },
            event = coordinator.tasks.join_next(), if !coordinator.tasks.is_empty() => {
                match event.expect("pending installer task") {
                    Ok(event) => coordinator.complete(event),
                    Err(error) => {
                        log::warn!("[lsp] installer task failed: {error}");
                        break;
                    }
                }
            },
            _ = timer.tick(), if coordinator.has_waiters() => {},
        }
        coordinator.drive();
    }
    coordinator.shutdown().await;
}

#[derive(Default)]
struct Root {
    request: u64,
    discovery_pending: bool,
    relevant: HashSet<Server>,
    ticket: Option<BindTicket>,
}

struct Pass {
    _lease: PassLease,
    generation: u64,
}

type Cancel = Arc<AtomicBool>;

struct Probe {
    cancel: Cancel,
    // A post-claim scan needs to observe writes made by the last lease owner,
    // even if an earlier validation was already in progress.
    again: bool,
}

struct Busy {
    next: At,
    deadline: At,
}

enum Event {
    Discovered(PathBuf, u64, Discovery),
    Validated(&'static ServerSpec, u64, io::Result<CacheStatus>),
    Installed(&'static ServerSpec, u64, Outcome),
}

struct Coordinator {
    writer: Arc<InstallerStateWriter>,
    publication: Arc<Publication>,
    validator: Option<Arc<CacheValidator>>,
    installers: Arc<Installers>,
    host: Option<Host>,
    clock: Clock,
    window: Duration,
    settings: Settings,
    read_sequence: u64,
    // Check and write the npm version record under one lock so a settings
    // change cannot race a probe from the previous generation.
    generation: Arc<Mutex<u64>>,
    roots: HashMap<PathBuf, Root>,
    next_request: u64,
    unsupported: HashSet<Server>,
    tasks: JoinSet<Event>,
    pass: Option<Pass>,
    own_stamp: Option<At>,
    lease_retry: Option<At>,
    probes: HashMap<Server, Probe>,
    busy: HashMap<Server, Busy>,
    installing: HashMap<Server, Cancel>,
    finishing: HashSet<Server>,
    attempts: Attempts,
    // Do not loop on a due result, a lock timeout, or a cache that disappears
    // just as an attempt completes. The next bind or generation can retry.
    attempted: HashSet<Server>,
}

impl Coordinator {
    fn auto(&self) -> bool {
        self.settings.auto && self.installers.enabled()
    }

    fn publish_settings(&self) {
        self.publication.settings_changed(&self.settings);
    }

    fn change_settings(&mut self, sequence: u64, settings: Settings) {
        if sequence <= self.read_sequence {
            return;
        }
        self.read_sequence = sequence;
        if settings == self.settings {
            return;
        }
        *self.generation.lock() += 1;
        self.settings = settings;
        self.attempts = Attempts::default();
        self.attempted.clear();
        if !self.auto() {
            self.lease_retry = None;
        }
        self.publish_settings();
        for spec in ordered().filter(|spec| self.busy.contains_key(spec.id)) {
            self.publication.busy(spec, &self.settings);
        }
        for probe in self.probes.values() {
            probe.cancel.store(true, Ordering::Release);
        }
        self.scan(true);
    }

    fn bind(&mut self, path: PathBuf, ticket: BindTicket) {
        self.next_request += 1;
        let request = self.next_request;
        let root = self.roots.entry(path.clone()).or_default();
        root.request = request;
        root.discovery_pending = true;
        root.ticket = Some(ticket);
        let host = self.host;
        self.tasks.spawn_blocking(move || {
            let discovery = relevance::discover(&path, host);
            Event::Discovered(path, request, discovery)
        });
        self.scan(false);
    }

    fn unbind(&mut self, root: PathBuf) {
        self.roots.remove(&root);
        self.cancel_unneeded();
        if self.roots.is_empty() {
            for probe in self.probes.values() {
                probe.cancel.store(true, Ordering::Release);
            }
            self.busy.clear();
            self.finishing.clear();
            self.lease_retry = None;
        }
    }

    fn cancel_unneeded(&self) {
        if self.roots.values().any(|root| root.discovery_pending) {
            // Until the walk returns this root may still need a running job.
            return;
        }
        for (&server, cancel) in &self.installing {
            if !self
                .roots
                .values()
                .any(|root| root.relevant.contains(server))
            {
                cancel.store(true, Ordering::Release);
            }
        }
    }

    fn scan(&mut self, again: bool) {
        if !self.roots.is_empty() {
            for spec in ordered() {
                self.probe(spec, again);
            }
        }
    }

    fn probe(&mut self, spec: &'static ServerSpec, again: bool) {
        // An install's own lock is not contention. Its completion will probe
        // the cache under whatever settings are current at that point.
        if !spec.supports(self.host) || self.installing.contains_key(spec.id) {
            return;
        }
        if let Some(probe) = self.probes.get_mut(spec.id) {
            probe.again |= again || probe.cancel.load(Ordering::Acquire);
            return;
        }
        let (Some(validator), Some(host)) = (self.validator.clone(), self.host) else {
            return;
        };
        let pin = self.settings.pin(spec).map(str::to_owned);
        let generation = *self.generation.lock();
        let now = (self.clock)();
        let cancel = Arc::new(AtomicBool::new(false));
        self.probes.insert(
            spec.id,
            Probe {
                cancel: Arc::clone(&cancel),
                again: false,
            },
        );
        self.tasks.spawn(async move {
            let status = validator
                .validate(spec, host, pin.as_deref(), now, move || {
                    cancel.load(Ordering::Acquire)
                })
                .await;
            Event::Validated(spec, generation, status)
        });
    }

    fn complete(&mut self, event: Event) {
        match event {
            Event::Discovered(path, request, discovery) => {
                let Some(root) = self
                    .roots
                    .get_mut(&path)
                    .filter(|root| root.request == request)
                else {
                    return;
                };
                root.discovery_pending = false;
                root.relevant = discovery.supported.iter().map(|spec| spec.id).collect();
                for spec in discovery.unsupported {
                    if self.unsupported.insert(spec.id) {
                        log::warn!("[lsp] {}: unsupported installer platform", spec.id);
                    }
                }
                self.attempted.clear();
                self.cancel_unneeded();
            }
            Event::Validated(spec, generation, status) => self.validated(spec, generation, status),
            Event::Installed(spec, generation, outcome) => {
                self.installed(spec, generation, outcome)
            }
        }
    }

    fn validated(
        &mut self,
        spec: &'static ServerSpec,
        generation: u64,
        status: io::Result<CacheStatus>,
    ) {
        let probe = self
            .probes
            .remove(spec.id)
            .expect("one validation per server");
        let current = *self.generation.lock();
        if generation != current || probe.cancel.load(Ordering::Acquire) {
            if !self.roots.is_empty() {
                self.probe(spec, false);
            }
            return;
        }
        self.finishing.remove(spec.id);
        let is_busy = matches!(status, Ok(CacheStatus::Busy));
        let hit = match status {
            Ok(CacheStatus::Hit(install)) => Some(install),
            Ok(CacheStatus::Miss) => None,
            Ok(CacheStatus::Busy) => {
                let now = (self.clock)();
                let busy = self.busy.entry(spec.id).or_insert(Busy {
                    next: now,
                    deadline: now + LOCK_WAIT,
                });
                busy.next = now + LOCK_POLL;
                None
            }
            Ok(CacheStatus::LockTimeout) => {
                self.busy_timeout(spec.id);
                None
            }
            Err(error) => {
                log::warn!("[lsp] {}: cache validation failed: {error}", spec.id);
                None
            }
        };
        if hit.is_none() {
            self.attempts.invalidate(spec.id);
        }
        // A validated hit or miss ends a peer wait; only a new busy result
        // updates that wait's next poll.
        if !is_busy {
            self.busy.remove(spec.id);
        }
        if is_busy {
            // A peer may be rewriting the cache; don't touch it meanwhile.
            // Keep the last validated folder only if current settings still allow its version.
            self.publication.busy(spec, &self.settings);
        } else {
            self.publication.validated(spec.id, hit);
        }
        if probe.again {
            self.probe(spec, false);
        }
    }

    fn installed(&mut self, spec: &'static ServerSpec, generation: u64, outcome: Outcome) {
        self.installing.remove(spec.id);
        match &outcome {
            Outcome::Failed(_, reason) => log::warn!("[lsp] {}: {reason}", spec.id),
            Outcome::Busy => log::warn!("[lsp] {}: install lock contended", spec.id),
            Outcome::Success(_) | Outcome::Cancelled => {}
        }
        if generation == *self.generation.lock() {
            self.attempts.record(spec.id, &outcome, (self.clock)());
            if !matches!(outcome, Outcome::Busy | Outcome::Cancelled) {
                self.attempted.insert(spec.id);
            }
        }
        if !self.roots.is_empty() {
            self.finishing.insert(spec.id);
            self.probe(spec, false);
        }
    }

    fn needed(&self, spec: &ServerSpec) -> bool {
        self.settings.enabled(spec)
            && self
                .roots
                .values()
                .any(|root| !root.discovery_pending && root.relevant.contains(spec.id))
    }

    fn due(&self, spec: &ServerSpec, now: At) -> bool {
        let available = match spec.source {
            InstallSource::Npm(_) => self.installers.npm.is_some(),
            InstallSource::Github(_) => self.installers.github.is_some(),
        };
        available
            && self.needed(spec)
            && !self.attempted.contains(spec.id)
            && self.attempts.due(spec.id, now)
    }

    fn has_waiters(&self) -> bool {
        !self.roots.is_empty() && (!self.busy.is_empty() || self.lease_retry.is_some())
    }

    fn busy_timeout(&mut self, server: Server) {
        self.busy.remove(server);
        self.attempts.invalidate(server);
        self.attempted.insert(server);
        self.publication.validated(server, None);
        log::warn!("[lsp] {server}: {LOCK_TIMEOUT_REASON}");
    }

    fn drive(&mut self) {
        let now = (self.clock)();
        let generation = *self.generation.lock();
        for spec in ordered() {
            if let Some(busy) = self.busy.get(spec.id) {
                if self.probes.contains_key(spec.id) {
                    continue;
                }
                if busy.deadline <= now {
                    self.busy_timeout(spec.id);
                } else if busy.next <= now {
                    self.probe(spec, false);
                }
            }
        }

        if self.installing.is_empty()
            && self
                .pass
                .as_ref()
                .is_some_and(|pass| pass.generation != generation)
        {
            self.pass = None;
        }
        if self.auto() && ordered().any(|spec| self.due(spec, now)) {
            if self.pass.is_none() && self.lease_retry.is_none_or(|retry| retry <= now) {
                self.claim_pass(now, generation);
            }
            if self
                .pass
                .as_ref()
                .is_some_and(|pass| pass.generation == generation)
            {
                for spec in ordered() {
                    if self.due(spec, now)
                        && !self.probes.contains_key(spec.id)
                        && !self.busy.contains_key(spec.id)
                        && !self.installing.contains_key(spec.id)
                    {
                        self.install(spec, generation);
                    }
                }
            }
        } else if !self.roots.values().any(|root| root.discovery_pending) {
            self.lease_retry = None;
            if self.installing.is_empty() && self.finishing.is_empty() {
                self.pass = None;
            }
        }

        let current_pass = self
            .pass
            .as_ref()
            .is_some_and(|pass| pass.generation == generation);
        let inflight = self
            .roots
            .iter()
            .filter_map(|(path, root)| {
                let binaries: HashSet<_> = ordered()
                    .filter(|spec| {
                        root.relevant.contains(spec.id)
                            && (self.busy.contains_key(spec.id)
                                || (self.auto()
                                    && self.settings.enabled(spec)
                                    && (self.installing.contains_key(spec.id)
                                        || self.finishing.contains(spec.id)
                                        || (current_pass && self.due(spec, now)))))
                    })
                    .map(|spec| spec.binary.to_owned())
                    .collect();
                (!binaries.is_empty()).then(|| (path.clone(), binaries))
            })
            .collect();
        self.publication.inflight(inflight);

        // A probe never waits for a peer lock, and neither a busy wait nor an
        // install belongs to the ticket. All non-busy checks are already
        // published when the warning worker wakes.
        if self.probes.is_empty() {
            for root in self
                .roots
                .values_mut()
                .filter(|root| !root.discovery_pending)
            {
                if let Some(ticket) = root.ticket.take() {
                    self.writer.settle(&ticket);
                }
            }
        }
    }

    fn claim_pass(&mut self, now: At, generation: u64) {
        let Some(validator) = self.validator.as_ref().filter(|_| self.host.is_some()) else {
            return;
        };
        match PassLease::try_acquire(validator.paths(), now, self.window, self.own_stamp) {
            Ok(PassClaim::Claimed(lease)) => {
                self.own_stamp = Some(lease.stamp());
                self.lease_retry = None;
                self.pass = Some(Pass {
                    _lease: lease,
                    generation,
                });
                self.scan(true);
            }
            Ok(PassClaim::Busy { retry_at }) => self.lease_retry = Some(retry_at),
            Err(error) => {
                log::warn!("[lsp] could not claim install pass: {error}");
                self.lease_retry =
                    Some(now + TimeDelta::from_std(self.window).expect("bounded lease window"));
            }
        }
    }

    fn install(&mut self, spec: &'static ServerSpec, generation: u64) {
        let (Some(validator), Some(host)) = (self.validator.clone(), self.host) else {
            return;
        };
        let settings = self.settings.clone();
        let installers = Arc::clone(&self.installers);
        let clock = Arc::clone(&self.clock);
        let current = Arc::clone(&self.generation);
        let publication = Arc::clone(&self.publication);
        let cancel = Arc::new(AtomicBool::new(false));
        self.installing.insert(spec.id, Arc::clone(&cancel));
        self.tasks.spawn(async move {
            let now = || clock();
            let cancelled = move || cancel.load(Ordering::Acquire);
            let withdraw = move || publication.validated(spec.id, None);
            let pin = settings.pin(spec);
            let grace_days = settings.grace_days;
            let outcome = match spec.source {
                InstallSource::Npm(_) => {
                    let options = NpmInstallOptions {
                        host,
                        pin,
                        grace_days,
                        now: &now,
                        write_version_check: &|path, record| {
                            let reading = current.lock();
                            if *reading == generation {
                                record.write(path)?;
                            }
                            Ok(())
                        },
                    };
                    installers
                        .npm
                        .as_ref()
                        .expect("available npm installer")
                        .install(&validator, spec, options, cancelled, withdraw)
                        .await
                        .map(Outcome::from)
                }
                InstallSource::Github(_) => {
                    let options = GithubInstallOptions {
                        host,
                        pin,
                        grace_days,
                        now: &now,
                    };
                    installers
                        .github
                        .as_ref()
                        .expect("available GitHub installer")
                        .install(validator.paths(), spec, options, cancelled, withdraw)
                        .await
                        .map(Outcome::from)
                }
            };
            Event::Installed(spec, generation, outcome.unwrap_or_else(Outcome::from))
        });
    }

    async fn shutdown(mut self) {
        self.writer.shutdown();
        for cancel in self
            .installing
            .values()
            .chain(self.probes.values().map(|probe| &probe.cancel))
        {
            cancel.store(true, Ordering::Release);
        }
        // Do not abort install tasks: their process and file cleanup must
        // finish before the pass lease and the runtime are dropped.
        while let Some(joined) = self.tasks.join_next().await {
            if let Ok(Event::Installed(spec, _, Outcome::Failed(_, reason))) = joined {
                log::warn!("[lsp] {}: {reason}", spec.id);
            }
        }
        self.publication.inflight(HashMap::new());
    }
}
