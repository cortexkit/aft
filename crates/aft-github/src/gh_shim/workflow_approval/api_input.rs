use super::{refuse, RefusalCode, API_VALUES};
use crate::gh_shim::api_rules::contains_placeholder;
use std::ffi::{OsStr, OsString};

const BAD_ENCODING: &str = "gh api write refused: use UTF-8 arguments and valid percent escapes";
const PLACEHOLDER: &str =
    "gh api write refused: use a literal endpoint instead of repository or branch placeholders";
const BAD_ENV_HOST: &str = "gh api write refused: unset GH_HOST or set it to a bare hostname";
const BAD_FLAG_HOST: &str = "gh api request refused: --hostname must be a bare hostname";

pub(super) fn refusal(args: &[OsString], api_args: &[OsString]) -> Option<i32> {
    reason(args, api_args, std::env::var_os("GH_HOST").as_deref())
        .map(|reason| refuse(RefusalCode::WorkflowApprovalRefused, reason))
}

fn reason(
    args: &[OsString],
    api_args: &[OsString],
    env_host: Option<&OsStr>,
) -> Option<&'static str> {
    let result = inspect(&args[..args.len() - api_args.len()], &api_args[1..]);
    if result.invalid_host {
        return Some(BAD_FLAG_HOST);
    }
    if args.len() == api_args.len() && result.is_read() {
        return None;
    }
    if env_host.is_some_and(|host| !host.to_str().is_some_and(bare_hostname)) {
        return Some(BAD_ENV_HOST);
    }
    if args.iter().any(|arg| !arg.to_str().is_some_and(decodable)) {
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

fn bare_hostname(value: &str) -> bool {
    !value.is_empty()
        && value.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && !value.ends_with("..")
}

#[derive(Default)]
struct Shape<'a> {
    method: Option<&'a str>,
    endpoints: usize,
    payload: bool,
    ambiguous: bool,
    invalid_host: bool,
    placeholder: bool,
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
            shape.placeholder |= contains_placeholder(arg);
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
