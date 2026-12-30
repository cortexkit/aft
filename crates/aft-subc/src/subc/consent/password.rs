//! The held wait for the person's answer to a command's password card.
//!
//! The command is checked first and answers with a plan instead of waiting
//! for the person. The held call waits here, under the same stop signals as
//! every other permission card, and then dispatches the command again with the
//! approval. No executor worker, project lane or startup budget is held while
//! the person decides: only the card's own expiry limits the wait.

use super::*;
pub(in crate::subc) use aft_engine::local_secret::password_approval::{
    is_input_grant, is_sudo_grant, requested, Plan,
};
use aft_engine::local_secret::password_approval::{Approval, Failure, Grant};
use aft_engine::local_secret::refusal::NothingGiven;
use aft_engine::local_secret::sudo;

/// Whether a reply can still reach this call after the person answered. A
/// program that can't receive its result later than its request's first reply
/// gets no card, like for every other permission.
fn can_wait(call: &HeldCall) -> bool {
    call.identity.run_owner.is_none()
        || matches!(
            access_grants::ask_route(&call.identity),
            AskRoute::Consent { .. }
        )
}

pub(super) fn unavailable(call: &HeldCall, plan: &Plan) -> Option<(Response, Option<String>)> {
    Some((plan.refused(&call.request_id, plan.unavailable()), None))
}

/// Ask the person about `plan` and, if they approve, run the command once.
pub(super) async fn run<F, Fut>(
    call: &HeldCall,
    mut plan: Plan,
    ordinary: Option<(AskRoute, Vec<String>)>,
    rerun: &mut F,
) -> Option<(Response, Option<String>)>
where
    F: FnMut(AskRoute, Vec<String>) -> Fut,
    Fut: Future<Output = Option<(Response, String)>>,
{
    if !can_wait(call) {
        return unavailable(call, &plan);
    }
    let route_hold = Arc::new(RouteHold::for_call(call));
    // The time a program's person takes counts toward its run's allowance for
    // later permission cards, but doesn't cut this card short.
    let waiting = run_permission_budget(call).map(|budget| budget.wait(call.route, call.corr));
    let mut answer_result = answer(call, plan.clone(), &route_hold).await;
    let retry = match &answer_result {
        Answer::Refused(failure) => plan.stale_retry(failure),
        _ => None,
    };
    if let Some(retry) = retry {
        // A stale-image retry can hash a file, but does not occupy a project lane.
        match tokio::task::spawn_blocking(retry).await {
            Ok(Ok(refreshed)) => {
                plan = refreshed;
                answer_result = answer(call, plan.clone(), &route_hold).await;
            }
            Ok(Err(failure)) => answer_result = Answer::Refused(failure),
            Err(_) => answer_result = Answer::Refused(plan.stopped(NothingGiven::SudoNotStarted)),
        }
    }
    drop(waiting);
    let approved = match answer_result {
        Answer::Approved(approved) => approved,
        Answer::Refused(refusal) => return Some((plan.refused(&call.request_id, refusal), None)),
        Answer::Abandoned => return None,
    };
    let may_start = {
        let call = call.clone();
        let route_hold = Arc::clone(&route_hold);
        move || stop_signal(&call, &route_hold).is_none()
    };
    let grant = match Grant::new(plan.clone(), approved, may_start) {
        Ok(grant) => grant,
        Err(refusal) => return Some((plan.refused(&call.request_id, refusal), None)),
    };
    if approved_command_started(call, grant.id()).await.is_err() {
        return Some((
            plan.refused(&call.request_id, plan.stopped(NothingGiven::SudoNotStarted)),
            None,
        ));
    }
    let (route, mut permissions) = ordinary.unwrap_or_else(|| {
        let route = match access_grants::ask_route(&call.identity) {
            AskRoute::Consent { .. } => approved_route(call, Vec::new()),
            other => other,
        };
        (route, Vec::new())
    });
    permissions.push(grant.id().to_owned());
    let running = rerun(route, permissions);
    // The grant outlives the dispatch: an approval that the command didn't take
    // is withdrawn when this call ends, however it ends.
    let result = finish_approved_run(call, &route_hold, running).await;
    drop(grant);
    result.map(|(response, text)| (Plan::without_plan(response), Some(text)))
}

enum Answer {
    Approved(Approval),
    Refused(Failure),
    /// Nobody waits for this call any more; the caller sends nothing.
    Abandoned,
}

async fn answer(call: &HeldCall, plan: Plan, route_hold: &RouteHold) -> Answer {
    // File no card for a call that ended while its command was being checked.
    if let Some(stop) = stop_signal(call, route_hold) {
        return stopped(&plan, stop);
    }
    let Some(db) = call
        .executor
        .actor_context(&call.identity.root)
        .and_then(|ctx| ctx.db())
    else {
        return Answer::Refused(plan.unavailable());
    };
    let identity = call.identity.clone();
    let asking = plan.clone();
    // Dropping the wait wipes anything that arrived meanwhile. The broker
    // also ends the question unless the vault's signed sudo request can be
    // reused: a late yes to that card can count for the next identical sudo.
    let mut waiting = sudo::wait_for_person(async move {
        let wait = {
            let _identity = super::super::secret_consent::SecretIdentityGuard::install(identity);
            asking.ask(db)?
        };
        wait.await
    });
    loop {
        tokio::select! {
            biased;
            answer = &mut waiting => {
                return match answer {
                    Ok(Ok(approved)) => match stop_signal(call, route_hold) {
                        Some(stop) => {
                            sudo::discard(approved);
                            stopped(&plan, stop)
                        }
                        None => Answer::Approved(approved),
                    },
                    Ok(Err(refusal)) => Answer::Refused(refusal),
                    Err(error) => {
                        if matches!(plan, Plan::Sudo(_)) {
                            tracing::warn!(%error, "sudo approval wait failed");
                        }
                        Answer::Refused(plan.stopped(NothingGiven::SudoNotStarted))
                    }
                };
            }
            _ = tokio::time::sleep(SIGNAL_POLL) => {
                if let Some(stop) = stop_signal(call, route_hold) {
                    return stopped(&plan, stop);
                }
            }
        }
    }
}

/// Stops drop the current wait. Only a stop that still has a reply route
/// returns a refusal to the caller.
fn stopped(plan: &Plan, stop: Stop) -> Answer {
    match stop {
        Stop::RunEnded => Answer::Refused(plan.stopped(NothingGiven::AskerEnded)),
        Stop::Withdraw | Stop::Detach => Answer::Abandoned,
    }
}

#[cfg(test)]
#[path = "sudo_tests.rs"]
mod tests;
