use super::*;

const VERSION: u64 = 32;
const LIST_FLAGS: &str = "cache list accepts only a repository selector (-R OWNER/REPO), --limit/-L, --key/-k, --ref/-r, --sort/-S, --order/-O and the output flags --json, --jq/-q and --template/-t";
const DELETE_FLAGS: &str = "use gh cache delete <cache-id|key> or --all/-a, optionally with --ref/-r, --succeed-on-no-caches and -R OWNER/REPO; no other flags are supported";
const NEEDS_REPO: &str = "cache commands require a github.com repository; use -R OWNER/REPO or run from a checkout with a github.com origin";
const NEEDS_MANIFEST: &str = "cache list and delete require a valid signed routing manifest";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    List,
    Delete,
}

impl Action {
    fn from_tuple(tuple: &str) -> Option<Self> {
        match tuple {
            "cache list" | "cache ls" => Some(Self::List),
            "cache delete" => Some(Self::Delete),
            _ => None,
        }
    }

    fn tuple(self) -> &'static str {
        match self {
            Self::List => "cache list",
            Self::Delete => "cache delete",
        }
    }

    fn declared(self, manifest: &Manifest, platform: &str) -> bool {
        manifest.manifest_version >= VERSION
            && matches!(
                (self, manifest.tier_for_tuple(self.tuple(), platform)),
                (Self::List, Some(Tier::Mechanical)) | (Self::Delete, Some(Tier::Admin))
            )
    }

    fn flag_refusal(self) -> &'static str {
        match self {
            Self::List => LIST_FLAGS,
            Self::Delete => DELETE_FLAGS,
        }
    }

    fn takes_value(self, flag: &str) -> bool {
        matches!(flag, "--repo" | "-R" | "--ref" | "-r")
            || (self == Self::List
                && matches!(
                    flag,
                    "--limit"
                        | "-L"
                        | "--key"
                        | "-k"
                        | "--sort"
                        | "-S"
                        | "--order"
                        | "-O"
                        | "--json"
                        | "--jq"
                        | "-q"
                        | "--template"
                        | "-t"
                ))
    }
}

pub(super) fn classify(
    tuple: &str,
    args: &[OsString],
    manifest: &Manifest,
    platform: &str,
) -> Option<Classification> {
    let action = Action::from_tuple(tuple)?;
    if !action.declared(manifest, platform) || Invocation::parse(action, args).is_none() {
        return Some(Classification::Unclassified);
    }
    Some(match action {
        Action::List => Classification::Mechanical,
        Action::Delete => Classification::Admin {
            tuple: action.tuple().into(),
        },
    })
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    guard: &manifest_guard::ManifestGuard<'_>,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> Option<i32> {
    let action = Action::from_tuple(&invocation_verb(args)?)?;
    Some(dispatch_action(
        action,
        args,
        paths,
        guard.initial(),
        delegate,
    ))
}

fn dispatch_action(
    action: Action,
    args: &[OsString],
    paths: &StatePaths,
    resolution: &ManifestResolution,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> i32 {
    let ManifestResolution::Active(manifest) = resolution else {
        return refuse(RefusalCode::ManifestUnavailable, NEEDS_MANIFEST);
    };
    if !action.declared(manifest, current_platform()) {
        return refuse(
            RefusalCode::Unclassified,
            &unclassified_refusal_text(args, manifest.manifest_version),
        );
    }
    let Some(invocation) = Invocation::parse(action, args) else {
        return refuse(RefusalCode::UnsupportedFlag, action.flag_refusal());
    };
    if RelayContext::from_process().worker_broker.is_some()
        || crate::environment::non_empty_var(crate::gh_shim_speech::start_view::WORKER_POLICY_ENV)
            .as_deref()
            == Some("1")
    {
        return refuse(
            RefusalCode::WorkerNativeGh,
            native_guard::WORKER_MARKED_REFUSAL,
        );
    }
    if let Err(text) = native_guard::permission_from_process() {
        return refuse(RefusalCode::WorkerNativeGh, &text);
    }
    if action == Action::Delete && !operator_bypass_requested() {
        return refuse(
            RefusalCode::AdminTier,
            &admin_tier_refusal_text(action.tuple()),
        );
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let explicit = invocation
        .repo
        .map(|repo| repo.strip_prefix("github.com/").unwrap_or(repo));
    let Some(repository) = repo_scope::explicit_or_current_repository(explicit, &cwd) else {
        return refuse(RefusalCode::UnboundTarget, NEEDS_REPO);
    };
    let forwarded = invocation.argv(action, &repository);
    match action {
        Action::List => delegate(&forwarded),
        Action::Delete => dispatch_audited_bypass(
            &forwarded,
            action.tuple(),
            Some(&repository),
            &manifest.detectors,
            paths,
            unix_seconds(),
            delegate,
        ),
    }
}

#[derive(Default)]
struct Invocation<'a> {
    repo: Option<&'a str>,
    forwarded: Vec<&'a OsString>,
}

impl<'a> Invocation<'a> {
    fn parse(action: Action, args: &'a [OsString]) -> Option<Self> {
        let [cache, subcommand, rest @ ..] = args else {
            return None;
        };
        if cache != "cache"
            || !match action {
                Action::List => matches!(subcommand.to_str()?, "list" | "ls"),
                Action::Delete => subcommand == "delete",
            }
        {
            return None;
        }
        let mut parsed = Self::default();
        let mut args = rest.iter();
        let (mut identifier, mut all, mut succeed_on_empty) = (false, false, false);
        while let Some(raw) = args.next() {
            let arg = raw.to_str()?;
            match arg {
                "--all" | "-a" if action == Action::Delete && !all => all = true,
                "--succeed-on-no-caches" if action == Action::Delete && !succeed_on_empty => {
                    succeed_on_empty = true;
                }
                arg if !arg.starts_with('-') => {
                    if action != Action::Delete || identifier || arg.is_empty() {
                        return None;
                    }
                    identifier = true;
                }
                _ => {
                    let (flag, inline) = flag_value(arg)?;
                    if !action.takes_value(flag) {
                        return None;
                    }
                    let (supplied, next) = match inline {
                        Some(value) => (value, None),
                        None => {
                            let next = args.next()?;
                            let value = next.to_str()?;
                            // Do not swallow a second flag as a missing value.
                            if value.starts_with('-') {
                                return None;
                            }
                            (value, Some(next))
                        }
                    };
                    if supplied.is_empty() {
                        return None;
                    }
                    if matches!(flag, "--repo" | "-R") {
                        if parsed.repo.replace(supplied).is_some() {
                            return None;
                        }
                    } else {
                        parsed.forwarded.push(raw);
                        parsed.forwarded.extend(next);
                    }
                    continue;
                }
            }
            parsed.forwarded.push(raw);
        }
        if action == Action::Delete && (identifier == all || (succeed_on_empty && !all)) {
            return None;
        }
        Some(parsed)
    }

    fn argv(&self, action: Action, repository: &str) -> Vec<OsString> {
        // Pin the host and repository so gh cannot resolve another target from its environment.
        let mut args = vec![
            "cache".into(),
            match action {
                Action::List => "list".into(),
                Action::Delete => "delete".into(),
            },
            "--repo".into(),
            format!("github.com/{repository}").into(),
        ];
        args.extend(self.forwarded.iter().map(|arg| (*arg).clone()));
        args
    }
}

fn flag_value(arg: &str) -> Option<(&str, Option<&str>)> {
    if arg.starts_with("--") {
        return Some(
            arg.split_once('=')
                .map_or((arg, None), |(flag, value)| (flag, Some(value))),
        );
    }
    let flag = arg.get(..2)?;
    let tail = &arg[2..];
    Some((
        flag,
        (!tail.is_empty()).then(|| tail.strip_prefix('=').unwrap_or(tail)),
    ))
}

#[cfg(test)]
#[path = "cache_rows_tests.rs"]
mod tests;
