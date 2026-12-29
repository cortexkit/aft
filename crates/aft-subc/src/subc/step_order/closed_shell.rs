//! A shell writer can outlive the route its reply was meant for.

use super::*;
use crate::bash_background::CommandEnd;
use futures_util::stream::FuturesUnordered;
use std::future::Future;
use tokio::sync::watch;

#[derive(Default)]
pub(super) struct Shell {
    closed_at: Option<Instant>,
    completion: Option<watch::Receiver<CommandEnd>>,
    ended_without_task: bool,
}

impl Shell {
    pub(super) fn route_closed(&self) -> bool {
        self.closed_at.is_some()
    }

    fn end(&self) -> CommandEnd {
        if self.ended_without_task {
            return CommandEnd::Finished;
        }
        let Some(completion) = &self.completion else {
            return CommandEnd::Unconfirmed;
        };
        match *completion.borrow() {
            CommandEnd::Pending if completion.has_changed().is_err() => CommandEnd::Unconfirmed,
            end => end,
        }
    }

    fn fallback_at(&self) -> Option<Instant> {
        self.closed_at
            .filter(|_| self.end() == CommandEnd::Unconfirmed)
            .map(|closed| closed + RECENT_IDLE)
    }
}

impl Registry {
    pub(super) fn waits_for_closed_shell_end(&self, request: Request) -> bool {
        self.closed_shells.contains(&request)
            && self.calls[&request]
                .shell
                .as_ref()
                .is_some_and(|shell| shell.completion.is_some())
    }

    pub(super) fn close_shells(&mut self, route: RouteChannel, now: Instant) {
        for (&request, call) in self
            .calls
            .iter_mut()
            .filter(|(request, _)| request.0 == route)
        {
            if let Some(shell) = &mut call.shell {
                shell.closed_at.get_or_insert(now);
                self.closed_shells.insert(request);
            }
        }
        self.settle_closed_shells(now);
    }

    pub(super) fn settle_closed_shells(&mut self, now: Instant) {
        let ended: Vec<_> = self
            .closed_shells
            .iter()
            .filter_map(|&request| {
                let shell = self.calls[&request].shell.as_ref().unwrap();
                if shell.end() == CommandEnd::Finished {
                    Some((request, Reason::Handoff))
                } else if shell.fallback_at().is_some_and(|at| now >= at) {
                    Some((request, Reason::Deadline))
                } else {
                    None
                }
            })
            .collect();
        for (request, why) in ended {
            self.settle(request, now, why);
        }
    }

    pub(super) fn closed_shell_deadline(&self) -> Option<Instant> {
        self.closed_shells
            .iter()
            .filter_map(|request| self.calls[request].shell.as_ref()?.fallback_at())
            .min()
    }

    pub(super) fn closed_shell_changes(
        &self,
    ) -> FuturesUnordered<impl Future<Output = ()> + use<>> {
        self.closed_shells
            .iter()
            .filter_map(|request| {
                let shell = self.calls[request].shell.as_ref()?;
                Some(shell.completion.as_ref()?.clone())
            })
            .filter_map(|mut completion| {
                let subscribed = completion.has_changed().is_ok();
                let current = *completion.borrow_and_update();
                // Recheck the gate if the end changed after the readiness scan.
                // A sender that already went away is handled by the fallback timer.
                (subscribed || current == CommandEnd::Finished).then_some(async move {
                    if current != CommandEnd::Finished {
                        let _ = completion.wait_for(|end| *end != current).await;
                    }
                })
            })
            .collect()
    }
}

impl StepOrder {
    pub(in crate::subc) fn tracks_shell_end(&self, route: RouteChannel, corr: u64) -> bool {
        self.registry
            .lock()
            .unwrap()
            .calls
            .get(&(route, corr))
            .is_some_and(|call| call.shell.is_some())
    }

    pub(in crate::subc) fn shell_completion(
        &self,
        route: RouteChannel,
        corr: u64,
        completion: watch::Receiver<CommandEnd>,
    ) {
        let mut registry = self.registry.lock().unwrap();
        if let Some(shell) = registry
            .calls
            .get_mut(&(route, corr))
            .and_then(|call| call.shell.as_mut())
        {
            shell.completion = Some(completion);
            if shell.route_closed() {
                self.changed.notify_one();
            }
        }
    }

    pub(in crate::subc) fn shell_ended_without_task(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        if let Some(shell) = registry
            .calls
            .get_mut(&(route, corr))
            .and_then(|call| call.shell.as_mut())
        {
            shell.ended_without_task = true;
            if shell.route_closed() {
                self.changed.notify_one();
            }
        }
    }
}
