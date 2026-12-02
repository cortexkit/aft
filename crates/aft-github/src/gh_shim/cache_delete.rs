use super::*;

pub(super) const TUPLE: &str = "cache delete";
const VERSION: u64 = 32;
const ALLOWED_FLAGS: &str = "use gh cache delete <cache-id|key> or --all/-a, optionally with --ref/-r, --succeed-on-no-caches and -R OWNER/REPO; no other flags are supported";
const NEEDS_REPO: &str = "cache commands require a github.com repository; use -R OWNER/REPO or run from a checkout with a github.com origin";
const NEEDS_MANIFEST: &str = "cache delete requires a valid signed routing manifest";

fn declared(manifest: &Manifest, platform: &str) -> bool {
    manifest.manifest_version >= VERSION
        && manifest.tier_for_tuple(TUPLE, platform) == Some(Tier::Admin)
}

pub(super) fn classify(args: &[OsString], manifest: &Manifest, platform: &str) -> Classification {
    if declared(manifest, platform) && Invocation::parse(args).is_some() {
        Classification::Admin {
            tuple: TUPLE.into(),
        }
    } else {
        Classification::Unclassified
    }
}

pub(super) fn dispatch(
    args: &[OsString],
    paths: &StatePaths,
    guard: &manifest_guard::ManifestGuard<'_>,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> Option<i32> {
    (invocation_verb(args).as_deref() == Some(TUPLE))
        .then(|| dispatch_delete(args, paths, guard.initial(), delegate))
}

fn dispatch_delete(
    args: &[OsString],
    paths: &StatePaths,
    resolution: &ManifestResolution,
    delegate: impl FnOnce(&[OsString]) -> i32,
) -> i32 {
    let ManifestResolution::Active(manifest) = resolution else {
        return refuse(RefusalCode::ManifestUnavailable, NEEDS_MANIFEST);
    };
    if !declared(manifest, current_platform()) {
        return refuse(
            RefusalCode::Unclassified,
            &unclassified_refusal_text(args, manifest.manifest_version),
        );
    }
    let Some(invocation) = Invocation::parse(args) else {
        return refuse(RefusalCode::UnsupportedFlag, ALLOWED_FLAGS);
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
    if !operator_bypass_requested() {
        return refuse(RefusalCode::AdminTier, &admin_tier_refusal_text(TUPLE));
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let explicit = invocation
        .repo
        .map(|repo| repo.strip_prefix("github.com/").unwrap_or(repo));
    let Some(repository) = repo_scope::explicit_or_current_repository(explicit, &cwd) else {
        return refuse(RefusalCode::UnboundTarget, NEEDS_REPO);
    };
    dispatch_audited_bypass(
        &invocation.argv(&repository),
        TUPLE,
        Some(&repository),
        &manifest.detectors,
        paths,
        unix_seconds(),
        delegate,
    )
}

#[derive(Default)]
struct Invocation<'a> {
    repo: Option<&'a str>,
    forwarded: Vec<&'a OsString>,
}

impl<'a> Invocation<'a> {
    fn parse(args: &'a [OsString]) -> Option<Self> {
        let (_, subcommand, cache_index) = command_head(args)?;
        if args[cache_index] != "cache" || subcommand.as_deref() != Some("delete") {
            return None;
        }
        let mut parsed = Self::default();
        let mut args = args.iter().enumerate();
        // Only the repository flag is allowed before the command words are complete.
        let mut before_delete = true;
        let (mut identifier, mut all, mut succeed_on_empty) = (false, false, false);
        while let Some((index, raw)) = args.next() {
            if index == cache_index {
                continue;
            }
            let arg = raw.to_str()?;
            match (before_delete, arg) {
                (true, "delete") if index > cache_index => {
                    before_delete = false;
                    continue;
                }
                (false, "--all" | "-a") if !all => all = true,
                (false, "--succeed-on-no-caches") if !succeed_on_empty => {
                    succeed_on_empty = true;
                }
                (false, arg) if !arg.starts_with('-') => {
                    if identifier || arg.is_empty() {
                        return None;
                    }
                    identifier = true;
                }
                _ => {
                    let (flag, inline) = flag_value(arg)?;
                    let is_repo = matches!(flag, "--repo" | "-R");
                    if !(is_repo || !before_delete && matches!(flag, "--ref" | "-r")) {
                        return None;
                    }
                    let (supplied, next) = match inline {
                        Some(value) => (value, None),
                        None => {
                            let (_, next) = args.next()?;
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
                    if is_repo {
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
        if identifier == all || (succeed_on_empty && !all) {
            return None;
        }
        Some(parsed)
    }

    fn argv(&self, repository: &str) -> Vec<OsString> {
        // Pin the host and repository so gh cannot resolve another target from its environment.
        let mut args = vec![
            "cache".into(),
            "delete".into(),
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
#[path = "cache_delete_tests.rs"]
mod tests;
