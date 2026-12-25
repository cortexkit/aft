//! A repository's private security reports, read and changed by the operator.
//!
//! `gh api` reaches them at `repos/OWNER/REPO/security-advisories` and, for one
//! report, below it. They can describe a hole that isn't fixed yet, so reading
//! them is an operator command as much as changing them. The commands run under
//! the person's own login after an audit line, and only with
//! `GH_SHIM_BYPASS=operator`.
//!
//! Only one spelling of each request is admitted. Everything else that names
//! these endpoints is refused, whatever method it uses. That includes a request
//! for a CVE number, which GitHub can't take back.

use super::api_rules::with_path_segments;
use super::repo_scope::valid_repository_component;
use super::*;

/// The version of the command list from which the classifier admits the rows.
pub(super) const VERSION: u64 = 34;
pub(super) const LIST_GLOB: &str = "/repos/*/*/security-advisories";
pub(super) const REPORT_GLOB: &str = "/repos/*/*/security-advisories/*";
const HOST: &str = "github.com";

/// The flags that change only what `gh` prints. The second group takes a value.
const OUTPUT_SWITCHES: &[&str] = &[
    "--include",
    "-i",
    "--paginate",
    "--slurp",
    "--silent",
    "--verbose",
];
const OUTPUT_VALUES: &[&str] = &["--jq", "-q", "--template", "-t"];
const FIELDS: &[&str] = &["--field", "-F", "--raw-field", "-f", "--input"];
/// Headers that change neither the method nor the login of the request.
const HEADERS: &[&str] = &["accept", "x-github-api-version"];

/// One admitted request.
struct Request {
    repository: String,
    method: &'static str,
    glob: &'static str,
}

impl Request {
    fn tuple(&self) -> String {
        format!("api:{}:{}", self.method, self.glob)
    }
}

/// `args` from `api` on, as far as every flag in it is known.
struct Invocation<'a> {
    method: Option<String>,
    endpoint: &'a str,
    has_fields: bool,
}

impl<'a> Invocation<'a> {
    fn parse(args: &'a [OsString]) -> Option<Self> {
        let mut method = None;
        let mut endpoint = None;
        let mut has_fields = false;
        let mut words = args[1..].iter();
        while let Some(word) = words.next() {
            let word = word.to_str()?;
            if OUTPUT_SWITCHES.contains(&word) {
                continue;
            }
            if !word.starts_with('-') {
                if endpoint.replace(word).is_some() {
                    return None;
                }
                continue;
            }
            let (flag, joined) = split_flag(word);
            let value = match joined {
                Some(value) => value,
                None => words.next()?.to_str()?,
            };
            match flag {
                "--method" | "-X" => {
                    if method.replace(value.to_ascii_uppercase()).is_some() {
                        return None;
                    }
                }
                "--header" | "-H" => {
                    let (name, _) = value.split_once(':')?;
                    if !HEADERS.contains(&name.trim().to_ascii_lowercase().as_str()) {
                        return None;
                    }
                }
                flag if FIELDS.contains(&flag) => has_fields = true,
                flag if OUTPUT_VALUES.contains(&flag) => {}
                _ => return None,
            }
        }
        Some(Self {
            method,
            endpoint: endpoint?,
            has_fields,
        })
    }

    /// The method `gh` sends: the named one, else POST with a body.
    fn effective_method(&self) -> &str {
        match &self.method {
            Some(method) => method,
            None if self.has_fields => "POST",
            None => "GET",
        }
    }

    fn admitted(&self) -> Option<Request> {
        let method = match self.effective_method() {
            "GET" => "GET",
            "PATCH" => "PATCH",
            _ => return None,
        };
        let (path, query) = match self.endpoint.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (self.endpoint, None),
        };
        // A query only filters a read. A `#` would hide the rest from GitHub.
        if query.is_some_and(|query| method != "GET" || query.contains('#')) {
            return None;
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        let segments: Vec<_> = path.split('/').collect();
        let (owner, name, glob) = match segments.as_slice() {
            ["repos", owner, name, "security-advisories"] if method == "GET" => {
                (owner, name, LIST_GLOB)
            }
            ["repos", owner, name, "security-advisories", id] if is_report_id(id) => {
                (owner, name, REPORT_GLOB)
            }
            _ => return None,
        };
        (valid_repository_component(owner) && valid_repository_component(name)).then(|| Request {
            repository: format!("{owner}/{name}").to_ascii_lowercase(),
            method,
            glob,
        })
    }
}

/// A flag and the value joined to it: `--method=PATCH`, `-XPATCH`, `-X=PATCH`.
fn split_flag(word: &str) -> (&str, Option<&str>) {
    if word.starts_with("--") {
        return match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word, None),
        };
    }
    match word.char_indices().nth(2) {
        Some((end, _)) => {
            let (flag, value) = word.split_at(end);
            (flag, Some(value.strip_prefix('=').unwrap_or(value)))
        }
        None => (word, None),
    }
}

/// `GHSA-xxxx-xxxx-xxxx` in the letters and digits that GitHub uses.
fn is_report_id(id: &str) -> bool {
    let Some(groups) = id.strip_prefix("GHSA-") else {
        return false;
    };
    let groups: Vec<_> = groups.split('-').collect();
    groups.len() == 3
        && groups.iter().all(|group| {
            group.len() == 4
                && group
                    .bytes()
                    .all(|byte| b"23456789cfghjmpqrvwx".contains(&byte))
        })
}

/// Whether an endpoint, however it is spelled, is a repository's security
/// reports: also with `..`, with escaped characters, as a full address, or
/// under the repository's number.
fn names_reports(endpoint: &str) -> bool {
    with_path_segments(endpoint, |segments| {
        segments.iter().enumerate().any(|(index, segment)| {
            // Elsewhere the word is a folder or a branch of the repository.
            let after = |distance: usize, word: &str| {
                index
                    .checked_sub(distance)
                    .is_some_and(|start| segments[start].eq_ignore_ascii_case(word))
            };
            segment.eq_ignore_ascii_case("security-advisories")
                && (after(3, "repos") || after(2, "repositories"))
        })
    })
    // An escape that can't be decoded hides the path.
    .unwrap_or_else(|| {
        endpoint
            .to_ascii_lowercase()
            .contains("security-advisories")
    })
}

/// `args` from the word `api` on, or `None` for another command.
fn api_args(args: &[OsString]) -> Option<&[OsString]> {
    let (verb, _, index) = command_head(args)?;
    (verb == "api").then(|| &args[index..])
}

/// How a call that names security reports is judged. `None` for any other call.
fn judge(args: &[OsString]) -> Option<Option<Request>> {
    let api = api_args(args)?;
    match Invocation::parse(api) {
        Some(invocation) if names_reports(invocation.endpoint) => {
            // A flag in front of `api` isn't part of an admitted request.
            Some(invocation.admitted().filter(|_| api.len() == args.len()))
        }
        Some(_) => None,
        // A flag that isn't known can hide which word is the endpoint.
        None => api[1..]
            .iter()
            .filter_map(|word| word.to_str())
            .any(names_reports)
            .then_some(None),
    }
}

pub(super) fn classify_api(
    args: &[OsString],
    manifest: &Manifest,
    platform: &str,
) -> Option<Classification> {
    let request = judge(args)?;
    Some(
        request
            .filter(|_| manifest.manifest_version >= VERSION)
            .and_then(|request| {
                manifest
                    .api_rules
                    .iter()
                    .find(|rule| {
                        rule.path_glob == request.glob
                            && rule.method.eq_ignore_ascii_case(request.method)
                            && rule.tier == Tier::Admin
                            && platform_matches(&rule.platform, platform)
                    })
                    .map(|rule| Classification::Admin {
                        tuple: api_tuple(rule),
                    })
            })
            .unwrap_or(Classification::Unclassified),
    )
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    now: u64,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> Option<i32> {
    let request = judge(args)?;
    // A worker never gets the person's login, whatever it asks for.
    if let Err(text) = native_guard::permission_from_process() {
        return Some(refuse(RefusalCode::WorkerNativeGh, &text));
    }
    let Some(request) = request else {
        return Some(refuse_undeclared());
    };
    let Some(manifest) = list_in_force(paths) else {
        return Some(refuse(
            RefusalCode::ManifestUnavailable,
            command_list::texts::NO_LIST_FOR_SECURITY_REPORTS,
        ));
    };
    let tuple = request.tuple();
    let listed = |manifest: &Manifest| {
        matches!(
            classify_api(args, manifest, current_platform()),
            Some(Classification::Admin { .. })
        )
    };
    if !listed(&manifest) {
        return Some(refuse_undeclared());
    }
    if !operator_bypass_requested() {
        return Some(refuse_operator_command(
            RefusalCode::AdminTier,
            &format!("`{tuple}` runs under the operator's identity, not the bot's."),
        ));
    }
    // The person's settings can name another GitHub server.
    let mut forwarded = args.to_vec();
    forwarded.extend(["--hostname", HOST].map(OsString::from));
    Some(dispatch_audited_bypass(
        &forwarded,
        &tuple,
        Some(&request.repository),
        &manifest.detectors,
        paths,
        now,
        // The list can go while the audit line is written.
        |forwarded| match list_in_force(paths) {
            Some(manifest) if listed(&manifest) => delegate(forwarded),
            _ => refuse(
                RefusalCode::ManifestUnavailable,
                command_list::texts::NO_LIST_FOR_SECURITY_REPORTS,
            ),
        },
    ))
}

fn refuse_undeclared() -> i32 {
    refuse(
        RefusalCode::Unclassified,
        &format!(
            "{}; the operator can run `gh api` with GET or PATCH on repos/OWNER/REPO/security-advisories/GHSA-xxxx-xxxx-xxxx, and with GET on repos/OWNER/REPO/security-advisories",
            command_list::texts::undeclared_operation("this security report operation")
        ),
    )
}

#[cfg(test)]
#[path = "security_advisories_tests.rs"]
mod tests;
