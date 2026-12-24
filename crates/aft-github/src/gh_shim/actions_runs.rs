//! Cancelling and rerunning a workflow run and starting a workflow as the bot.
//!
//! Service Connections closed these request shapes: a request with a field it
//! doesn't list is refused as a whole. The readers here therefore refuse what
//! a request cannot carry, before anything is sent.
//!
//! A bot may not rerun a run whose code comes from a fork. The shim can't tell
//! without reading GitHub as the person, so Service Connections checks it right
//! before it sends, and answers `run_from_a_fork`.

use super::v22_rows::{api_args, api_payload_items, resolve_request_repository, PayloadItem};
use super::*;

pub(super) const CANCEL: &str = "run cancel";
pub(super) const RERUN: &str = "run rerun";
pub(super) const DISPATCH: &str = "workflow run";
/// The commands here, by the name they have in a list and in a request.
pub(super) const TUPLES: &[&str] = &[CANCEL, RERUN, DISPATCH];
/// The first version of the signed list that may give these commands to a bot.
/// Earlier lists have them as administration, and that stays valid.
pub(super) const VERSION: u64 = 33;
pub(super) const CANCEL_GLOB: &str = "/repos/*/*/actions/runs/*/cancel";
pub(super) const FORCE_CANCEL_GLOB: &str = "/repos/*/*/actions/runs/*/force-cancel";
pub(super) const RERUN_GLOB: &str = "/repos/*/*/actions/runs/*/rerun";
pub(super) const RERUN_FAILED_GLOB: &str = "/repos/*/*/actions/runs/*/rerun-failed-jobs";
pub(super) const RERUN_JOB_GLOB: &str = "/repos/*/*/actions/jobs/*/rerun";
pub(super) const DISPATCH_GLOB: &str = "/repos/*/*/actions/workflows/*/dispatches";
pub(super) const GLOBS: &[&str] = &[
    CANCEL_GLOB,
    FORCE_CANCEL_GLOB,
    RERUN_GLOB,
    RERUN_FAILED_GLOB,
    RERUN_JOB_GLOB,
    DISPATCH_GLOB,
];

/// The field of the raw rerun endpoints that `--debug` sets.
const DEBUG_FIELD: &str = "enable_debug_logging";
const RUN_SEGMENT: &str = "actions/runs";
/// The limits of Service Connections.
const MAX_NAME_BYTES: usize = 255;
const MAX_INPUTS: usize = 25;
const MAX_INPUT_BYTES: usize = 65_535;
const INPUT_LIMIT: &str =
    "a workflow takes at most 25 inputs, with at most 65,535 bytes of names and values together";
const API_TARGETS: &str = "only /repos/<owner>/<repo>/actions/runs/<id>/cancel, .../force-cancel, .../rerun and .../rerun-failed-jobs, .../actions/jobs/<id>/rerun and .../actions/workflows/<file or id>/dispatches are declared workflow writes";

/// Whether this is the tuple of one of the raw endpoints (see `api_tuple`).
pub(super) fn is_api(tuple: &str) -> bool {
    tuple
        .strip_prefix("api:POST:")
        .is_some_and(|glob| GLOBS.contains(&glob))
}

/// The command that the operator bypass runs as the person, with an audit line,
/// instead of this bot command.
pub(super) fn operator_twin(tuple: &str) -> Option<&str> {
    match tuple {
        "pr enqueue" => Some("pr merge"),
        _ => TUPLES.contains(&tuple).then_some(tuple),
    }
}

/// Actions whose request must not have a body when there is nothing in it.
pub(super) fn omits_empty_body(action: &str) -> bool {
    matches!(action, "pr dequeue" | CANCEL | RERUN)
}

pub(super) fn shape(action: &str) -> Canonicalization {
    let (form, target, body): (_, &[&str], &[&str]) = match action {
        CANCEL => ("target-and-fields", &["run_id"], &["force"]),
        RERUN => (
            "target-and-fields",
            &["run_id", "job_id"],
            &["failed", "debug"],
        ),
        _ => ("target-and-fields", &["workflow"], &["ref", "inputs"]),
    };
    let strings = |values: &[&str]| values.iter().map(|value| value.to_string()).collect();
    Canonicalization {
        argv_forms: strings(&[form]),
        target_fields: strings(target),
        body_fields: strings(body),
    }
}

fn refused(text: impl Into<String>) -> CanonicalizeError {
    CanonicalizeError::unclassified(text)
}

fn undeclared_flag(flag: &str) -> CanonicalizeError {
    refused(format!("undeclared flag {flag}"))
}

/// The command of a raw endpoint.
pub(super) fn action_of(glob: &str) -> &'static str {
    match glob {
        CANCEL_GLOB | FORCE_CANCEL_GLOB => CANCEL,
        DISPATCH_GLOB => DISPATCH,
        _ => RERUN,
    }
}

/// Read one of the commands into the governed request.
pub(super) fn canonicalize<R: Read>(
    args: &[OsString],
    tuple: &str,
    canonical: &Canonicalization,
    manifest_version: u64,
    subcommand_index: usize,
    stdin: &mut R,
) -> Result<GovernedRequest, CanonicalizeError> {
    if manifest_version < VERSION || json!(canonical) != json!(shape(tuple)) {
        return Err(refused(format!(
            "{tuple} requires its declared form at v{VERSION} or later"
        )));
    }
    let explicit = explicit_repo(args);
    let args = args
        .get(subcommand_index + 1..)
        .unwrap_or_default()
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| refused("non-UTF-8 governed arguments are undeclared"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut read = Arguments {
        rest: args.into_iter(),
        positional: Vec::new(),
    };
    let (target, body, url) = match tuple {
        CANCEL => read_cancel(&mut read)?,
        RERUN => read_rerun(&mut read)?,
        _ => read_dispatch(&mut read, stdin)?,
    };
    if let (Some(explicit), Some(from_url)) = (&explicit, &url) {
        if canonical_repository_key(explicit).as_ref() != Some(from_url) {
            return Err(refused(format!(
                "the workflow run URL names {from_url} but --repo names {explicit}"
            )));
        }
    }
    let repository = resolve_request_repository(TargetRepository {
        explicit,
        url,
        gh_repo: gh_repo_env(),
    })?;
    Ok(request(tuple, target, body, repository, manifest_version))
}

fn request(
    action: &str,
    target: Map<String, Value>,
    body: Map<String, Value>,
    repository: Option<String>,
    manifest_version: u64,
) -> GovernedRequest {
    GovernedRequest {
        action: action.to_string(),
        target,
        body,
        repository,
        manifest_version,
        edit_last: false,
        author_scope: None,
        invocation: None,
    }
}

/// The arguments behind the subcommand, without the flags that name the
/// repository. `explicit_repo` reads those, as it did to choose the bot.
struct Arguments<'a> {
    rest: std::vec::IntoIter<&'a str>,
    positional: Vec<&'a str>,
}

impl<'a> Arguments<'a> {
    /// The next flag that belongs to the command itself.
    fn next_flag(&mut self) -> Result<Option<&'a str>, CanonicalizeError> {
        while let Some(arg) = self.rest.next() {
            if matches!(arg, "--repo" | "-R") {
                self.value_of("--repo")?;
            } else if attached_repo_value(arg).is_some() {
                // `explicit_repo` has read it.
            } else if arg.starts_with('-') {
                return Ok(Some(arg));
            } else {
                self.positional.push(arg);
            }
        }
        Ok(None)
    }

    fn value_of(&mut self, flag: &str) -> Result<&'a str, CanonicalizeError> {
        self.rest
            .next()
            .ok_or_else(|| refused(format!("{flag} requires a value")))
    }

    /// The value when `arg` is this flag, in every spelling of upstream `gh`:
    /// `--long v`, `--long=v`, `-s v`, `-s=v` and `-sv`.
    fn value(
        &mut self,
        arg: &'a str,
        long: &str,
        short: &str,
    ) -> Result<Option<&'a str>, CanonicalizeError> {
        if arg == long || arg == short {
            return self.value_of(arg).map(Some);
        }
        if let Some(rest) = arg.strip_prefix(long) {
            return Ok(rest.strip_prefix('='));
        }
        Ok(arg
            .strip_prefix(short)
            .map(|rest| rest.strip_prefix('=').unwrap_or(rest)))
    }

    /// The one positional argument. Without it `gh` would ask in a terminal.
    fn target(&self) -> Result<&'a str, CanonicalizeError> {
        match self.positional.as_slice() {
            [target] => Ok(*target),
            _ => Err(refused("target positional form is undeclared")),
        }
    }
}

/// Whether `arg` switches `flag` on or off, or `None` when it is another flag.
/// The words are the ones that `gh` accepts behind `=`.
fn switch(arg: &str, flag: &str) -> Option<bool> {
    let value = arg.strip_prefix(flag)?;
    if value.is_empty() {
        return Some(true);
    }
    match value.strip_prefix('=')? {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

type Fields = (Map<String, Value>, Map<String, Value>, Option<String>);

fn read_cancel(args: &mut Arguments<'_>) -> Result<Fields, CanonicalizeError> {
    let mut force = false;
    while let Some(arg) = args.next_flag()? {
        force = switch(arg, "--force").ok_or_else(|| undeclared_flag(arg))?;
    }
    let (url, id) = run(args.target()?)?;
    let target = Map::from_iter([("run_id".into(), json!(id))]);
    Ok((target, switches([("force", force)]), url))
}

fn read_rerun(args: &mut Arguments<'_>) -> Result<Fields, CanonicalizeError> {
    let mut failed = None;
    let mut debug = false;
    let mut job = None;
    while let Some(arg) = args.next_flag()? {
        if let Some(on) = switch(arg, "--failed") {
            failed = on.then_some(arg);
        } else if let Some(on) = switch(arg, "--debug").or_else(|| switch(arg, "-d")) {
            debug = on;
        } else if let Some(value) = args.value(arg, "--job", "-j")? {
            let id = positive_id(value)
                .ok_or_else(|| refused(format!("--job {value:?}: not the number of a job")))?;
            if job.replace(id).is_some() {
                return Err(refused("--job may be provided only once"));
            }
        } else {
            return Err(undeclared_flag(arg));
        }
    }
    // With a job, `gh` ignores the run beside it. A run URL still names the
    // repository.
    let (url, target) = match job {
        Some(job) => {
            // A job runs again as a whole, so there is nothing to select in it.
            if let Some(flag) = failed {
                return Err(undeclared_flag(flag));
            }
            let url = if args.positional.is_empty() {
                None
            } else {
                run(args.target()?)?.0
            };
            (url, ("job_id".into(), json!(job)))
        }
        None => {
            let (url, id) = run(args.target()?)?;
            (url, ("run_id".into(), json!(id)))
        }
    };
    let body = switches([("failed", failed.is_some()), ("debug", debug)]);
    Ok((Map::from_iter([target]), body, url))
}

/// A run by its number or its URL, with the repository of the URL.
fn run(target: &str) -> Result<(Option<String>, i64), CanonicalizeError> {
    governed_thread_target(target, RUN_SEGMENT)
        .and_then(|(url, digits)| Some((url, positive_id(digits)?)))
        .ok_or_else(|| invalid_thread_target(target, RUN_SEGMENT))
}

/// The fields that are switched on. A switch that is off is left out, as an
/// ordinary request has no body.
fn switches<const N: usize>(all: [(&str, bool); N]) -> Map<String, Value> {
    all.into_iter()
        .filter(|(_, on)| *on)
        .map(|(name, _)| (name.into(), true.into()))
        .collect()
}

fn read_dispatch<R: Read>(
    args: &mut Arguments<'_>,
    stdin: &mut R,
) -> Result<Fields, CanonicalizeError> {
    let mut git_ref = None;
    let mut json_input = false;
    let mut raw = Vec::new();
    let mut typed = Vec::new();
    while let Some(arg) = args.next_flag()? {
        if let Some(on) = switch(arg, "--json") {
            json_input = on;
        } else if let Some(value) = args.value(arg, "--ref", "-r")? {
            set_once(&mut git_ref, value.to_string(), "--ref")?;
        } else if let Some(field) = args.value(arg, "--raw-field", "-f")? {
            raw.push(input_field(arg, field)?);
        } else if let Some(field) = args.value(arg, "--field", "-F")? {
            typed.push(input_field(arg, field)?);
        } else {
            return Err(undeclared_flag(arg));
        }
    }
    let target = workflow(args.target()?)?;
    let git_ref = git_ref.filter(|value| !value.is_empty()).ok_or_else(|| {
        refused("workflow run through the shim requires --ref: the shim cannot look up the repository's default branch, so it does not guess one")
    })?;
    let mut inputs = Map::new();
    if json_input {
        if !raw.is_empty() || !typed.is_empty() {
            return Err(refused("only one of STDIN or -f/-F can be passed"));
        }
        let text = read_body_file_from(Path::new("-"), stdin).map_err(refused)?;
        // `gh` starts the workflow without inputs when nothing was piped in.
        if !text.is_empty() {
            let document: Value = serde_json::from_str(&text)
                .map_err(|error| refused(format!("{DISPATCH} payload is not JSON: {error}")))?;
            read_inputs(&document, DISPATCH, &mut inputs)?;
        }
    }
    // `gh` applies all raw fields first, then the others, and the last one wins.
    for (name, value) in raw {
        inputs.insert(name.into(), value.into());
    }
    let mut stdin_read = false;
    for (name, value) in typed {
        let value = match value.strip_prefix('@') {
            Some("-") if std::mem::replace(&mut stdin_read, true) => {
                return Err(refused(format!(
                    "{name}: --field @- may read stdin only once on a governed write"
                )));
            }
            Some(file) => read_body_file_from(Path::new(file), stdin).map_err(refused)?,
            None => value.to_string(),
        };
        inputs.insert(name.into(), value.into());
    }
    let target = Map::from_iter([("workflow".into(), target)]);
    Ok((target, dispatch_body(git_ref, inputs)?, None))
}

fn input_field<'a>(flag: &str, field: &'a str) -> Result<(&'a str, &'a str), CanonicalizeError> {
    field
        .split_once('=')
        .filter(|(name, _)| !name.is_empty())
        .ok_or_else(|| refused(format!("{flag} takes name=value")))
}

/// Add the inputs of a JSON object. GitHub gets every input as text, and `gh`
/// refuses other types too.
fn read_inputs(
    document: &Value,
    row: &str,
    inputs: &mut Map<String, Value>,
) -> Result<(), CanonicalizeError> {
    let object = document
        .as_object()
        .ok_or_else(|| refused(format!("{row} payload must be a JSON object")))?;
    for (name, value) in object {
        text_field(value, name, row)?;
        inputs.insert(name.clone(), value.clone());
    }
    Ok(())
}

fn text_field<'a>(value: &'a Value, name: &str, row: &str) -> Result<&'a str, CanonicalizeError> {
    value
        .as_str()
        .ok_or_else(|| refused(format!("{row} needs {name} as a string")))
}

/// Digits as an ID. GitHub's own are signed 64-bit numbers.
fn positive_id(digits: &str) -> Option<i64> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|id| *id > 0)
}

/// A workflow by its file name or its number. `gh` also finds one by the name
/// in the file, but the shim has no list of workflows to look it up in.
fn workflow(name: &str) -> Result<Value, CanonicalizeError> {
    if let Some(id) = positive_id(name) {
        return Ok(json!(id));
    }
    let is_file = [".yml", ".yaml"].iter().any(|end| name.ends_with(end))
        && name.len() <= MAX_NAME_BYTES
        && !name.contains("..")
        && !name.contains(|c: char| c.is_control() || matches!(c, '/' | '\\'));
    if !is_file {
        return Err(refused(format!(
            "{name:?}: not the file name of a workflow, such as ci.yml, or its number"
        )));
    }
    Ok(name.into())
}

fn dispatch_body(
    git_ref: String,
    inputs: Map<String, Value>,
) -> Result<Map<String, Value>, CanonicalizeError> {
    if git_ref.len() > MAX_NAME_BYTES || git_ref.contains(|c: char| c.is_control() || c == ':') {
        return Err(refused(format!(
            "{git_ref:?}: not the name of a branch or tag in the target repository"
        )));
    }
    let bytes: usize = inputs
        .iter()
        .map(|(name, value)| name.len() + value.as_str().map_or(0, str::len))
        .sum();
    if inputs.len() > MAX_INPUTS || bytes > MAX_INPUT_BYTES {
        return Err(refused(INPUT_LIMIT));
    }
    let mut body = Map::from_iter([("ref".into(), git_ref.into())]);
    if !inputs.is_empty() {
        body.insert("inputs".into(), inputs.into());
    }
    Ok(body)
}

/// Read a raw POST to one of the endpoints. The request is the same as for the
/// command, so Service Connections checks both spellings alike.
pub(super) fn canonicalize_api<R: Read>(
    args: &[OsString],
    tuple: &str,
    manifest_version: u64,
    stdin: &mut R,
) -> Result<GovernedRequest, CanonicalizeError> {
    let shape = api_args(args)
        .and_then(api_request_shape)
        .ok_or_else(|| refused("api endpoint is undeclared"))?;
    let segments = shape.path.split('/').collect::<Vec<_>>();
    let ["", "repos", owner, name, "actions", _, id, _] = segments.as_slice() else {
        return Err(refused(API_TARGETS));
    };
    let repository =
        canonical_repository_key(&format!("{owner}/{name}")).ok_or_else(|| refused(API_TARGETS))?;
    let glob = tuple.trim_start_matches("api:POST:");
    let action = action_of(glob);
    let (target, body) = if action != DISPATCH {
        let id = positive_id(id).ok_or_else(|| refused(API_TARGETS))?;
        let field = if glob == RERUN_JOB_GLOB {
            "job_id"
        } else {
            "run_id"
        };
        let body = if action == CANCEL {
            let row = "the governed run cancel";
            if !api_payload_items(args, row, stdin)?.is_empty() {
                return Err(refused(format!("{row} takes no payload")));
            }
            switches([("force", glob == FORCE_CANCEL_GLOB)])
        } else {
            let debug = read_debug_payload(args, stdin)?;
            switches([("failed", glob == RERUN_FAILED_GLOB), ("debug", debug)])
        };
        (Map::from_iter([(field.into(), json!(id))]), body)
    } else {
        let decoded =
            aft_base::percent_decode::percent_decode(id).ok_or_else(|| refused(API_TARGETS))?;
        let target = Map::from_iter([("workflow".into(), workflow(&decoded)?)]);
        (target, read_dispatch_payload(args, stdin)?)
    };
    let repository = Some(repository);
    Ok(request(action, target, body, repository, manifest_version))
}

/// The payload of a raw rerun: nothing, or the switch for debug logging.
fn read_debug_payload<R: Read>(
    args: &[OsString],
    stdin: &mut R,
) -> Result<bool, CanonicalizeError> {
    let row = "the governed rerun";
    let mut fields = Vec::new();
    for item in api_payload_items(args, row, stdin)? {
        match item {
            PayloadItem::Field { name, value } => fields.push((name, value)),
            PayloadItem::Document(Value::Object(object)) => fields.extend(object),
            PayloadItem::Document(_) => {
                return Err(refused(format!("{row} payload must be a JSON object")))
            }
        }
    }
    let mut debug = false;
    for (name, value) in fields {
        if name != DEBUG_FIELD {
            return Err(refused(format!(
                "{name} is not declared; {row} admits only {DEBUG_FIELD}"
            )));
        }
        debug = value.as_bool().ok_or_else(|| {
            refused(format!(
                "{row} needs {DEBUG_FIELD} as true or false; use --field, not --raw-field"
            ))
        })?;
    }
    Ok(debug)
}

/// The payload of a raw dispatch: `ref`, and `inputs` as an object behind
/// `--input` or as fields in `gh`'s syntax, `inputs[name]=value`.
fn read_dispatch_payload<R: Read>(
    args: &[OsString],
    stdin: &mut R,
) -> Result<Map<String, Value>, CanonicalizeError> {
    let row = "the governed workflow dispatch";
    let undeclared = |name: &str| {
        refused(format!(
            "{name} is not declared; {row} admits only ref, inputs"
        ))
    };
    let mut git_ref = None;
    let mut inputs = Map::new();
    for item in api_payload_items(args, row, stdin)? {
        match item {
            PayloadItem::Field { name, value } if name == "ref" => {
                let value = text_field(&value, "ref", row)?;
                set_once(&mut git_ref, value.to_string(), "ref")?;
            }
            PayloadItem::Field { name, value } => {
                let input = name
                    .strip_prefix("inputs[")
                    .and_then(|name| name.strip_suffix(']'))
                    .filter(|name| !name.is_empty() && !name.contains(['[', ']']))
                    .ok_or_else(|| undeclared(&name))?;
                text_field(&value, input, row)?;
                inputs.insert(input.into(), value);
            }
            PayloadItem::Document(document) => {
                let object = document
                    .as_object()
                    .ok_or_else(|| refused(format!("{row} payload must be a JSON object")))?;
                for (name, value) in object {
                    match name.as_str() {
                        "ref" => git_ref = Some(text_field(value, "ref", row)?.to_string()),
                        "inputs" => read_inputs(value, row, &mut inputs)?,
                        _ => return Err(undeclared(name)),
                    }
                }
            }
        }
    }
    let git_ref = git_ref
        .filter(|value| !value.is_empty())
        .ok_or_else(|| refused(format!("{row} requires a ref")))?;
    dispatch_body(git_ref, inputs)
}

/// What `gh` 2.106.0 prints on standard output when GitHub accepts the request
/// (pkg/cmd/run/cancel, pkg/cmd/run/rerun and pkg/cmd/workflow/run). Outside a
/// terminal a rerun prints nothing, and a started workflow the URL of its run,
/// or nothing when GitHub named none.
pub(super) fn confirmation(result: &Value, request: &Value, terminal: bool) -> Option<String> {
    if result["accepted"] != true {
        return None;
    }
    let target = &request["target"];
    let on = |field: &str| request["body"][field] == true;
    match request["action"].as_str()? {
        CANCEL => Some(format!(
            "✓ Request to {}cancel workflow {} submitted.\n",
            if on("force") { "force " } else { "" },
            target["run_id"]
        )),
        RERUN if !terminal => Some(String::new()),
        RERUN => {
            // `gh` also names the run of a job. It reads that from GitHub, and
            // the reply doesn't have it.
            let what = match target.get("job_id") {
                Some(job) => format!("job {job}"),
                None => format!("run {}", target["run_id"]),
            };
            Some(format!(
                "✓ Requested rerun {}of {what}{}\n",
                if on("failed") { "(failed jobs) " } else { "" },
                if on("debug") {
                    " with debug logging enabled"
                } else {
                    ""
                },
            ))
        }
        DISPATCH => {
            let url = result["html_url"].as_str().map(|url| format!("{url}\n"));
            let url = url.unwrap_or_default();
            if !terminal {
                return Some(url);
            }
            let workflow = match &target["workflow"] {
                Value::String(name) => name.clone(),
                id => id.to_string(),
            };
            let git_ref = request["body"]["ref"].as_str()?;
            let view = result["run_id"]
                .as_u64()
                .map(|id| format!("To see the created workflow run, try: gh run view {id}\n"));
            Some(format!(
                "✓ Created workflow_dispatch event for {workflow} at {git_ref}\n{url}\n{}To see runs for this workflow, try: gh run list --workflow={workflow:?}\n",
                view.unwrap_or_default(),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "actions_runs_tests.rs"]
mod tests;
