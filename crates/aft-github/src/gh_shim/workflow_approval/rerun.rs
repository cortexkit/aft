use super::{
    actions_route, positive_number, possible_api_args, refuse, rename_guard,
    starts_with_ignore_ascii_case, HeadRepository, Preflight, RefusalCode, RepoRoute, API_VALUES,
    HOST, REPOSITORY_ALIAS,
};
use serde::Deserialize;
use std::{ffi::OsString, time::Instant};

const BAD_TARGET: &str = "name one run ID or job ID and a verifiable github.com repository";

enum Command {
    Cli,
    Api,
}

pub(super) fn guard(args: &[OsString], delegate: impl FnOnce(&[OsString]) -> i32) -> i32 {
    let mut routes = possible_api_args(args)
        .into_iter()
        .flat_map(|api_args| api_args[1..].iter())
        .filter_map(|arg| rerun_route(arg.to_str()?));
    let command = if routes.clone().any(|route| route == RepoRoute::NumericAlias) {
        return refusal(REPOSITORY_ALIAS);
    } else if routes.next().is_some() {
        Command::Api
    } else if targets_cli_rerun(args) {
        Command::Cli
    } else {
        return delegate(args);
    };
    match check(args, command) {
        Ok(checked) => delegate(&checked),
        Err(reason) => refusal(&reason),
    }
}

fn refusal(reason: &str) -> i32 {
    refuse(
        RefusalCode::WorkflowApprovalRefused,
        &format!("workflow rerun refused: {reason}"),
    )
}

fn targets_cli_rerun(args: &[OsString]) -> bool {
    let mut args = args.iter().map(|arg| arg.to_str().unwrap_or(""));
    let mut in_run = false;
    while let Some(arg) = args.next() {
        // Upstream accepts options before the verb or subcommand, including
        // options whose separate values are not command words.
        if API_VALUES
            .iter()
            .copied()
            .chain([
                ("--repo", "-R"),
                ("--job", "-j"),
                ("--hostname", ""),
                ("--config-dir", ""),
            ])
            .any(|(long, short)| flag(arg, long, short, &mut args).is_some())
            || arg.starts_with('-')
        {
            continue;
        }
        if in_run {
            return arg.eq_ignore_ascii_case("rerun");
        }
        if !arg.eq_ignore_ascii_case("run") {
            return false;
        }
        in_run = true;
    }
    false
}

fn rerun_route(path: &str) -> Option<RepoRoute> {
    actions_route(path, |kind, operation| {
        (kind.eq_ignore_ascii_case("runs") || kind.eq_ignore_ascii_case("jobs"))
            && starts_with_ignore_ascii_case(operation, "rerun")
    })
}

enum Id {
    Run(u64),
    Job(u64),
}

fn check(args: &[OsString], command: Command) -> Result<Vec<OsString>, String> {
    let input = args
        .iter()
        .map(|arg| arg.to_str().ok_or(BAD_TARGET))
        .collect::<Result<Vec<_>, _>>()?;
    if matches!(command, Command::Api) && input.first() != Some(&"api") {
        return Err(BAD_TARGET.into());
    }
    let reader = Preflight::new(Instant::now() + rename_guard::CHECK_BUDGET)?;
    let (repo, id, checked) = match command {
        Command::Cli => cli_target(&reader, &input)?,
        Command::Api => api_target(&reader, &input)?,
    };
    let run_id = match id {
        Id::Run(id) => id,
        Id::Job(id) => {
            let job: Job = reader.json(&format!("repos/{repo}/actions/jobs/{id}"))?;
            if job.id != id || job.run_id == 0 {
                return Err("GitHub did not bind the job to its workflow run".into());
            }
            job.run_id
        }
    };
    let run: Run = reader.json(&format!("repos/{repo}/actions/runs/{run_id}"))?;
    if run.id != run_id {
        return Err("GitHub returned a different workflow run".into());
    }
    if !run.head_repository.full_name.eq_ignore_ascii_case(&repo) {
        return Err(format!(
            "run {run_id} has a different head repository; fork workflow runs cannot be rerun"
        ));
    }
    reader.check_time()?;
    Ok(checked.into_iter().map(OsString::from).collect())
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    head_repository: HeadRepository,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    name_with_owner: String,
    url: String,
}

fn repository_name(value: &str) -> Option<&str> {
    let (owner, name) = value.split_once('/')?;
    (super::valid_repository_component(owner) && super::valid_repository_component(name))
        .then_some(value)
}

fn resolve_repository(reader: &Preflight, name: Option<&str>) -> Result<String, String> {
    let mut args = vec!["repo", "view"];
    if let Some(name) = name {
        args.push(repository_name(name).ok_or(BAD_TARGET)?);
    }
    args.extend(["--json", "nameWithOwner,url"]);
    let response = reader.command(&args, "the rerun repository")?;
    let repo: Repository = serde_json::from_str(&response).map_err(|_| BAD_TARGET)?;
    if !repo
        .url
        .eq_ignore_ascii_case(&format!("https://{HOST}/{}", repo.name_with_owner))
        || name.is_some_and(|name| !name.eq_ignore_ascii_case(&repo.name_with_owner))
    {
        return Err(BAD_TARGET.into());
    }
    Ok(repository_name(&repo.name_with_owner)
        .ok_or(BAD_TARGET)?
        .to_owned())
}

fn cli_target(reader: &Preflight, args: &[&str]) -> Result<(String, Id, Vec<String>), String> {
    let mut positional = Vec::new();
    let mut forwarded = Vec::new();
    let mut job = None;
    let mut explicit = None;
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if let Some(value) = flag(arg, "--repo", "-R", &mut iter) {
            if explicit.replace(value).is_some() {
                return Err(BAD_TARGET.into());
            }
        } else if let Some(value) = flag(arg, "--job", "-j", &mut iter) {
            let id = positive_number(value).ok_or(BAD_TARGET)?;
            if job.replace(id).is_some() {
                return Err(BAD_TARGET.into());
            }
            forwarded.extend(["--job".to_owned(), id.to_string()]);
        } else if matches!(
            arg.split_once('=').map_or(arg, |(key, _)| key),
            "--failed" | "--debug" | "-d"
        ) {
            forwarded.push(arg.into());
        } else if arg.starts_with('-') {
            return Err(BAD_TARGET.into());
        } else {
            positional.push(arg);
        }
    }
    let run = match positional.as_slice() {
        ["run", "rerun"] => None,
        ["run", "rerun", id] => Some(positive_number(id).ok_or(BAD_TARGET)?),
        _ => return Err(BAD_TARGET.into()),
    };
    // Upstream gh selects the job even when both IDs were given.
    let id = job
        .map(Id::Job)
        .or_else(|| run.map(Id::Run))
        .ok_or(BAD_TARGET)?;
    let qualified = explicit.and_then(|value| {
        ["github.com/", "https://github.com/"]
            .into_iter()
            .find(|prefix| starts_with_ignore_ascii_case(value, prefix))
            .map(|prefix| &value[prefix.len()..])
    });
    let repo = if let Some(repo) = qualified {
        repository_name(repo).ok_or(BAD_TARGET)?.to_owned()
    } else {
        // Even an explicit OWNER/REPO can have an implicit Enterprise host.
        resolve_repository(reader, explicit)?
    };
    let mut checked = vec![
        "run".into(),
        "rerun".into(),
        "--repo".into(),
        format!("{HOST}/{repo}"),
    ];
    if let Some(run) = run {
        checked.push(run.to_string());
    }
    checked.extend(forwarded);
    Ok((repo, id, checked))
}

fn api_target(reader: &Preflight, args: &[&str]) -> Result<(String, Id, Vec<String>), String> {
    let Some(("api", rest)) = args.split_first().map(|(head, rest)| (*head, rest)) else {
        return Err(BAD_TARGET.into());
    };
    let mut iter = rest.iter().copied();
    let mut endpoint = None;
    let mut host = None;
    while let Some(arg) = iter.next() {
        if let Some(value) = flag(arg, "--hostname", "", &mut iter) {
            if !value.eq_ignore_ascii_case(HOST) || host.replace(value).is_some() {
                return Err(BAD_TARGET.into());
            }
        } else if API_VALUES
            .iter()
            .copied()
            .any(|(long, short)| flag(arg, long, short, &mut iter).is_some())
            || matches!(arg, "--silent" | "--include" | "-i" | "--verbose")
        {
            continue;
        } else if arg.starts_with('-') || endpoint.replace(arg).is_some() {
            return Err(BAD_TARGET.into());
        }
    }
    let endpoint = endpoint.ok_or(BAD_TARGET)?;
    let path = endpoint.strip_prefix('/').unwrap_or(endpoint);
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    let parts: Vec<_> = path.split('/').collect();
    let ["repos", owner, repo, "actions", kind, id, operation] = parts.as_slice() else {
        return Err(BAD_TARGET.into());
    };
    let repo = format!("{owner}/{repo}");
    repository_name(&repo).ok_or(BAD_TARGET)?;
    let id = positive_number(id).ok_or(BAD_TARGET)?;
    let id = match (*kind, *operation) {
        ("runs", "rerun" | "rerun-failed-jobs") => Id::Run(id),
        ("jobs", "rerun") => Id::Job(id),
        _ => return Err(BAD_TARGET.into()),
    };
    let mut checked = args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
    if host.is_none() {
        resolve_repository(reader, Some(&repo))?;
        checked.extend(["--hostname".into(), HOST.into()]);
    }
    Ok((repo, id, checked))
}

fn flag<'a>(
    arg: &'a str,
    long: &str,
    short: &str,
    iter: &mut impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    if arg == long || (!short.is_empty() && arg == short) {
        return Some(iter.next().unwrap_or(""));
    }
    arg.strip_prefix(long)
        .and_then(|value| value.strip_prefix('='))
        .or_else(|| {
            if short.is_empty() {
                return None;
            }
            let value = arg.strip_prefix(short)?;
            Some(value.strip_prefix('=').unwrap_or(value))
        })
}
