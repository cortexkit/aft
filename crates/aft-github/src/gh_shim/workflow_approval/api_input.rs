use super::{
    refuse, repo_route, starts_with_ignore_ascii_case, with_path_segments, RefusalCode, API_VALUES,
};
use crate::gh_shim::api_rules::contains_placeholder;
use crate::gh_shim::native_guard::bare_hostname;
use std::ffi::OsString;

const BAD_ENCODING: &str = "gh api write refused: use UTF-8 arguments and valid percent escapes";
const PLACEHOLDER: &str =
    "gh api write refused: use a literal endpoint instead of repository or branch placeholders";
const BAD_FLAG_HOST: &str = "gh api request refused: --hostname must be a bare hostname";
const RUNNER_POLICY: &str = "Actions runner and policy changes are not available through the shim; ask the operator to manage them outside the shim";

pub(super) fn refusal(args: &[OsString], api_args: &[OsString]) -> Option<i32> {
    reason(args, api_args).map(|reason| refuse(RefusalCode::WorkflowApprovalRefused, reason))
}

fn reason(args: &[OsString], api_args: &[OsString]) -> Option<&'static str> {
    let result = inspect(&args[..args.len() - api_args.len()], &api_args[1..]);
    if result.invalid_host {
        return Some(BAD_FLAG_HOST);
    }
    if args.len() == api_args.len() && result.is_read() {
        return None;
    }
    if result.runner_policy {
        return Some(RUNNER_POLICY);
    }
    if result.invalid_endpoint_encoding || args.iter().any(|arg| arg.to_str().is_none()) {
        return Some(BAD_ENCODING);
    }
    if result.placeholder {
        return Some(PLACEHOLDER);
    }
    None
}

fn decodable(value: &str) -> bool {
    value.bytes().enumerate().all(|(index, byte)| {
        byte != b'%'
            || value
                .as_bytes()
                .get(index + 1..index + 3)
                .is_some_and(|escape| escape.iter().all(u8::is_ascii_hexdigit))
    }) && aft_base::percent_decode::percent_decode(value).is_some()
}

fn is_runner_policy(endpoint: &str) -> bool {
    with_path_segments(endpoint, |segments| {
        segments.windows(2).enumerate().any(|(i, part)| {
            let prefix = &segments[..i];
            let kind = part[1];
            part[0].eq_ignore_ascii_case("actions")
                && (repo_route(prefix).is_some()
                    || matches!(prefix, [.., scope, _]
                        if scope.eq_ignore_ascii_case("orgs")
                            || scope.eq_ignore_ascii_case("organizations")
                            || scope.eq_ignore_ascii_case("enterprises")))
                // Cache administration uses `cache`; deleting cached entries uses `caches`.
                && (kind.eq_ignore_ascii_case("cache")
                    || ["permissions", "runners", "runner-groups", "hosted-runners", "oidc", "settings"]
                        .into_iter()
                        .any(|prefix| starts_with_ignore_ascii_case(kind, prefix)))
        })
    }).unwrap_or(false)
}

#[derive(Default)]
struct Shape<'a> {
    method: Option<&'a str>,
    endpoints: usize,
    payload: bool,
    ambiguous: bool,
    invalid_host: bool,
    invalid_endpoint_encoding: bool,
    placeholder: bool,
    runner_policy: bool,
}

impl Shape<'_> {
    fn is_read(&self) -> bool {
        !self.ambiguous
            && !self.payload
            && self.endpoints == 1
            && match self.method {
                Some(method) => {
                    method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD")
                }
                None => true,
            }
    }
}

fn inspect<'a>(leading: &'a [OsString], rest: &'a [OsString]) -> Shape<'a> {
    let mut shape = Shape::default();
    let mut options = true;
    let mut args = leading.iter().chain(rest).map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        let Some(arg) = arg else {
            shape.ambiguous = true;
            continue;
        };
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with("--") {
            let (flag, attached) = arg
                .split_once('=')
                .map_or((arg, None), |(key, value)| (key, Some(value)));
            if flag == "--hostname" || API_VALUES.iter().any(|&(long, _)| long == flag) {
                let value = attached.or_else(|| args.next().flatten());
                read_option(&mut shape, flag, value);
            } else if !matches!(
                flag,
                "--include" | "--paginate" | "--silent" | "--slurp" | "--verbose" | "--help"
            ) {
                shape.ambiguous = true;
            }
        } else if options && arg.starts_with('-') && arg.len() > 1 {
            // pflag accepts clustered shorthands, such as -iXPOST.
            for (index, short) in arg[1..].char_indices() {
                if let Some(&(long, _)) = API_VALUES.iter().find(|&&(_, name)| {
                    name.as_bytes()
                        .get(1)
                        .is_some_and(|byte| char::from(*byte) == short)
                }) {
                    let rest = &arg[index + 1 + short.len_utf8()..];
                    let value = if rest.is_empty() {
                        args.next().flatten()
                    } else {
                        Some(rest.strip_prefix('=').unwrap_or(rest))
                    };
                    read_option(&mut shape, long, value);
                    break;
                }
                if short != 'i' {
                    shape.ambiguous = true;
                }
            }
        } else {
            shape.endpoints += 1;
            // The endpoint supplies encoded URL text. gh treats fields as data:
            // it serializes them into the body or URL-encodes them into the query.
            shape.invalid_endpoint_encoding |= !decodable(arg);
            shape.placeholder |= contains_placeholder(arg);
            shape.runner_policy |= is_runner_policy(arg);
        }
    }
    shape
}

fn read_option<'a>(shape: &mut Shape<'a>, flag: &str, value: Option<&'a str>) {
    shape.ambiguous |= value.is_none();
    match flag {
        "--hostname" => shape.invalid_host |= !value.is_some_and(bare_hostname),
        "--method" => shape.method = value,
        "--field" | "--raw-field" | "--input" => shape.payload = true,
        _ => {}
    }
}
