use super::*;
use crate::db::access_grant_rows::GrantHolder;
use crate::db::program_grants;
use aft_engine::sandbox_spawn::sandbox_escape as host;

fn token(grant: &Permission) -> Option<&str> {
    let Permission::SandboxEscape { permissions, .. } = grant else {
        return None;
    };
    permissions.first().map(String::as_str)
}

/// Work out the save offers this card could carry, with the database released
/// while each reads the project's worktree registrations.
pub(super) fn draft(
    db: &crate::db::DbMutex,
    ctx: &AppContext,
    key: &AskKey,
    permission: &Permission,
) -> Result<OfferDrafts, String> {
    if !ctx.grant_revoke_gate().programs_ready() {
        return Ok(Vec::new());
    }
    let conn = db.lock().map_err(|error| error.to_string())?;
    // A worker's escape request can wait for its head's answer before a card is
    // filed. A retry of such a request may keep the token saved with the first
    // try, so draft an offer for that one too.
    let saved = asks::get(&conn, key)
        .map_err(|error| error.to_string())?
        .filter(|record| {
            record
                .request
                .as_ref()
                .and_then(head_route::retry_origin)
                .is_some()
        })
        .and_then(|record| record.pending)
        .filter(|saved| saved != permission);
    drop(conn);
    Ok([Some(permission), saved.as_ref()]
        .into_iter()
        .flatten()
        .filter_map(|grant| host::draft_program_offer(ctx, token(grant)?))
        .collect())
}

/// Attach the draft for `grant` if the proof behind it still holds. `conn` is
/// the connection whose lock files the card.
pub(super) fn freeze(
    conn: &rusqlite::Connection,
    ctx: &AppContext,
    grant: &Permission,
    drafts: OfferDrafts,
) -> Option<Arc<host::ProgramOffer>> {
    let token = token(grant)?;
    let draft = drafts.into_iter().find(|draft| draft.grant_id() == token)?;
    if !ctx.grant_revoke_gate().programs_ready() {
        return None;
    }
    let current = crate::db::saved_authority::SavedAuthority::read(conn).ok()?;
    draft.offer(ctx, &current)
}

pub(super) fn existing(ctx: &AppContext, grant: &Permission) -> Option<Arc<host::ProgramOffer>> {
    host::program_offer(ctx, token(grant)?)
}

pub(super) fn refuse(ctx: &AppContext, grant: &Permission) {
    if let Some(id) = token(grant) {
        host::refuse_host_escape(ctx, id);
    }
}

pub(super) async fn save(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    include: bool,
) -> bool {
    let Some(offer) = call
        .executor
        .actor_context(&call.identity.root)
        .and_then(|ctx| existing(&ctx, &prep.grant))
    else {
        return false;
    };
    save_offer(call, prep, elicitation, include, offer, false).await
}

/// `token_refused` says that AFT has already refused the card's token because
/// its call ended. The saved programs don't need the token: only a command that
/// is about to run does.
pub(super) async fn save_offer(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    include: bool,
    offer: Arc<host::ProgramOffer>,
    token_refused: bool,
) -> bool {
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return false;
    };
    let Some(stamp) = consent_stamp(&call.identity) else {
        return false;
    };
    let scope = prep.key.scope.clone();
    let agent_id = agent_of(stamp);
    let holder = if stamp.kind == ScopeKind::Worker {
        GrantHolder::Worker {
            scope_ref: scope.scope_ref.clone(),
            agent_id,
        }
    } else {
        GrantHolder::Agent { agent_id }
    };
    let card_ref = elicitation.to_owned();
    let grant = prep.grant.clone();
    let result = tokio::task::spawn_blocking(move || {
        offer.save_once(|| {
            let result = (|| {
                let db = ctx.db().ok_or("aft.db is unavailable")?;
                let conn = db.lock().map_err(|_| POISONED)?;
                if !token_refused && existing(&ctx, &grant).is_none() {
                    return Err("the in-memory escape expired or was withdrawn".into());
                }
                let member = &offer.member;
                let programs = member
                    .programs
                    .iter()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>();
                let worktrees = if include {
                    member
                        .worktrees
                        .iter()
                        .flatten()
                        .map(PathBuf::from)
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                program_grants::insert(
                    &conn,
                    &program_grants::NewGrant {
                        project_root: Path::new(&member.project_root),
                        worktrees: &worktrees,
                        programs: &programs,
                        card_ref: &card_ref,
                        scope: &scope,
                        holder: &holder,
                    },
                )
                .map_err(|error| error.to_string())
            })();
            if let Err(error) = result {
                log::warn!("sandbox escape program grant save failed for {card_ref}: {error}");
            }
        });
    })
    .await;
    if let Err(error) = result {
        log::warn!("sandbox escape program grant save task failed: {error}");
        return false;
    }
    // Saving grants no run authority. The requester still must claim and
    // consume the original one-shot token through the usual consent path.
    true
}

pub(super) fn watch(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    transport: Arc<dyn ConsentTransport>,
) {
    let Some(ctx) = call.executor.actor_context(&call.identity.root) else {
        return;
    };
    if !existing(&ctx, &prep.grant).is_some_and(|offer| offer.start_watch()) {
        return;
    }
    let bus = crate::late_result_bus::readers::watch_card(elicitation);
    let request = consent_call(
        call,
        prep,
        "consent.get",
        json!({"elicitation_id": elicitation}),
        UNARY_TIMEOUT,
    );
    let call = call.clone();
    let prep = prep.clone();
    let elicitation = elicitation.to_owned();
    tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_millis(host::EXPIRES_IN_MS);
        while Instant::now() < deadline && existing(&ctx, &prep.grant).is_some() {
            if !bus.attached() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            bus.wait().await;
            let receipt = bus.receipt();
            if receipt.is_empty() {
                continue;
            }
            let Ok(record) = transport.call(request.clone()).await else {
                continue;
            };
            match decode_for_prep(&prep, &record, &elicitation) {
                Ok((Settlement::Pending, _)) | Err(_) => continue,
                Ok((_, Some(include))) => {
                    if presence::accepts(&prep.request, &record) {
                        save(&call, &prep, &elicitation, include).await;
                    }
                }
                Ok(_) => {}
            }
            receipt.applied();
            break;
        }
    });
}
