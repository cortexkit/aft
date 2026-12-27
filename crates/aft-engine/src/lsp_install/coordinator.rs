use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aft_base::lsp_install_state::{BindTicket, InstallerStateWriter, PathProgram};
use aft_lsp_install::{
    cache_paths::CachePaths,
    github::GithubInstallOptions,
    lease::{PassClaim, PassLease},
    npm_run::NpmInstallOptions,
    relevance::{self, Discovery},
    tables::{Host, InstallSource, ServerSpec},
    validate::{CacheStatus, CacheValidator},
};
use chrono::TimeDelta;
use parking_lot::Mutex;
use tokio::{sync::mpsc, task::JoinSet, time::Instant};

use super::cancel::Cancel;
use super::schedule::{ordered, At, Attempts, Outcome, Publication, Server, Settings};
use super::warnings::Warnings;
use super::{Clock, Installers, Request};

#[cfg(test)]
#[path = "../../tests/lsp_install_coordinator.rs"]
mod coordinator_tests;

const LOCK_POLL: TimeDelta = TimeDelta::seconds(1);
// Longer than the 15 minutes that the process with the lock may download for.
const LOCK_WAIT: TimeDelta = TimeDelta::minutes(20);
// Cover bursts of short-lived routes. A new language can be missed until the
// first bind after expiry; rebinding does not extend the freshness deadline.
const DISCOVERY_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_IDLE_DISCOVERIES: usize = 128;

pub(super) async fn run(
    writer: Arc<InstallerStateWriter>,
    paths: Option<CachePaths>,
    installers: Installers,
    window: Duration,
    clock: Clock,
    mut rx: mpsc::UnboundedReceiver<Request>,
) {
    let mut path_failures = writer.handle().subscribe_path_failures();
    let mut coordinator = Coordinator::new(writer, paths, installers, window, clock);
    coordinator.publish_settings();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let expiry = coordinator
            .idle_discoveries
            .values()
            .map(|entry| entry.expires)
            .min();
        tokio::select! {
            request = rx.recv() => match request {
                Some(Request::Bind(root, ticket)) => coordinator.bind(root, ticket),
                Some(Request::Settings(sequence, settings)) => coordinator.change_settings(sequence, settings),
                Some(Request::Unbind(root)) => coordinator.unbind(root),
                Some(Request::Observe(work)) => { tokio::spawn(work); }
                #[cfg(all(test, unix))]
                Some(Request::PassCounts(reply)) => {
                    let _ = reply.send((*coordinator.generation.lock(), coordinator.pass_count));
                }
                Some(Request::Shutdown) | None => break,
            },
            found = coordinator.discoveries.join_next(), if !coordinator.discoveries.is_empty() => {
                match found.expect("pending relevance walk") {
                    Ok((path, discovery)) => coordinator.discovered(path, discovery),
                    Err(error) => {
                        log::warn!("LSP relevance walk failed: {error}");
                        break;
                    }
                }
            },
            event = coordinator.tasks.join_next(), if !coordinator.tasks.is_empty() => {
                match event.expect("pending installer task") {
                    Ok(event) => coordinator.complete(event),
                    Err(error) => {
                        log::warn!("LSP installer task failed: {error}");
                        break;
                    }
                }
            },
            _ = async { tokio::time::sleep_until(expiry.expect("idle discovery expiry")).await }, if expiry.is_some() => {
                let now = Instant::now();
                coordinator.idle_discoveries.retain(|_, entry| entry.expires > now);
                continue;
            }
            _ = timer.tick(), if coordinator.has_waiters() => {},
            _ = path_failures.changed() => {},
        }
        coordinator.drive();
    }
    coordinator.shutdown().await;
}

#[derive(Default)]
struct Root {
    discovery: Option<RecentDiscovery>,
    relevant: HashSet<Server>,
    ticket: Option<BindTicket>,
    warnings: Warnings,
}

struct RecentDiscovery {
    discovery: Discovery,
    expires: Instant,
}

impl Root {
    fn log_policy_skips(&mut self, path: &Path, settings: &Settings, installers: &Installers) {
        for spec in ordered().filter(|spec| self.relevant.contains(spec.id)) {
            let reason = if !settings.auto {
                Some("lsp.auto_install is off")
            } else if !settings.enabled(spec) {
                Some("server is disabled by lsp.disabled")
            } else if !installers.available(spec) {
                Some("installer unavailable")
            } else {
                None
            };
            self.warnings.policy(path, spec.id, reason);
        }
    }
}

struct Pass {
    _lease: PassLease,
    generation: u64,
}

enum Finishing {
    Validate,
    Restart,
}

struct Probe {
    cancel: Cancel,
    for_ticket: bool,
    // A post-claim scan needs to observe writes made by the last lease owner,
    // even if an earlier validation was already in progress.
    again: bool,
}

struct Busy {
    next: At,
    deadline: At,
}

struct Installing {
    cancel: Cancel,
    // A single install can serve several roots, including roots that bind
    // while it runs. Keep the participants so a late failure still has a root.
    roots: HashSet<PathBuf>,
}

struct LeaseRetry {
    at: At,
    roots: HashSet<PathBuf>,
}

enum Event {
    Validated(
        &'static ServerSpec,
        u64,
        io::Result<CacheStatus>,
        Option<PathProgram>,
    ),
    Installed(&'static ServerSpec, Outcome),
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
    idle_discoveries: HashMap<PathBuf, RecentDiscovery>,
    // At most one walk per path, even if its last route leaves. An unbound
    // root records a deadline so a late result cannot extend idle retention.
    pending_discoveries: HashMap<PathBuf, Option<Instant>>,
    discoveries: JoinSet<(PathBuf, Discovery)>,
    tasks: JoinSet<Event>,
    pass: Option<Pass>,
    #[cfg(all(test, unix))]
    pass_count: u64,
    own_stamp: Option<At>,
    lease_retry: Option<LeaseRetry>,
    probes: HashMap<Server, Probe>,
    busy: HashMap<Server, Busy>,
    installing: HashMap<Server, Installing>,
    finishing: HashMap<Server, Finishing>,
    quarantined: HashSet<Server>,
    // Every bind checks PATH again. A cached managed binary remains published
    // so startup can fall back to it without waiting for the installer.
    on_path: HashMap<Server, PathProgram>,
    attempts: Attempts,
    // Do not loop on a due result, a lock timeout, or a cache that disappears
    // just as an attempt completes. The next bind or generation can retry.
    attempted: HashSet<Server>,
}

impl Coordinator {
    fn new(
        writer: Arc<InstallerStateWriter>,
        paths: Option<CachePaths>,
        installers: Installers,
        window: Duration,
        clock: Clock,
    ) -> Self {
        Self {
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
            idle_discoveries: HashMap::new(),
            pending_discoveries: HashMap::new(),
            discoveries: JoinSet::new(),
            tasks: JoinSet::new(),
            pass: None,
            #[cfg(all(test, unix))]
            pass_count: 0,
            own_stamp: None,
            lease_retry: None,
            probes: HashMap::new(),
            busy: HashMap::new(),
            installing: HashMap::new(),
            finishing: HashMap::new(),
            quarantined: HashSet::new(),
            on_path: HashMap::new(),
            attempts: Attempts::default(),
            attempted: HashSet::new(),
        }
    }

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
        {
            let mut generation = self.generation.lock();
            for spec in ordered().filter(|spec| !settings.keeps_install(spec, &self.settings)) {
                if let Some(install) = self.installing.get(spec.id) {
                    install.cancel.request();
                }
            }
            *generation += 1;
        }
        self.settings = settings;
        // Settings change policy, not the filesystem evidence for relevance.
        for (path, root) in &mut self.roots {
            root.log_policy_skips(path, &self.settings, &self.installers);
        }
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
            probe.cancel.request();
        }
        self.scan(true);
    }

    fn bind(&mut self, path: PathBuf, ticket: BindTicket) {
        let root = self.roots.entry(path.clone()).or_default();
        root.ticket = Some(ticket);
        let cached = root
            .discovery
            .take()
            .or_else(|| self.idle_discoveries.remove(&path))
            .filter(|entry| entry.expires > Instant::now());
        self.scan(false);
        if let Some(cached) = cached {
            self.apply_discovery(path, cached);
            return;
        }
        match self.pending_discoveries.entry(path.clone()) {
            Entry::Occupied(mut pending) => *pending.get_mut() = None,
            Entry::Vacant(pending) => {
                pending.insert(None);
                let host = self.host;
                self.discoveries.spawn_blocking(move || {
                    let discovery = relevance::discover(&path, host);
                    (path, discovery)
                });
            }
        }
    }

    fn unbind(&mut self, root: PathBuf) {
        if let Some(bound) = self.roots.remove(&root) {
            if let Some(entry) = bound.discovery {
                self.remember_discovery(root.clone(), entry);
            } else if let Some(expiry) = self.pending_discoveries.get_mut(&root) {
                *expiry = Some(Instant::now() + DISCOVERY_TTL);
            }
        }
        if let Some(retry) = &mut self.lease_retry {
            retry.roots.remove(&root);
            if retry.roots.is_empty() {
                self.lease_retry = None;
            }
        }
        self.cancel_unneeded();
        if self.roots.is_empty() {
            for probe in self.probes.values() {
                probe.cancel.request();
            }
            self.busy.clear();
            self.finishing.clear();
            self.lease_retry = None;
        }
    }

    fn remember_discovery(&mut self, path: PathBuf, entry: RecentDiscovery) {
        if entry.expires <= Instant::now() {
            return;
        }
        self.idle_discoveries.insert(path, entry);
        if self.idle_discoveries.len() > MAX_IDLE_DISCOVERIES {
            let oldest = self
                .idle_discoveries
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(path, _)| path.clone())
                .expect("idle discoveries exceed the cap");
            self.idle_discoveries.remove(&oldest);
        }
    }

    fn cancel_unneeded(&self) {
        if self.roots.values().any(|root| root.discovery.is_none()) {
            // Until the walk returns this root may still need a running job.
            return;
        }
        for (&server, install) in &self.installing {
            if !self
                .roots
                .values()
                .any(|root| root.relevant.contains(server))
            {
                install.cancel.request();
            }
        }
    }

    fn scan(&mut self, again: bool) {
        if !self.roots.is_empty() {
            for spec in ordered() {
                self.probe(spec, again, true);
            }
        }
    }

    fn probe(&mut self, spec: &'static ServerSpec, again: bool, for_ticket: bool) {
        // An install's own lock is not contention. Its completion will probe
        // the cache under whatever settings are current at that point.
        if !spec.supports(self.host)
            || self.installing.contains_key(spec.id)
            || self.quarantined.contains(spec.id)
        {
            return;
        }
        if let Some(probe) = self.probes.get_mut(spec.id) {
            probe.again |= again;
            probe.for_ticket |= for_ticket;
            return;
        }
        let (Some(validator), Some(host)) = (self.validator.clone(), self.host) else {
            return;
        };
        let pin = self.settings.pin(spec).map(str::to_owned);
        // A pin asks for that exact version, which only AFT's own copy has for sure.
        let on_path = (pin.is_none() && matches!(spec.source, InstallSource::Github(_)))
            .then(|| Arc::clone(&self.installers.on_path));
        let generation = *self.generation.lock();
        let now = (self.clock)();
        let cancel = Cancel::default();
        self.probes.insert(
            spec.id,
            Probe {
                cancel: cancel.clone(),
                for_ticket,
                again: false,
            },
        );
        self.tasks.spawn(async move {
            #[cfg(debug_assertions)]
            pause_cache_validation_for_test(&cancel).await;
            let path_program = if let Some(on_path) = on_path {
                tokio::task::spawn_blocking(move || on_path(spec.binary))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let status = validator
                .validate(spec, host, pin.as_deref(), now, move || cancel.requested())
                .await;
            Event::Validated(spec, generation, status, path_program)
        });
    }

    fn discovered(&mut self, path: PathBuf, discovery: Discovery) {
        let idle_expiry = self
            .pending_discoveries
            .remove(&path)
            .expect("pending relevance walk");
        let entry = RecentDiscovery {
            discovery,
            expires: idle_expiry.unwrap_or_else(|| Instant::now() + DISCOVERY_TTL),
        };
        if idle_expiry.is_some() {
            self.remember_discovery(path, entry);
        } else {
            self.apply_discovery(path, entry);
        }
    }

    fn apply_discovery(&mut self, path: PathBuf, entry: RecentDiscovery) {
        let root = self.roots.get_mut(&path).expect("bound discovery root");
        let discovery = &entry.discovery;
        root.relevant = discovery.supported.iter().map(|spec| spec.id).collect();
        self.attempted
            .retain(|server| !root.relevant.contains(server));
        root.warnings.retain(|server| {
            root.relevant.contains(server)
                || discovery.unsupported.iter().any(|spec| spec.id == server)
        });
        for spec in &discovery.unsupported {
            root.warnings
                .policy(&path, spec.id, Some("unsupported installer platform"));
        }
        root.log_policy_skips(&path, &self.settings, &self.installers);
        for server in &root.relevant {
            if let Some(install) = self.installing.get_mut(server) {
                install.roots.insert(path.clone());
            }
        }
        root.discovery = Some(entry);
        self.cancel_unneeded();
    }

    fn complete(&mut self, event: Event) {
        match event {
            Event::Validated(spec, generation, status, path_program) => {
                self.validated(spec, generation, status, path_program)
            }
            Event::Installed(spec, outcome) => self.installed(spec, outcome),
        }
    }

    fn validated(
        &mut self,
        spec: &'static ServerSpec,
        generation: u64,
        status: io::Result<CacheStatus>,
        path_program: Option<PathProgram>,
    ) {
        let probe = self
            .probes
            .remove(spec.id)
            .expect("one validation per server");
        let current = *self.generation.lock();
        if generation != current || probe.cancel.requested() {
            if !self.roots.is_empty() {
                self.probe(spec, false, probe.for_ticket);
            }
            return;
        }
        if matches!(self.finishing.get(spec.id), Some(Finishing::Validate)) {
            self.finishing.remove(spec.id);
        }
        if let Some(path_program) = path_program {
            if self.on_path.insert(spec.id, path_program).is_none() {
                log::info!(
                    "LSP {} on PATH is used; AFT doesn't download its own",
                    spec.binary
                );
            }
        } else {
            self.on_path.remove(spec.id);
        }
        let is_busy = matches!(status, Ok(CacheStatus::Busy));
        let hit = match status {
            Ok(CacheStatus::Hit(install)) => Some(install),
            Ok(CacheStatus::Miss) => None,
            Ok(CacheStatus::Busy) => {
                self.defer_for_lock(spec);
                None
            }
            Ok(CacheStatus::LockTimeout) => {
                self.busy_timeout(spec.id);
                None
            }
            Err(error) => {
                log::warn!("LSP {}: cache validation failed: {error}", spec.id);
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
            self.publication.validated(spec.id, hit);
        }
        if probe.again {
            self.probe(spec, false, probe.for_ticket);
        }
    }

    fn installed(&mut self, spec: &'static ServerSpec, outcome: Outcome) {
        // Keep a replacement from starting while the install task is still
        // working, including while it releases the package lock and cleans up.
        let install = self
            .installing
            .remove(spec.id)
            .expect("one install per server");
        let outcome = if install.cancel.requested()
            && !matches!(outcome, Outcome::TerminationUnconfirmed(_))
        {
            Outcome::Cancelled
        } else {
            outcome
        };
        self.log_outcome(spec.id, &install, &outcome);
        if matches!(outcome, Outcome::TerminationUnconfirmed(_)) {
            self.quarantined.insert(spec.id);
            self.publication.validated(spec.id, None);
            return;
        }
        self.attempts.record(spec.id, &outcome, (self.clock)());
        if matches!(outcome, Outcome::Busy) {
            // A peer won the lock after validation. No install ran, so wait
            // for the next cache poll instead of consuming the attempt.
            if !self.roots.is_empty() {
                self.defer_for_lock(spec);
            }
            return;
        }
        let cancelled = matches!(outcome, Outcome::Cancelled);
        let finishing = if cancelled && self.auto() && self.settings.enabled(spec) {
            // A still-eligible replacement may need a new pass and cache
            // scan. Don't settle held warnings in between the two attempts.
            Finishing::Restart
        } else {
            if !cancelled {
                self.attempted.insert(spec.id);
            }
            Finishing::Validate
        };
        if !self.roots.is_empty() {
            // The cache probe, not the installer exit status, determines whether
            // readers have a usable binary after the attempt.
            self.finishing.insert(spec.id, finishing);
            self.probe(spec, false, false);
        }
    }

    fn log_outcome(&mut self, server: Server, install: &Installing, outcome: &Outcome) {
        for path in &install.roots {
            if let Some(root) = self
                .roots
                .get_mut(path)
                .filter(|r| r.relevant.contains(server))
            {
                root.warnings.outcome(path, server, outcome);
            } else {
                Warnings::default().outcome(path, server, outcome);
            }
        }
    }

    fn needed(&self, spec: &ServerSpec) -> bool {
        self.settings.enabled(spec)
            && self
                .roots
                .values()
                .any(|root| root.discovery.is_some() && root.relevant.contains(spec.id))
    }

    fn due(&self, spec: &ServerSpec, now: At) -> bool {
        self.installers.available(spec)
            && self.needed(spec)
            && !self.quarantined.contains(spec.id)
            && self.on_path.get(spec.id).is_none_or(|program| {
                !self.publication.has_install(spec.id)
                    && self
                        .writer
                        .handle()
                        .failed_path_program(spec.binary)
                        .as_ref()
                        == Some(program)
            })
            && !self.attempted.contains(spec.id)
            && self.attempts.due(spec.id, now)
    }

    fn has_waiters(&self) -> bool {
        !self.roots.is_empty() && (!self.busy.is_empty() || self.lease_retry.is_some())
    }

    fn lease_roots(&self, now: At) -> HashSet<PathBuf> {
        self.roots
            .iter()
            .filter(|(_, root)| {
                root.discovery.is_some()
                    && ordered().any(|spec| root.relevant.contains(spec.id) && self.due(spec, now))
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn defer_for_lock(&mut self, spec: &ServerSpec) {
        let now = (self.clock)();
        let next = now + LOCK_POLL;
        self.busy
            .entry(spec.id)
            .or_insert(Busy {
                next,
                deadline: now + LOCK_WAIT,
            })
            .next = next;
        // A peer may be rewriting the cache. Keep the last validated folder
        // only if current settings still allow its version.
        self.publication.busy(spec, &self.settings);
    }

    fn busy_timeout(&mut self, server: Server) {
        self.busy.remove(server);
        self.attempts.invalidate(server);
        self.attempted.insert(server);
        self.publication.validated(server, None);
        for (path, root) in &mut self.roots {
            if root.relevant.contains(server) {
                root.warnings.lock_timeout(path, server);
            }
        }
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
                    self.probe(spec, false, false);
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
            if self.pass.is_none() {
                let roots = self.lease_roots(now);
                if let Some(retry) = &mut self.lease_retry {
                    if retry.roots.is_disjoint(&roots) {
                        self.lease_retry = None;
                    } else {
                        retry.roots = roots.clone();
                    }
                }
                if self
                    .lease_retry
                    .as_ref()
                    .is_none_or(|retry| retry.at <= now)
                {
                    self.claim_pass(now, generation, roots);
                }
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
        } else if !self.roots.values().any(|root| root.discovery.is_none()) {
            self.lease_retry = None;
            self.finishing
                .retain(|_, finish| matches!(finish, Finishing::Validate));
            if self.installing.is_empty() && self.finishing.is_empty() {
                self.pass = None;
            }
        }

        self.publish_inflight();

        // A ticket waits for its non-busy scan, not for background polls or
        // an install's post-completion validation unless its scan joined it.
        if !self.probes.values().any(|probe| probe.for_ticket) {
            for root in self
                .roots
                .values_mut()
                .filter(|root| root.discovery.is_some())
            {
                if let Some(ticket) = root.ticket.take() {
                    self.writer.settle(&ticket);
                }
            }
        }
    }

    fn publish_inflight(&self) {
        let inflight = self
            .roots
            .iter()
            .filter_map(|(path, root)| {
                // A rebind keeps its last known relevance until the new walk
                // returns. Rediscovery alone must not end an existing flight.
                let binaries: HashSet<_> = ordered()
                    .filter(|spec| {
                        root.relevant.contains(spec.id)
                            && (self.busy.contains_key(spec.id)
                                || self.installing.contains_key(spec.id)
                                || match self.finishing.get(spec.id) {
                                    Some(Finishing::Validate) => true,
                                    Some(Finishing::Restart) => {
                                        self.auto() && self.settings.enabled(spec)
                                    }
                                    None => false,
                                })
                    })
                    .map(|spec| spec.binary.to_owned())
                    .collect();
                (!binaries.is_empty()).then(|| (path.clone(), binaries))
            })
            .collect();
        self.publication.inflight(inflight);
    }

    fn claim_pass(&mut self, now: At, generation: u64, roots: HashSet<PathBuf>) {
        let Some(validator) = self.validator.as_ref().filter(|_| self.host.is_some()) else {
            return;
        };
        match PassLease::try_acquire(validator.paths(), now, self.window, self.own_stamp) {
            Ok(PassClaim::Claimed(lease)) => {
                #[cfg(all(test, unix))]
                {
                    self.pass_count += 1;
                }
                self.own_stamp = Some(lease.stamp());
                self.lease_retry = None;
                self.pass = Some(Pass {
                    _lease: lease,
                    generation,
                });
                self.scan(true);
            }
            Ok(PassClaim::Busy { retry_at }) => {
                self.lease_retry = Some(LeaseRetry {
                    at: retry_at,
                    roots,
                });
            }
            Err(error) => {
                log::warn!("LSP installer: could not claim install pass: {error}");
                let at = now + TimeDelta::from_std(self.window).expect("bounded lease window");
                self.lease_retry = Some(LeaseRetry { at, roots });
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
        let cancel = Cancel::default();
        self.finishing.remove(spec.id);
        let roots = self
            .roots
            .iter()
            .filter(|(_, root)| root.relevant.contains(spec.id))
            .map(|(path, _)| path.clone())
            .collect();
        self.installing.insert(
            spec.id,
            Installing {
                cancel: cancel.clone(),
                roots,
            },
        );
        // The installer can withdraw a folder as soon as it starts. Readers
        // must already see which roots scheduled that work.
        self.publish_inflight();
        self.tasks.spawn(async move {
            let now = || clock();
            let cancelled = move || cancel.requested();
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
            Event::Installed(spec, outcome.unwrap_or_else(Outcome::from))
        });
    }

    async fn shutdown(mut self) {
        self.writer.shutdown();
        self.publication.inflight(HashMap::new());
        for cancel in self
            .installing
            .values()
            .map(|install| &install.cancel)
            .chain(self.probes.values().map(|probe| &probe.cancel))
        {
            cancel.request();
        }
        // Relevance walks do not own installer locks. Don't let a slow disk
        // walk hold the shutdown open beyond the runtime's blocking-pool bound.
        self.discoveries.abort_all();
        // Do not abort install tasks: their process and file cleanup must
        // finish before the pass lease and the runtime are dropped.
        while let Some(joined) = self.tasks.join_next().await {
            if let Ok(Event::Installed(spec, outcome)) = joined {
                if matches!(outcome, Outcome::TerminationUnconfirmed(_)) {
                    self.publication.validated(spec.id, None);
                }
                if let Some(install) = self.installing.remove(spec.id) {
                    self.log_outcome(spec.id, &install, &outcome);
                }
            }
        }
    }
}

// Used by configure_waits_for_cache_validation_only_in_warning_work.
#[cfg(debug_assertions)]
async fn pause_cache_validation_for_test(cancel: &Cancel) {
    let Some(delay_ms) = std::env::var("AFT_TEST_LSP_CACHE_VALIDATION_DELAY_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    else {
        return;
    };
    let Some(release) =
        std::env::var_os("AFT_TEST_LSP_CACHE_VALIDATION_RELEASE").map(PathBuf::from)
    else {
        return;
    };
    if let Some(signal) = std::env::var_os("AFT_TEST_LSP_CACHE_VALIDATION_SIGNAL") {
        let _ = std::fs::write(signal, b"validating");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(delay_ms);
    while !cancel.requested() && !release.exists() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(20))).await;
    }
}
