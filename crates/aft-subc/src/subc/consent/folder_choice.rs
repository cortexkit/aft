//! Offer and settle folder choices for a local head's file card.
use super::*;
use crate::access_policy::directory_scope::{file_folder_choices, recheck_folder_choice};

const CAPABILITY: &str = "folder-choice/v1";
const STORED: &str = "folder_choice";

pub(super) fn advertised(entries: &[subc_client_rs::CatalogEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.module_id == CINGULATE_MODULE_ID
            && aft_base::protocol::catalog_presence::advertises(entry, CAPABILITY)
    })
}

/// Compute the ordinary suggestion and, if Approvals supports folder choice,
/// probe the alternatives. Only look at shares the call may already touch.
pub(super) async fn offered_scope(
    call: &HeldCall,
    grant: &AccessGrant,
) -> (AccessGrant, Option<Offer>) {
    let role = file_scope_role(&call.identity);
    let choices = role == Some(ScopeKind::Head)
        && call
            .identity
            .scope
            .as_ref()
            // Approvals refuses the whole question of a chat without a Fonso
            // if it lists folders.
            .is_some_and(|stamp| {
                stamp.kind == ScopeKind::Head && stamp.attributes.agent_id.is_some()
            })
        && grant.kind == GrantKind::File
        && !matches!(call.tool.as_str(), "bash" | "powershell");
    let choices = match choices.then(transport).flatten() {
        Some(transport) => transport.supports_folder_choice(UNARY_TIMEOUT).await,
        None => false,
    };
    let network = aft_base::network_share::network_share_of(&grant.path).is_some();
    if !choices && !network {
        return (scope_before_db(grant, role).await, None);
    }
    let probe = move |grant: &AccessGrant| {
        let suggested = file_scope(grant, role);
        let offer = choices.then(|| Offer::probe(grant, &suggested)).flatten();
        (suggested, offer)
    };
    probe_for_call(call, &grant.path, {
        let grant = grant.clone();
        move || probe(&grant)
    })
    .await
    .unwrap_or_else(|| (grant.clone(), None))
}

async fn probe_for_call<T: Send + 'static>(
    call: &HeldCall,
    path: &Path,
    probe: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if aft_base::network_share::network_share_of(path).is_none() {
        return tokio::task::spawn_blocking(probe).await.ok();
    }
    let ctx = call.executor.actor_context(&call.identity.root);
    let scope = access_grants::call_scope(&call.identity);
    let denial = access_grants::scope_grants_denial(&call.identity);
    let route = access_grants::ask_route(&call.identity);
    let request_id = call.request_id.clone();
    tokio::task::spawn_blocking(move || {
        let _scope = crate::access_policy::scope_guard(Some(scope));
        let _denial = crate::access_policy::scope_grants_guard(denial);
        let _route = crate::access_policy::ask_route_guard(Some(route));
        let _shares = ctx.and_then(|ctx| {
            ctx.shell_network_share_scope(&request_id, [])
                .ok()
                .flatten()
        });
        probe()
    })
    .await
    .ok()
}

pub(super) struct Offer {
    scopes: Vec<String>,
    suggested_is: &'static str,
}

impl Offer {
    fn probe(file: &AccessGrant, suggested: &AccessGrant) -> Option<Self> {
        let (paths, project) = file_folder_choices(file, suggested)?;
        let scopes = paths
            .iter()
            .map(|path| consent_path_text(path).map(|name| tree_pattern(&name)))
            .collect::<Option<Vec<_>>>()?;
        let suggested_is = if project { "project" } else { "folder" };
        Some(Self {
            scopes,
            suggested_is,
        })
    }

    pub(super) fn store(self, request: &mut Value) {
        if !self.scopes.iter().any(|scope| request["pattern"] == *scope) {
            return;
        }
        // An older AFT ignores the metadata and saves `pattern`. Every
        // offered choice contains this folder, so a rollback can't widen it.
        request[STORED] = json!({
            "pattern": request["pattern"],
            "scopes": self.scopes,
            "suggested_is": self.suggested_is,
        });
        request["pattern"] = request[STORED]["scopes"][0].clone();
    }
}

pub(super) fn suggested_pattern(request: &Value) -> Option<&str> {
    match request.get(STORED) {
        Some(choice) => choice["pattern"].as_str(),
        None => request["pattern"].as_str(),
    }
}

pub(super) async fn wire_request(prep: &Prepared, transport: &dyn ConsentTransport) -> Value {
    let mut request = prep.request.clone();
    if let Some(choice) = request
        .as_object_mut()
        .and_then(|object| object.remove(STORED))
    {
        request["pattern"] = choice["pattern"].clone();
        if transport.supports_folder_choice(UNARY_TIMEOUT).await {
            request["scopes"] = choice["scopes"].clone();
            request["suggested_is"] = choice["suggested_is"].clone();
        }
    }
    sandbox_escape::wire_request(request, transport).await
}

/// A parked card might cover a new call even outside the suggested folder.
/// This is only a prefilter: the selected folder is checked before use.
pub(super) fn could_cover(prep: &Prepared, pending: &AccessGrant) -> bool {
    let cover = match prep.request.get(STORED) {
        Some(choice) => choice["scopes"]
            .as_array()
            .and_then(|scopes| scopes.last())
            .and_then(Value::as_str)
            .and_then(|widest| scope_for_pattern(prep, widest, false)),
        None => advertised_scope(prep),
    };
    cover.is_some_and(|grant| grant.covers_kind(pending.operation, &pending.path, pending.kind))
}

pub(super) struct ScopeToSave {
    pub(super) grant: AccessGrant,
    pub(super) chosen_folder: bool,
}

/// Match the reply against what was filed, then check that the advertised
/// permission still names the same place before saving it.
pub(super) async fn scope_to_save(
    prep: &Prepared,
    record: &Value,
    call: Option<&HeldCall>,
) -> Result<Option<ScopeToSave>, &'static str> {
    let Some(choice) = prep.request.get(STORED) else {
        if !may_be_saved(&prep.grant).await {
            return Ok(None);
        }
        let grant = advertised_scope(prep)
            .ok_or("the advertised scope does not match the requested permission")?;
        let check_path = grant.path.clone();
        let shared_temp = crate::access_policy::temp::is_shared_subtree(&grant);
        let check = move || {
            crate::bounded_io::run(&check_path, None, move |path| {
                Ok(unchanged_advertised_path(path, shared_temp))
            })
            .ok()
            .flatten()
        };
        let Some(path) = run_recheck(call, &grant.path, check).await.flatten() else {
            warn_unverified_path(prep);
            return Ok(None);
        };
        return Ok(Some(ScopeToSave {
            grant: AccessGrant { path, ..grant },
            chosen_folder: false,
        }));
    };
    // Older Approvals may omit the chosen pattern. The original call can
    // still run once, but no choice was made that can be saved.
    let Some(granted) = record
        .get("granted_pattern")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let offered = choice["scopes"]
        .as_array()
        .is_some_and(|scopes| scopes.contains(granted));
    let folder = granted
        .as_str()
        .filter(|_| offered)
        .and_then(|name| scope_for_pattern(prep, name, false));
    let Some(folder) = folder.filter(|folder| {
        prep.grant
            .file()
            .is_some_and(|file| folder.covers_kind(file.operation, &file.path, file.kind))
    }) else {
        tracing::warn!(
            call_key = %prep.call_key,
            granted_pattern = %granted,
            "consent returned a folder that was not offered"
        );
        return Err("the folder was not offered");
    };
    if !may_be_saved(&prep.grant).await {
        return Ok(None);
    }
    let path = folder.path.clone();
    let check = move || recheck_folder_choice(&path);
    if run_recheck(call, &folder.path, check).await != Some(true) {
        warn_unverified_path(prep);
        return Ok(None);
    }
    Ok(Some(ScopeToSave {
        grant: folder,
        chosen_folder: true,
    }))
}

async fn run_recheck<T: Send + 'static>(
    call: Option<&HeldCall>,
    path: &Path,
    check: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match call {
        Some(call) => probe_for_call(call, path, check).await,
        None => tokio::task::spawn_blocking(check).await.ok(),
    }
}

fn unchanged_advertised_path(path: PathBuf, shared_temp: bool) -> Option<PathBuf> {
    use aft_base::policy_path::{advertised_matches_resolved, try_policy_path};

    if !path.is_absolute() {
        return None;
    }
    let resolved = try_policy_path(&path).ok()?;
    if shared_temp {
        // On macOS, /tmp and /private/tmp name the same shared temp folder.
        return crate::access_policy::temp::is_shared_root(&resolved).then_some(resolved);
    }
    advertised_matches_resolved(&path, &resolved).then_some(path)
}

fn warn_unverified_path(prep: &Prepared) {
    tracing::warn!(
        code = "consent_saved_path_unverified",
        call_key = %prep.call_key,
        "the path on the card no longer names the same place, so nothing was saved"
    );
}

pub(super) fn append_saved_folders(text: &mut String, folders: &[PathBuf]) {
    for folder in folders {
        use std::fmt::Write as _;
        let _ = write!(
            text,
            "\nSaved folder permission for {}.",
            json!(path_field(folder))
        );
    }
}
