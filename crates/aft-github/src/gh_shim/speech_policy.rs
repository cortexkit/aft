//! The saved policy of a shell: what it started under, and whether a later bot
//! write is still allowed by it and by the list in force.

use super::*;
use crate::gh_shim_speech::model::PolicySnapshot;

type CapturedSpeechPolicy = (PolicySnapshot, BTreeMap<String, String>, u64);

/// The policy the daemon saves for a shell that starts now.
///
/// While Service Connections decides who owns a repository, that is the
/// built-in list. It has no owners and no accepted version to compare with.
pub(crate) fn capture_speech_policy(
) -> Result<Option<CapturedSpeechPolicy>, crate::gh_shim_speech::Refusal> {
    let paths = StatePaths::from_process().for_daemon();
    if live_owners::view(&paths).is_live() {
        return Ok(Some((command_list::snapshot(), BTreeMap::new(), 0)));
    }
    capture_speech_policy_at(&paths)
}

/// The signed list that was accepted last, with its owners.
pub(super) fn capture_speech_policy_at(
    paths: &StatePaths,
) -> Result<Option<CapturedSpeechPolicy>, crate::gh_shim_speech::Refusal> {
    use crate::gh_shim_speech::{Code, Refusal};
    if !paths.manifest.exists()
        && !paths.last_valid_manifest.exists()
        && !paths.version_high_water.exists()
    {
        return Ok(None);
    }
    let high: VersionHighWater = fs::read(&paths.version_high_water)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|high: &VersionHighWater| high.newest_accepted_version > 0)
        .ok_or_else(|| Refusal::new(Code::PolicyDenied, "manifest_rollback"))?;
    let accepted: LastValidManifest = fs::read(&paths.last_valid_manifest)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| Refusal::new(Code::AuthorityUnavailable, "current_manifest_unverifiable"))?;
    let bytes = accepted.signed_envelope;
    let current = fs::read(&paths.manifest)
        .map_err(|_| Refusal::new(Code::AuthorityUnavailable, "current_manifest_unverifiable"))?;
    let manifest = verified_speech_manifest_at(&bytes, paths)
        .map_err(|_| Refusal::new(Code::AuthorityUnavailable, "current_manifest_unverifiable"))?;
    if manifest.manifest_version != high.newest_accepted_version {
        return Err(Refusal::new(Code::PolicyDenied, "manifest_rollback"));
    }
    if bytes != current
        || serde_json::to_value(&accepted.manifest).ok() != serde_json::to_value(&manifest).ok()
    {
        return Err(Refusal::new(
            Code::AuthorityUnavailable,
            "current_manifest_unverifiable",
        ));
    }
    Ok(Some((
        PolicySnapshot {
            artifact_id: manifest.artifact_id.clone(),
            version: manifest.manifest_version,
            digest: Sha256::digest(&bytes).to_vec(),
            signed_envelope: bytes,
        },
        manifest.bindings,
        high.newest_accepted_version,
    )))
}

/// Read a saved policy: a signed list after checking its signature, or a
/// built-in list. Nobody signs a built-in list. That widens nothing, because
/// every write is also checked against the list that the running AFT has.
fn saved_manifest(
    snapshot: &PolicySnapshot,
    paths: &StatePaths,
) -> Result<Manifest, crate::gh_shim_speech::Refusal> {
    if !snapshot.is_built_in() {
        return verified_speech_manifest_at(&snapshot.signed_envelope, paths);
    }
    command_list::from_snapshot(snapshot).map_err(|_| {
        crate::gh_shim_speech::snapshot_invalid(
            "gh_shim::saved_manifest",
            "built_in_list",
            json!({"list_bytes": snapshot.signed_envelope.len()}),
        )
    })
}

fn digest_matches(snapshot: &PolicySnapshot) -> bool {
    snapshot.digest.as_slice() == Sha256::digest(&snapshot.signed_envelope).as_slice()
}

/// Whether a saved policy still says about itself what its bytes say. A
/// built-in list has no name or number of its own to compare.
fn matches_its_bytes(snapshot: &PolicySnapshot, manifest: &Manifest) -> bool {
    digest_matches(snapshot)
        && (snapshot.is_built_in()
            || (snapshot.version == manifest.manifest_version
                && snapshot.artifact_id == manifest.artifact_id))
}

pub(super) fn verified_speech_manifest_at(
    bytes: &[u8],
    paths: &StatePaths,
) -> Result<Manifest, crate::gh_shim_speech::Refusal> {
    let invalid = |check| {
        crate::gh_shim_speech::snapshot_invalid(
            "gh_shim::verified_speech_manifest",
            check,
            json!({"envelope_bytes": bytes.len()}),
        )
    };
    let envelope: SignedManifest =
        serde_json::from_slice(bytes).map_err(|_| invalid("envelope_json"))?;
    if envelope.artifact_id != MANIFEST_ARTIFACT_ID {
        return Err(invalid("artifact_id"));
    }
    if envelope.envelope_version != ENVELOPE_VERSION {
        return Err(invalid("envelope_version"));
    }
    let pin = trust_root::read(paths).map_err(|_| invalid("envelope_verification"))?;
    let verified =
        verify_manifest_envelope(&envelope, &pin).map_err(|_| invalid("envelope_verification"))?;
    let manifest = verified.manifest;
    manifest
        .validate()
        .map_err(|_| invalid("manifest_validation"))?;
    if manifest.schema_floor < SCHEMA_FLOOR {
        return Err(invalid("schema_floor"));
    }
    if manifest.issued_at_unix_secs > unix_seconds() + ISSUED_AT_FUTURE_SKEW.as_secs() {
        return Err(invalid("issued_at_in_future"));
    }
    Ok(manifest)
}

pub(crate) fn speech_start_classification(
    snapshot: &PolicySnapshot,
    args: &[OsString],
) -> Result<bool, crate::gh_shim_speech::Refusal> {
    let paths = StatePaths::from_process();
    let mut manifest = saved_manifest(snapshot, &paths)?;
    live_owners::view(&paths).apply(&mut manifest);
    if !matches_its_bytes(snapshot, &manifest) {
        return Err(crate::gh_shim_speech::Refusal::new(
            crate::gh_shim_speech::Code::PolicyDenied,
            "manifest_rollback",
        ));
    }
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn validate_speech_policy(
    start: &PolicySnapshot,
    current: &PolicySnapshot,
    request: &Value,
    invocation: &crate::gh_shim_speech::invocation::Invocation,
) -> Result<(), crate::gh_shim_speech::Refusal> {
    validate_speech_policy_for(start, current, request, invocation, true)
}

/// Check a write against the list its command started under and the list in
/// force now. Both must give it to the bot as the same command, whichever of
/// the two came with AFT or was signed.
///
/// `signed_owner` is false while Service Connections decides who owns a
/// repository; the caller then compares the request with the live owner.
pub(crate) fn validate_speech_policy_for(
    start: &PolicySnapshot,
    current: &PolicySnapshot,
    request: &Value,
    invocation: &crate::gh_shim_speech::invocation::Invocation,
    signed_owner: bool,
) -> Result<(), crate::gh_shim_speech::Refusal> {
    use crate::gh_shim_speech::{Code, Refusal};
    let paths = StatePaths::from_process().for_daemon();
    invocation.validate()?;
    let actual = wire_mutation_semantics(request)
        .ok_or_else(|| Refusal::new(Code::PolicyDenied, "payload_denied"))?;
    let args: Vec<OsString> = invocation.args.iter().map(OsString::from).collect();
    // Only signed lists have numbers that rise.
    let rolled_back =
        !start.is_built_in() && !current.is_built_in() && current.version < start.version;
    let mut previous = None;
    for snapshot in [start, current] {
        if !digest_matches(snapshot) {
            return Err(Refusal::new(Code::PolicyDenied, "manifest_rollback"));
        }
        let manifest = saved_manifest(snapshot, &paths)?;
        if !matches_its_bytes(snapshot, &manifest) || rolled_back {
            return Err(Refusal::new(Code::PolicyDenied, "manifest_rollback"));
        }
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
        let repo = parsed
            .repository
            .as_deref()
            .ok_or_else(|| Refusal::new(Code::PolicyDenied, "repository_denied"))?;
        if signed_owner
            && !snapshot.is_built_in()
            && manifest.bindings.get(repo).map(String::as_str)
                != request
                    .get("metadata")
                    .and_then(|v| v.get("agent_id"))
                    .and_then(Value::as_str)
        {
            return Err(Refusal::new(Code::IdentityConflict, "binding_changed"));
        }
    }
    Ok(())
}
