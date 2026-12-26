//! The saved list of a shell: what it started under, and whether a later bot
//! write is still allowed by it and by the list in force.

use super::*;
use crate::gh_shim_speech::model::PolicySnapshot;

/// The semantic content of a governed request, ignoring envelope fields that
/// legitimately differ between a first send and its policy replay.
pub(super) fn mutation_semantics(request: &GovernedRequest) -> Value {
    json!({"action":request.action,"repository":request.repository,"target":request.target,"body":request.body,"edit_last":request.edit_last,"author_scope":request.author_scope})
}

/// Read the same semantic content back from the wire envelope, refusing any
/// key outside the closed envelope shape.
pub(super) fn wire_mutation_semantics(request: &Value) -> Option<Value> {
    let object = request.as_object()?;
    if object.get("operation").and_then(Value::as_str) != Some(ROUTING_OPERATION)
        || object.get("gh_route_schema").and_then(Value::as_u64) != Some(1)
    {
        return None;
    }
    let metadata = object.get("metadata")?.as_object()?;
    if metadata
        .keys()
        .any(|key| !matches!(key.as_str(), "agent_id" | "pid"))
    {
        return None;
    }
    let action = object
        .get("action")
        .or_else(|| object.get("verb"))?
        .as_str()?;
    let state = V12_GOVERNED_TUPLES.contains(&action) || action == "pr ready";
    let allowed = if state {
        &[
            "operation",
            "gh_route_schema",
            "verb",
            "repository",
            "number",
            "manifest_version",
            "rung_as_of_unix_secs",
            "metadata",
            "undo",
            "reason",
            "comment",
        ][..]
    } else {
        &[
            "operation",
            "gh_route_schema",
            "action",
            "repository",
            "target",
            "body",
            "manifest_version",
            "rung_as_of_unix_secs",
            "metadata",
            "author_scope",
            "edit_last",
        ][..]
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    let edit_last = match object.get("edit_last") {
        None => false,
        Some(Value::Bool(value)) => *value,
        _ => return None,
    };
    let (target, body) = if state {
        let mut body = Map::new();
        for field in ["undo", "reason", "comment"] {
            if let Some(value) = object.get(field) {
                body.insert(field.into(), value.clone());
            }
        }
        (json!({"number":object.get("number")?}), Value::Object(body))
    } else {
        let body = match object.get("body") {
            Some(body) => body.clone(),
            None if omits_empty_body(action) => json!({}),
            None => return None,
        };
        (object.get("target")?.clone(), body)
    };
    Some(
        json!({"action":action,"repository":object.get("repository")?,"target":target,"body":body,"edit_last":edit_last,"author_scope":object.get("author_scope").cloned().unwrap_or(Value::Null)}),
    )
}

/// The list the daemon saves for a shell that starts now, or `None` while no
/// list is in force.
pub(crate) fn capture_speech_policy() -> Option<PolicySnapshot> {
    let paths = StatePaths::from_process().for_daemon();
    live_owners::view(&paths)
        .is_live()
        .then(command_list::snapshot)
}

/// Read a saved list. Nobody signs it. That widens nothing, because every write
/// is also checked against the list that the running AFT has.
///
/// A shell that started under an AFT with a downloaded, signed list saved that
/// one. This AFT can't check it, so its commands must be started again.
fn saved_list(snapshot: &PolicySnapshot) -> Result<Manifest, crate::gh_shim_speech::Refusal> {
    let invalid = |check| {
        crate::gh_shim_speech::snapshot_invalid(
            "gh_shim::saved_list",
            check,
            json!({"list_bytes": snapshot.signed_envelope.len()}),
        )
    };
    if !snapshot.is_built_in() {
        return Err(invalid("artifact_id"));
    }
    if !digest_matches(snapshot) {
        return Err(invalid("digest"));
    }
    command_list::from_snapshot(snapshot).map_err(|_| invalid("built_in_list"))
}

fn digest_matches(snapshot: &PolicySnapshot) -> bool {
    snapshot.digest.as_slice() == Sha256::digest(&snapshot.signed_envelope).as_slice()
}

pub(crate) fn speech_start_classification(
    snapshot: &PolicySnapshot,
    args: &[OsString],
) -> Result<bool, crate::gh_shim_speech::Refusal> {
    let paths = StatePaths::from_process();
    let mut manifest = saved_list(snapshot)?;
    // The list names only some of the reads, and help for a write counts as
    // that write there.
    if is_unbound_safe(args) {
        return Ok(false);
    }
    live_owners::view(&paths).apply(&mut manifest);
    Ok(!matches!(
        classify(args, &manifest, current_platform()),
        Classification::Mechanical
    ) || unbound_write(
        args,
        &manifest,
        current_platform(),
        &TargetRepository::from_invocation(args),
        &std::env::current_dir().unwrap_or_default(),
    )
    .is_some()
        || operator_credential_use(args).is_some())
}

/// Check a write against the list its command started under and the list in
/// force now. Both must give it to the bot as the same command. The caller
/// compares the request with the owner that Service Connections lists.
pub(crate) fn validate_speech_policy(
    start: &PolicySnapshot,
    current: &PolicySnapshot,
    request: &Value,
    invocation: &crate::gh_shim_speech::invocation::Invocation,
) -> Result<(), crate::gh_shim_speech::Refusal> {
    use crate::gh_shim_speech::{Code, Refusal};
    invocation.validate()?;
    let actual = wire_mutation_semantics(request)
        .ok_or_else(|| Refusal::new(Code::PolicyDenied, "payload_denied"))?;
    let args: Vec<OsString> = invocation.args.iter().map(OsString::from).collect();
    let mut previous = None;
    for snapshot in [start, current] {
        if !digest_matches(snapshot) {
            return Err(Refusal::new(Code::PolicyDenied, "manifest_rollback"));
        }
        let manifest = saved_list(snapshot)?;
        let Classification::Governed { tuple, canonical } =
            classify(&args, &manifest, current_platform())
        else {
            return Err(Refusal::new(Code::PolicyDenied, "classification_changed"));
        };
        if previous.as_ref().is_some_and(|old| old != &tuple) {
            return Err(Refusal::new(Code::PolicyDenied, "classification_changed"));
        }
        previous = Some(tuple.clone());
        let parsed = crate::gh_shim_speech::invocation::replay(invocation, || {
            let mut stdin = io::Cursor::new(Vec::<u8>::new());
            if is_api_tuple(&tuple) {
                canonicalize_governed_api_from(
                    &args,
                    &tuple,
                    &canonical,
                    manifest.manifest_version,
                    &mut stdin,
                )
            } else {
                canonicalize_governed_from(
                    &args,
                    &tuple,
                    &canonical,
                    manifest.manifest_version,
                    &mut stdin,
                )
            }
        })?
        .map_err(|_| Refusal::new(Code::PolicyDenied, "canonicalization_changed"))?;
        if mutation_semantics(&parsed) != actual {
            return Err(Refusal::new(Code::PolicyDenied, "canonicalization_changed"));
        }
        if parsed.repository.is_none() {
            return Err(Refusal::new(Code::PolicyDenied, "repository_denied"));
        }
    }
    Ok(())
}
