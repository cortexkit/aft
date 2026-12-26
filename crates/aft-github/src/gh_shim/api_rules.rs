use super::{
    ApiRule, MERGE_ASYNC_PATH_GLOB, PRIVATE_REPORTING_PATH_GLOB, PULL_EDIT_METHOD,
    PULL_EDIT_PATH_GLOB, REVIEW_REPLY_PATH_GLOB, STACK_ADD_PATH_GLOB, STACK_CREATE_PATH_GLOB,
    STACK_UNSTACK_PATH_GLOB,
};
use std::ffi::OsString;

pub(super) fn with_path_segments<T>(
    endpoint: &str,
    inspect: impl FnOnce(&[&str]) -> T,
) -> Option<T> {
    let path = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    let decoded = aft_base::percent_decode::percent_decode(path)?;
    let mut segments = Vec::new();
    for part in decoded.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(part),
        }
    }
    Some(inspect(&segments))
}

pub(super) fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
}

pub(super) fn is_graphql_endpoint(endpoint: &str) -> bool {
    with_path_segments(endpoint, |segments| {
        segments
            .last()
            .is_some_and(|last| starts_with_ignore_ascii_case(last, "graphql"))
    })
    .unwrap_or(false)
}

/// Whether a `gh api` call (arguments from `api` on) writes.
pub(super) fn api_invocation_writes(args: &[OsString]) -> bool {
    let Some(shape) = api_request_shape(args) else {
        return true;
    };
    if is_graphql_endpoint(&shape.path) {
        return !super::graphql_query_is_read_only(args);
    }
    !matches!(shape.effective_method().as_str(), "GET" | "HEAD")
}

pub(super) fn contains_placeholder(value: &str) -> bool {
    ["owner", "repo", "branch"].into_iter().any(|name| {
        value.contains(&format!("{{{name}}}"))
            || value
                .match_indices(&format!(":{name}"))
                .any(|(start, token)| {
                    !value
                        .as_bytes()
                        .get(start + token.len())
                        .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
                })
    })
}

/// Commands without subcommands. The word behind them is an argument.
const WITHOUT_SUBCOMMANDS: &[&str] = &["browse", "completion", "help", "status", "version"];

/// The command word, its subcommand and the index of the command word.
///
/// Until `gh` has found the subcommand it doesn't know that one's flags, and
/// takes the word behind any of them for its value: `gh issue -b view comment 7`
/// comments. Behind such a flag, the flag itself is returned as the subcommand.
/// No command has that name, so nothing that knows commands accepts it.
pub(super) fn command_head(args: &[OsString]) -> Option<(String, Option<String>, usize)> {
    let mut words = command_words(args, 2)?.into_iter();
    let (verb, index) = words.next()?;
    Some((verb, words.next().map(|(word, _)| word), index))
}

/// The third word of a command (`add` in `gh repo deploy-key add key.pub`), or
/// a flag that hides it.
pub(super) fn nested_action(args: &[OsString]) -> Option<String> {
    let word = command_words(args, 3)?.into_iter().nth(2);
    word.map(|(word, _)| word)
}

/// The first words of a command with their indices.
fn command_words(args: &[OsString], count: usize) -> Option<Vec<(String, usize)>> {
    let mut words: Vec<(String, usize)> = Vec::new();
    let mut hiding = None;
    let mut skip_next = false;
    for (index, raw) in args.iter().enumerate() {
        let value = raw.to_str()?;
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if value.starts_with('-') {
            skip_next = matches!(value, "--repo" | "-R" | "--hostname" | "--config-dir");
            if hides_the_next_word(value) && !words.is_empty() {
                hiding.get_or_insert(value);
            }
            continue;
        }
        let word = hiding
            .take()
            .filter(|_| !WITHOUT_SUBCOMMANDS.contains(&words[0].0.as_str()))
            .map_or_else(
                || value.to_ascii_lowercase(),
                |flag| super::refused_flag_name(flag).to_string(),
            );
        words.push((word, index));
        if words.len() == count || words[0].0 == "api" {
            break;
        }
    }
    Some(words)
}

/// Whether `gh` may take the next word for the value of this flag while it
/// still looks for the command. `=` joins a value, and the value of a flag that
/// names the repository is skipped here, too.
fn hides_the_next_word(value: &str) -> bool {
    value.starts_with('-')
        && !value.contains('=')
        && !value.starts_with("-R")
        && !matches!(value, "--repo" | "--hostname")
}

/// Whether a flag stands where `gh` still looks for the command, so that the
/// command it runs isn't known.
pub(super) fn command_is_hidden(args: &[OsString]) -> bool {
    let Some((_, subcommand, index)) = command_head(args) else {
        return false;
    };
    subcommand.is_some_and(|word| word.starts_with('-'))
        || args[..index]
            .iter()
            .any(|arg| arg.to_str().is_none_or(hides_the_next_word))
}

pub(super) fn api_rule_matches_path(rule: &ApiRule, path: &str) -> bool {
    if matches!(
        rule.path_glob.as_str(),
        PRIVATE_REPORTING_PATH_GLOB
            | REVIEW_REPLY_PATH_GLOB
            | PULL_EDIT_PATH_GLOB
            | STACK_CREATE_PATH_GLOB
            | STACK_ADD_PATH_GLOB
            | STACK_UNSTACK_PATH_GLOB
            | MERGE_ASYNC_PATH_GLOB
            | super::workflow_approval::PATH_GLOB
            | super::environment_admin::PUT_GLOB
            | super::environment_admin::POLICY_GLOB
            | super::security_advisories::LIST_GLOB
            | super::security_advisories::REPORT_GLOB
            | super::comment_delete::ISSUE_COMMENT_GLOB
            | super::comment_delete::PULL_COMMENT_GLOB
    ) || super::actions_runs::GLOBS.contains(&rule.path_glob.as_str())
    {
        // glob's `*` can span slashes. These reviewed endpoints need each `*`
        // to match one path segment, not a subtree.
        return matches_segment_glob(&rule.path_glob, path);
    }
    glob::Pattern::new(&rule.path_glob).is_ok_and(|pattern| pattern.matches(path))
}

fn matches_segment_glob(pattern: &str, path: &str) -> bool {
    let pattern = pattern.split('/').collect::<Vec<_>>();
    let segments = path.split('/').collect::<Vec<_>>();
    pattern.len() == segments.len()
        && pattern.iter().zip(&segments).all(|(expected, actual)| {
            if *expected == "*" {
                !actual.is_empty()
            } else {
                expected == actual
            }
        })
}

/// Stable name for an API rule in bypass audits and governed requests.
pub(super) fn api_tuple(rule: &ApiRule) -> String {
    format!(
        "api:{}:{}",
        rule.method.to_ascii_uppercase(),
        rule.path_glob
    )
}

pub(super) fn is_api_tuple(tuple: &str) -> bool {
    tuple.starts_with("api:")
}

pub(super) fn targets_pull_patch(args: &[OsString]) -> bool {
    let Some((verb, _, index)) = command_head(args) else {
        return false;
    };
    if verb != "api" {
        return false;
    }
    api_request_shape(&args[index..]).is_some_and(|shape| {
        shape.method.as_deref() == Some(PULL_EDIT_METHOD)
            && matches_segment_glob(
                PULL_EDIT_PATH_GLOB,
                shape.path.split(['?', '#']).next().unwrap_or(&shape.path),
            )
    })
}

/// A `gh api` call as the shim reads it (arguments from `api` on).
pub(super) struct ApiRequestShape {
    /// The method named by `--method`/`-X`, upper-cased; `None` when unnamed.
    pub(super) method: Option<String>,
    /// The endpoint, with the leading slash upstream `gh` treats as implied.
    pub(super) path: String,
    /// Whether any field or `--input` payload is given.
    pub(super) has_fields: bool,
}

impl ApiRequestShape {
    /// The method upstream `gh` sends: the named one, else POST when a field
    /// or `--input` payload is given, else GET.
    pub(super) fn effective_method(&self) -> String {
        match &self.method {
            Some(method) => method.clone(),
            None if self.has_fields => "POST".to_string(),
            None => "GET".to_string(),
        }
    }
}

pub(super) fn api_request_shape(args: &[OsString]) -> Option<ApiRequestShape> {
    parse_api_request_shape(args, takes_a_value)
}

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

/// One `gh api` call whose every flag is known to `Invocation::parse`: its named
/// method, its one endpoint and whether it carries a field or `--input`.
pub(super) struct Invocation<'a> {
    method: Option<String>,
    pub(super) endpoint: &'a str,
    pub(super) has_fields: bool,
}

impl<'a> Invocation<'a> {
    /// `args` from `api` on, as far as every flag in it is known.
    pub(super) fn parse(args: &'a [OsString]) -> Option<Self> {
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
    pub(super) fn effective_method(&self) -> &str {
        match &self.method {
            Some(method) => method,
            None if self.has_fields => "POST",
            None => "GET",
        }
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

/// `args` from the word `api` on, or `None` for another command.
pub(super) fn api_args(args: &[OsString]) -> Option<&[OsString]> {
    let (verb, _, index) = command_head(args)?;
    (verb == "api").then(|| &args[index..])
}

/// Flags whose next argument is their value and not the endpoint. The method
/// and the fields are read apart from these.
fn takes_a_value(flag: &str) -> bool {
    matches!(
        flag,
        "--hostname" | "--header" | "-H" | "--cache" | "--preview" | "-p"
    ) || is_separate_api_output_filter(flag)
}

/// Extract only GraphQL documents whose bytes are visible in argv and cannot
/// be replaced by an input file or by gh's field expansion.
pub(super) fn inline_graphql_queries(args: &[OsString]) -> Option<Vec<&str>> {
    let mut queries = Vec::new();
    let mut endpoint_seen = false;
    let mut index = 1;
    while index < args.len() {
        let value = args[index].to_str()?;
        index += 1;
        if value == "--input" || value.starts_with("--input=") {
            return None;
        }
        let field = if matches!(value, "-f" | "-F" | "--field" | "--raw-field") {
            let field = args.get(index)?.to_str()?;
            index += 1;
            Some(field)
        } else if let Some(field) = value
            .strip_prefix("--field=")
            .or_else(|| value.strip_prefix("--raw-field="))
        {
            Some(field)
        } else if let Some(field) = value
            .strip_prefix("-f")
            .or_else(|| value.strip_prefix("-F"))
        {
            Some(field.strip_prefix('=').unwrap_or(field))
        } else {
            None
        };
        if let Some(field) = field {
            let (key, text) = field.split_once('=')?;
            if key == "query" {
                // Typed fields can load a file or expand repository and branch
                // placeholders, replacing the document we would inspect.
                let magic =
                    value == "--field" || value.starts_with("--field=") || value.starts_with("-F");
                if magic && (text.starts_with('@') || contains_placeholder(text)) {
                    return None;
                }
                queries.push(text);
            } else if key.starts_with("query[") {
                // Bracket syntax can replace the scalar with an array or object.
                return None;
            }
        } else if matches!(value, "graphql" | "/graphql") && !endpoint_seen {
            endpoint_seen = true;
        } else if matches!(
            value,
            "--method"
                | "-X"
                | "--header"
                | "-H"
                | "--hostname"
                | "--cache"
                | "--jq"
                | "-q"
                | "--template"
                | "-t"
        ) {
            args.get(index)?.to_str()?;
            index += 1;
        } else if matches!(
            value,
            "--paginate"
                | "--slurp"
                | "--silent"
                | "--include"
                | "-i"
                | "--verbose"
                | "--allow-escape-sequences"
        ) || [
            "--method=",
            "-X",
            "--header=",
            "-H",
            "--hostname=",
            "--cache=",
            "--jq=",
            "-q",
            "--template=",
            "-t",
        ]
        .iter()
        .any(|prefix| {
            value
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        }) {
            // These flags do not supply or replace the request document.
        } else {
            return None;
        }
    }
    (endpoint_seen && !queries.is_empty()).then_some(queries)
}

pub(super) fn is_separate_api_output_filter(value: &str) -> bool {
    matches!(value, "--jq" | "-q" | "--template" | "-t")
}

/// Show the flag without its `=value` when that spelling names the flag exactly.
pub(super) fn api_output_filter_flag(value: &str) -> Option<&str> {
    let flag = match value.split_once('=') {
        Some((flag, _)) if is_separate_api_output_filter(flag) => flag,
        _ => value,
    };
    (is_separate_api_output_filter(flag) || flag.starts_with("-q") || flag.starts_with("-t"))
        .then_some(flag)
}

fn parse_api_request_shape(
    args: &[OsString],
    skip_option_value: impl Fn(&str) -> bool,
) -> Option<ApiRequestShape> {
    let mut method = None;
    let mut path = None;
    let mut has_fields = false;
    let mut index = 1;
    while index < args.len() {
        let value = args[index].to_str()?;
        // Short flags can share one dash: `-iXDELETE` is `-i -XDELETE`. `-i` is
        // the only one without a value, so it alone can stand before another.
        let unbundled;
        let value = match value.strip_prefix("-i") {
            Some(rest) if !rest.trim_start_matches('i').is_empty() && !rest.starts_with('=') => {
                unbundled = format!("-{}", rest.trim_start_matches('i'));
                unbundled.as_str()
            }
            _ => value,
        };
        if matches!(value, "--method" | "-X") {
            method = Some(args.get(index + 1)?.to_str()?.to_ascii_uppercase());
            index += 2;
            continue;
        }
        if let Some(method_value) = value
            .strip_prefix("--method=")
            .or_else(|| value.strip_prefix("-X="))
            .or_else(|| value.strip_prefix("-X").filter(|rest| !rest.is_empty()))
        {
            method = Some(method_value.to_ascii_uppercase());
            index += 1;
            continue;
        }
        if is_api_field_argument(value) {
            has_fields = true;
            if matches!(value, "--input" | "--raw-field" | "--field" | "-F" | "-f") {
                args.get(index + 1)?.to_str()?;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if skip_option_value(value) {
            args.get(index + 1)?;
            index += 2;
            continue;
        }
        if value.starts_with('-') && value != "-" {
            // A short flag that isn't known can have others joined to it, also
            // the method or a field, so the call counts as a write.
            if !value.starts_with("--") && !is_known_short_api_flag(value) {
                return None;
            }
            index += 1;
            continue;
        }
        if path.is_none() {
            path = Some(value.to_string());
        }
        index += 1;
    }
    let path = path?;
    if path == "-" {
        return None;
    }
    // `gh api` accepts the endpoint with or without a leading slash
    // (`repos/o/r/...` and `/repos/o/r/...` are the same request), and the
    // slash-less spelling is the common one. Manifest globs are written with
    // the leading slash, so normalize here; otherwise the everyday form of a
    // declared admin endpoint reads as undeclared and refuses with the wrong
    // reason.
    let path = if path.starts_with('/') || has_http_scheme(&path) {
        path
    } else {
        format!("/{path}")
    };
    Some(ApiRequestShape {
        method,
        path,
        has_fields,
    })
}

pub(super) fn has_http_scheme(value: &str) -> bool {
    value.split_once(':').is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// The short flags of `gh api` that say nothing about the method, with a joined
/// value where they take one.
fn is_known_short_api_flag(value: &str) -> bool {
    let switch = value.split_once('=').map_or(value, |(name, _)| name);
    let include = |rest: &str| rest.bytes().all(|byte| byte == b'i');
    switch == "-h"
        || switch.strip_prefix("-i").is_some_and(include)
        || ["-H", "-p", "-q", "-t"]
            .iter()
            .any(|flag| value.len() > flag.len() && value.starts_with(flag))
}

fn is_api_field_argument(value: &str) -> bool {
    ["--input", "--raw-field", "--field"]
        .iter()
        .any(|flag| value == *flag || value.starts_with(&format!("{flag}=")))
        || value == "-F"
        || value.starts_with("-F")
        || value == "-f"
        || value.starts_with("-f")
}
