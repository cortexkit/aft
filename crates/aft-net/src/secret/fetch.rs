//! Addressed fetch secret use, independent of the route that stamped its scopes.

use super::call_context::{current_call_scopes, current_secret_consent_context};
use super::consent::{CardNow, OpenCard};
use super::requests::{ApprovalMetadata, UseError};
use super::LabelOutcome;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) enum FetchDecision {
    Proceed(super::UseAnswer),
    Refuse(LabelOutcome),
    InvalidPlan(&'static str),
}

/// Why a fetch ended without its keys.
enum Stop {
    Because(UseError),
    /// The longest wait for a person or the call's reply time was over.
    OutOfTime,
}

#[rustfmt::skip]
aft_base::test_support_visibility! {

pub(crate) fn fetch_consent_refusal(
    label: &str,
    host: &str,
    reason: crate::secret::requests::UseError,
    held: &crate::url_fetch::HeldKeys,
) -> LabelOutcome {
    use crate::secret::requests::UseError;
    if matches!(reason, UseError::Indeterminate) {
        let outcome = crate::secret::outcome_for(label, &crate::secret::UseAnswer::Unavailable);
        return match outcome {
            LabelOutcome::Refuse { code, message } => LabelOutcome::Refuse {
                code,
                message: held.sanitize_detail(&message),
            },
            other => other,
        };
    }
    let message = crate::secret::requests::consent_failure_message(label, host, reason);
    LabelOutcome::Refuse {
        code: crate::secret::SECRET_ACCESS_UNAVAILABLE,
        message: held.sanitize_detail(&message),
    }
}
}

/// What to say about a key whose card was still open when the fetch had to stop
/// waiting. The card may have been answered in that moment.
fn unanswered(scope: &super::SecretScope, approval: Option<&ApprovalMetadata>) -> UseError {
    let Some(approval) = approval else {
        return UseError::Expired;
    };
    let id = approval.request_id.as_deref().unwrap_or_default();
    // The vault reports the answer to its own card, but not in every case.
    let card = (!approval.filed_by_vault)
        .then(|| OpenCard::find(scope, id))
        .flatten();
    let Some(card) = card else {
        return UseError::StillOpen { notice: false };
    };
    card.wait_until_told(crate::secret_proxy::unfilled::NOTICE_LIMIT);
    match card.now() {
        CardNow::Open { notice } => UseError::StillOpen { notice },
        CardNow::Declined => UseError::Declined,
        CardNow::Expired => UseError::Expired,
        CardNow::Gone => UseError::Cancelled,
    }
}

/// Fetch and proxy requests share secret-consent requests keyed by scope and
/// request ID, with one person-wait deadline for all concurrent labels.
pub(crate) fn use_current_secret_labels(
    vault: Arc<dyn crate::secret::SecretVault>,
    labels: &[String],
    target: &crate::secret::ApiKeyTarget,
    request_target: &str,
    cancellation: &crate::url_fetch::SecretFetchCancellation,
) -> Vec<FetchDecision> {
    if labels.is_empty() {
        return Vec::new();
    }
    let redactions = Arc::new(std::sync::Mutex::new(crate::url_fetch::HeldKeys::default()));
    let refuse = |index: usize, reason| {
        labels
            .iter()
            .map(|_| {
                FetchDecision::Refuse(fetch_consent_refusal(
                    &labels[index],
                    &target.host,
                    reason,
                    &redactions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ))
            })
            .collect()
    };
    if let Some(reason) = cancellation.reason() {
        return refuse(0, reason);
    }
    let scopes = match current_call_scopes() {
        Ok((scopes, _)) => scopes,
        Err(reason) => {
            return labels
                .iter()
                .map(|label| FetchDecision::Refuse(crate::secret::refuse_ineligible(label, reason)))
                .collect()
        }
    };
    #[cfg(unix)]
    if vault.can_release_material() && crate::secret_proxy::protect_secret_process().is_err() {
        return refuse(0, crate::secret::requests::UseError::Unavailable);
    }
    let authorization = scopes.authorization.clone();
    // The cards that the keys wait for.
    let approvals = Arc::new(std::sync::Mutex::new(
        std::collections::HashMap::<usize, ApprovalMetadata>::new(),
    ));
    let known_approvals = approvals.clone();
    let checkpoint = cancellation.clone();
    let coordinator = crate::secret::requests::RequestSecrets::new(
        vault,
        scopes.authorization,
        current_secret_consent_context(),
    )
    .with_request_cancellation(move || checkpoint.is_cancelled());
    let labels = labels.to_vec();
    let target = target.clone();
    let request_target = request_target.to_owned();
    let cancellation = cancellation.clone();
    let observed = redactions.clone();
    let future = async move {
        use futures_util::StreamExt;
        let mut budget = coordinator.budget();
        // However the fetch ends, its cards stay open like those of a command:
        // the person's yes also counts for the next try.
        let stopped = |reason| match reason {
            UseError::Expired => Stop::OutOfTime,
            reason => Stop::Because(reason),
        };
        // Set once a key of this URL can't be filled in. The request is then
        // refused, so nobody is asked to approve the others.
        let refusing = std::sync::atomic::AtomicBool::new(false);
        use std::sync::atomic::Ordering;
        let mut pending = futures_util::stream::FuturesUnordered::new();
        for (index, label) in labels.iter().enumerate() {
            let target = &target;
            let request_target = &request_target;
            let coordinator = &coordinator;
            let observed = &observed;
            let approvals = &approvals;
            let refusing = &refusing;
            pending.push(async move {
                (
                    index,
                    coordinator
                        .use_planned_with_metadata(
                            label,
                            target,
                            |location| {
                                if refusing.load(Ordering::Acquire) {
                                    return Err(crate::secret::requests::UseError::Cancelled);
                                }
                                let location =
                                    secret_rules::location::parse_vault_location(location).ok_or(
                                        crate::secret::requests::UseError::InvalidPlan(
                                            "missing_material",
                                        ),
                                    )?;
                                if !matches!(location, secret_rules::location::Location::Query(_)) {
                                    // A covered deposit reveals its location only with the key, so the vault already recorded one release for that first ask.
                                    return Err(crate::secret::requests::UseError::InvalidPlan(
                                        "missing_material",
                                    ));
                                }
                                let authority = secret_rules::target::ConnectAuthority {
                                    host: super::port_targets::url_host(&target.host),
                                    port: target.port.unwrap_or(443),
                                };
                                let rule = secret_rules::location::LabelRule {
                                    label: label.clone(),
                                    host: authority.host.clone(),
                                    port: authority.port,
                                    path_prefix: target.path.clone(),
                                    location,
                                };
                                let view = secret_rules::location::RequestView::new(
                                    request_target,
                                    Vec::new(),
                                );
                                let dummy =
                                    [(label.clone(), b"proxy-planning-value-0000".to_vec())];
                                // Without a pending secret-consent request, the vault reveals a deposit location only when releasing its key, so location-dependent refusals can follow that release.
                                let plan = secret_rules::location::evaluate_request_with_connect(
                                    &view,
                                    &authority,
                                    &[rule],
                                    &dummy,
                                );
                                if plan.substituted() {
                                    Ok(())
                                } else {
                                    let reason = plan
                                        .refusal
                                        .map_or("location_mismatch", |refusal| refusal.reason());
                                    Err(crate::secret::requests::UseError::InvalidPlan(reason))
                                }
                            },
                            |key| {
                                secret_rules::material::check_admissible(
                                    key,
                                    label,
                                    &secret_rules::location::Location::Query("_".into()),
                                )
                                .map_err(|_| {
                                    crate::secret::requests::UseError::InvalidPlan(
                                        "material_not_admissible",
                                    )
                                })?;
                                observed
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .hold(label, key)
                                    .map_err(|_| {
                                        crate::secret::requests::UseError::InvalidPlan(
                                            "replacement_discloses_key",
                                        )
                                    })
                            },
                            |_| async { Ok(()) },
                            |approval| {
                                let mut approvals = approvals
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match approval {
                                    Some(approval) => approvals.insert(index, approval),
                                    None => approvals.remove(&index),
                                };
                            },
                        )
                        .await,
                )
            });
        }
        let mut answers: Vec<Option<crate::secret::UseAnswer>> =
            (0..labels.len()).map(|_| None).collect();
        while !pending.is_empty() {
            if refusing.load(Ordering::Acquire) && coordinator.waiting() == pending.len() {
                break;
            }
            let index = answers.iter().position(Option::is_none).unwrap_or(0);
            let (index, answer) = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err((index, stopped(cancellation.reason().unwrap_or(UseError::Cancelled)))),
                () = budget.expired() => return Err((index, Stop::OutOfTime)),
                result = pending.next() => result.ok_or((index, Stop::Because(UseError::Unavailable)))?,
                // Look again whether the rest now waits for a person.
                () = tokio::time::sleep(std::time::Duration::from_millis(20)),
                    if refusing.load(Ordering::Acquire) => continue,
            };
            if let Some(reason) = cancellation.reason() {
                return Err((index, stopped(reason)));
            }
            if matches!(answer, Ok(crate::secret::UseAnswer::NotFound(_))) {
                refusing.store(true, Ordering::Release);
            }
            match answer {
                Err(_) if refusing.load(Ordering::Acquire) => {
                    answers[index] = Some(crate::secret::UseAnswer::Unavailable)
                }
                Ok(answer) => answers[index] = Some(answer),
                Err(crate::secret::requests::UseError::InvalidPlan(reason)) => {
                    return Ok(labels
                        .iter()
                        .map(|_| FetchDecision::InvalidPlan(reason))
                        .collect())
                }
                Err(reason) => return Err((index, Stop::Because(reason))),
            }
        }
        Ok(labels
            .iter()
            .zip(answers)
            .map(|(label, answer)| {
                let answer = answer.unwrap_or(crate::secret::UseAnswer::Unavailable);
                if matches!(&answer, crate::secret::UseAnswer::Failed(fault) if fault.too_many_open())
                {
                    return FetchDecision::Refuse(fetch_consent_refusal(
                        label,
                        &target.host,
                        UseError::TooManyOpen,
                        &observed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    ));
                }
                let outcome = crate::secret::outcome_for(label, &answer);
                if outcome.proceeds() {
                    FetchDecision::Proceed(answer)
                } else {
                    FetchDecision::Refuse(outcome)
                }
            })
            .collect())
    };
    // Blocking fetches run on tool worker threads. A local runtime drives only
    // their coordinator; production secret-consent workers stay on the daemon runtime.
    let result = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(future))
        }
        Ok(_) => Err((0, Stop::Because(UseError::Unavailable))),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| (0, Stop::Because(UseError::Unavailable)))
            .and_then(|runtime| {
                let result = runtime.block_on(future);
                // An already-started blocking vault call cannot be aborted; do
                // not make cancellation wait for its transport timeout.
                runtime.shutdown_background();
                result
            }),
    };
    result.unwrap_or_else(|(index, stop)| {
        let reason = match stop {
            Stop::Because(reason) => reason,
            Stop::OutOfTime => {
                let approval = known_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&index)
                    .cloned();
                unanswered(&authorization, approval.as_ref())
            }
        };
        refuse(index, reason)
    })
}
