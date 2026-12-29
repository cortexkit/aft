use super::*;
use crate::db::access_grant_rows::GrantHolder;
use crate::db::access_grants::ScopeKey;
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
        .filter_map(|grant| {
            host::draft_program_offer(ctx, token(grant)?)?
                .identify(|root| ctx.project_permission_lookup(root))
        })
        .collect())
}

/// Resolve the draft for `grant` if the analysis behind it still holds.
/// `conn` is the connection whose lock files the card.
pub(super) fn freeze(
    conn: &rusqlite::Connection,
    ctx: &AppContext,
    grant: &Permission,
    drafts: OfferDrafts,
) -> Option<Result<Arc<host::ProgramOffer>, host::ProgramOfferRefusal>> {
    let token = token(grant)?;
    let draft = drafts.into_iter().find(|draft| draft.grant_id() == token)?;
    if !ctx.grant_revoke_gate().programs_ready() {
        return None;
    }
    let current = crate::db::saved_authority::SavedAuthority::read(conn).ok()?;
    draft.resolve(ctx, &current)
}

pub(super) fn existing(ctx: &AppContext, grant: &Permission) -> Option<Arc<host::ProgramOffer>> {
    host::program_offer(ctx, token(grant)?)
}

pub(super) fn retain_project_id(stored: &mut Value, ctx: Option<&AppContext>, grant: &Permission) {
    let Some(fields) = stored
        .get_mut(LIVE_ESCAPE_ONLY)
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if let Some(offer) = ctx.and_then(|ctx| existing(ctx, grant)) {
        fields.insert("project_id".into(), json!(offer.project_id));
    }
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
    let key = prep.key.clone();
    let agent_id = agent_of(stamp);
    let holder = if aft_base::scope_policy::is_coding_worker(stamp) {
        GrantHolder::Worker {
            scope_ref: key.scope.scope_ref.clone(),
            agent_id,
        }
    } else {
        GrantHolder::Agent { agent_id }
    };
    let card_ref = elicitation.to_owned();
    let call_key = prep.call_key.clone();
    let grant = prep.grant.clone();
    let result = tokio::task::spawn_blocking(move || {
        offer.save_once(|| {
            let result = (|| {
                let db = ctx.db().ok_or("aft.db is unavailable")?;
                let conn = db.lock().map_err(|_| POISONED)?;
                if !token_refused && existing(&ctx, &grant).is_none() {
                    return Err("the in-memory escape expired or was withdrawn".into());
                }
                let save = || -> rusqlite::Result<()> {
                    let tx = conn.unchecked_transaction()?;
                    save_member(
                        &tx,
                        &offer.member,
                        offer.project_id.as_deref(),
                        include,
                        &card_ref,
                        &key.scope,
                        &holder,
                    )?;
                    forget_saved_offer(&tx, &key, &call_key, &card_ref)?;
                    tx.commit()
                };
                save().map_err(|error| error.to_string())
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

fn forget_saved_offer(
    conn: &rusqlite::Connection,
    key: &AskKey,
    call_key: &str,
    card_ref: &str,
) -> rusqlite::Result<()> {
    let Some(mut request) = asks::get(conn, key)?
        .filter(|ask| {
            ask.call_key.as_deref() == Some(call_key)
                && ask.elicitation_id.as_deref() == Some(card_ref)
        })
        .and_then(|ask| ask.request)
        .filter(|request| request[LIVE_ESCAPE_ONLY].is_object())
    else {
        return Ok(());
    };
    // A retry can still use the original in-memory escape token. A restart
    // must not save the program grant again, even if it has been revoked.
    request[LIVE_ESCAPE_ONLY] = json!(true);
    asks::replace_request(conn, key, call_key, &request)?;
    Ok(())
}

fn save_member(
    conn: &rusqlite::Connection,
    member: &AlwaysPrograms,
    project_id: Option<&str>,
    include: bool,
    card_ref: &str,
    scope: &ScopeKey,
    holder: &GrantHolder,
) -> rusqlite::Result<String> {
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
            .collect()
    } else {
        Vec::new()
    };
    program_grants::insert(
        conn,
        &program_grants::NewGrant {
            project_root: Path::new(&member.project_root),
            project_id,
            worktrees: &worktrees,
            programs: &programs,
            card_ref,
            scope,
            holder,
        },
    )
}

/// A withdrawal may carry a person's lasting program approval, but cannot
/// restore the command that was waiting for it.
pub(in crate::subc) fn save_recovered(
    conn: &rusqlite::Connection,
    ask: &asks::AskRecord,
    record: &Value,
) -> rusqlite::Result<()> {
    #[derive(serde::Deserialize)]
    struct Offer {
        member: AlwaysPrograms,
        project_id: Option<String>,
        worker: bool,
        agent_id: Option<String>,
    }

    let Some(request) = &ask.request else {
        return Ok(());
    };
    let Some(offer) = request
        .get(LIVE_ESCAPE_ONLY)
        .and_then(|saved| serde_json::from_value::<Offer>(saved.clone()).ok())
        .filter(|offer| offer.member.is_valid())
    else {
        return Ok(());
    };
    let Some(card_ref) = ask.elicitation_id.as_deref() else {
        return Ok(());
    };
    if record["elicitation_id"].as_str() != Some(card_ref)
        || record["sandbox_escape"]["call_key"].as_str() != ask.call_key.as_deref()
        || !presence::accepts(request, record)
    {
        return Ok(());
    }
    let Ok((Settlement::Allow { .. }, Some(include))) =
        decode_answer(record, Some(offer.member.worktrees.is_some()))
    else {
        return Ok(());
    };
    let holder = if offer.worker {
        GrantHolder::Worker {
            scope_ref: ask.key.scope.scope_ref.clone(),
            agent_id: offer.agent_id,
        }
    } else {
        GrantHolder::Agent {
            agent_id: offer.agent_id,
        }
    };
    save_member(
        conn,
        &offer.member,
        offer.project_id.as_deref(),
        include,
        card_ref,
        &ask.key.scope,
        &holder,
    )?;
    Ok(())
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
