//! The wait for the person's answer to a sudo card.
//!
//! A sudo command is checked first and answers with a plan instead of waiting
//! for the person. The held call waits here, under the same stop signals as
//! every other permission card, and then dispatches the command again with the
//! approval. No executor worker, project lane or startup budget is held while
//! the person decides: only the card's own expiry limits the wait.

use super::*;
use aft_engine::local_secret::refusal::{NothingGiven, Program, Refusal};
use aft_engine::local_secret::sudo;
use aft_engine::local_secret::sudo_approval::{SudoGrant, SudoPlan};
use aft_engine::secret::vault::Material;

pub(in crate::subc) use aft_engine::local_secret::sudo_approval::{is_grant, requested};

type Approved = aft_engine::local_secret::approval::Approved<Material>;

/// The approval a checked sudo command answered that it needs.
pub(in crate::subc) fn plan(response: &Response) -> Option<SudoPlan> {
    SudoPlan::from_response(response)
}

/// The ordinary refusal inside that answer, for a call that can't be held.
pub(in crate::subc) fn without_plan(mut response: Response) -> Response {
    SudoPlan::remove_from(&mut response);
    response
}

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

fn refused(call: &HeldCall, refusal: Refusal<'_>) -> Option<(Response, Option<String>)> {
    Some((
        Response::error(
            &call.request_id,
            refusal.code(),
            refusal.render_for(Program::Sudo),
        ),
        None,
    ))
}

pub(super) fn unavailable(call: &HeldCall) -> Option<(Response, Option<String>)> {
    refused(call, Refusal::SecretApprovalUnavailable)
}

fn not_started() -> Refusal<'static> {
    Refusal::nothing(Program::Sudo, NothingGiven::SudoNotStarted)
}

/// Ask the person about `plan` and, if they approve, run the command once.
pub(super) async fn run<F, Fut>(
    call: &HeldCall,
    plan: SudoPlan,
    rerun: &mut F,
) -> Option<(Response, Option<String>)>
where
    F: FnMut(AskRoute, Vec<String>) -> Fut,
    Fut: Future<Output = Option<(Response, String)>>,
{
    if !can_wait(call) {
        return unavailable(call);
    }
    let route_hold = Arc::new(RouteHold::for_call(call));
    // The time a program's person takes counts toward its run's allowance for
    // later permission cards, but doesn't cut this card short.
    let waiting = run_permission_budget(call).map(|budget| budget.wait(call.route, call.corr));
    let answer = answer(call, plan.clone(), &route_hold).await;
    drop(waiting);
    let approved = match answer {
        Answer::Approved(approved) => approved,
        Answer::Refused(refusal) => return refused(call, refusal),
        Answer::Abandoned => return None,
    };
    let may_start = {
        let call = call.clone();
        let route_hold = Arc::clone(&route_hold);
        move || stop_signal(&call, &route_hold).is_none()
    };
    let grant = match SudoGrant::new(plan, approved, may_start) {
        Ok(grant) => grant,
        Err(refusal) => return refused(call, refusal),
    };
    if approved_command_started(call, grant.id()).await.is_err() {
        return refused(call, not_started());
    }
    let route = match access_grants::ask_route(&call.identity) {
        AskRoute::Consent { .. } => approved_route(call, Vec::new()),
        other => other,
    };
    let running = rerun(route, vec![grant.id().to_owned()]);
    // The grant outlives the dispatch: an approval that the command didn't take
    // is withdrawn when this call ends, however it ends.
    let result = finish_approved_run(call, &route_hold, running).await;
    drop(grant);
    result.map(|(response, text)| (response, Some(text)))
}

enum Answer {
    Approved(Approved),
    Refused(Refusal<'static>),
    /// Nobody waits for this call any more; the caller sends nothing.
    Abandoned,
}

async fn answer(call: &HeldCall, plan: SudoPlan, route_hold: &RouteHold) -> Answer {
    // File no card for a call that ended while its command was being checked.
    if let Some(stop) = stop_signal(call, route_hold) {
        return stopped(stop);
    }
    let Some(db) = call
        .executor
        .actor_context(&call.identity.root)
        .and_then(|ctx| ctx.db())
    else {
        return Answer::Refused(Refusal::SecretApprovalUnavailable);
    };
    let identity = call.identity.clone();
    // Every early return below drops this wait, which wipes a password that
    // arrived meanwhile and withdraws the card. Only a card with the vault's
    // statement stays open: a late yes counts for the next identical command,
    // and the vault keeps the password until that command asks for it.
    let mut waiting = sudo::wait_for_person(async move {
        let (broker, request) = {
            let _identity = super::super::secret_consent::SecretIdentityGuard::install(identity);
            plan.broker(db)?
        };
        broker.sudo(request).await
    });
    loop {
        tokio::select! {
            biased;
            answer = &mut waiting => {
                return match answer {
                    Ok(Ok(approved)) => match stop_signal(call, route_hold) {
                        Some(stop) => {
                            sudo::discard(approved);
                            stopped(stop)
                        }
                        None => Answer::Approved(approved),
                    },
                    Ok(Err(refusal)) => Answer::Refused(refusal),
                    Err(error) => {
                        log::warn!("sudo approval wait failed: {error}");
                        Answer::Refused(not_started())
                    }
                };
            }
            _ = tokio::time::sleep(SIGNAL_POLL) => {
                if let Some(stop) = stop_signal(call, route_hold) {
                    return stopped(stop);
                }
            }
        }
    }
}

/// A card for a typed password goes away with the call for every kind of stop. A
/// dropped connection or a restart can't keep it for a retry as other cards do,
/// because the key that opens the password exists only in this wait.
fn stopped(stop: Stop) -> Answer {
    match stop {
        Stop::RunEnded => {
            Answer::Refused(Refusal::nothing(Program::Sudo, NothingGiven::AskerEnded))
        }
        Stop::Withdraw | Stop::Detach => Answer::Abandoned,
    }
}

#[cfg(test)]
#[path = "sudo_tests.rs"]
mod tests;
