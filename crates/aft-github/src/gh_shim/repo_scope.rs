use super::{gh_repo_env, OsString, Path, TargetRepository};

/// Where a repository address points, read as upstream `gh` reads it.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Address<'a> {
    /// The path behind a spelling of github.com.
    GitHub(&'a str),
    /// The path on any other host. That host can still be github.com under a
    /// name from the user's SSH configuration.
    OtherHost(&'a str),
    /// No host is named.
    Path(&'a str),
}

pub(super) fn address(value: &str) -> Address<'_> {
    let value = value.trim();
    let (authority, path) = if let Some((scheme, rest)) = value.split_once("://") {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let known = ["https", "http", "ssh", "git", "git+ssh", "git+https"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known));
        if !known {
            return Address::OtherHost(path);
        }
        (authority, path)
    } else if let Some((host, path)) = value
        .split_once(':')
        .filter(|(host, _)| !host.contains('/'))
    {
        (host, path)
    } else {
        // `HOST/OWNER/REPO`, as `--repo` and `GH_REPO` accept it.
        return match value.split_once('/') {
            Some((host, path)) if is_github(host) => Address::GitHub(path),
            Some((_, path))
                if path.trim_matches('/').split('/').count() == 2 && !value.starts_with('/') =>
            {
                Address::OtherHost(path)
            }
            _ => Address::Path(value),
        };
    };
    if is_github(authority) {
        Address::GitHub(path)
    } else {
        Address::OtherHost(path)
    }
}

/// Upstream ignores the user, the port and letter case, and takes every host
/// below github.com for github.com, as the one for SSH through port 443.
fn is_github(authority: &str) -> bool {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = match host.split_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        Some(_) => return false,
        None => host,
    };
    let host = host.trim_end_matches('.');
    let host = host.to_ascii_lowercase();
    host == "github.com" || host.ends_with(".github.com")
}

/// Canonical `owner/name` of a github.com repository, or `None` for another
/// host or anything that is no repository.
pub(super) fn canonical_repository_key(value: &str) -> Option<String> {
    match address(value) {
        Address::GitHub(path) | Address::Path(path) => repository_path_key(path),
        // Only a repository on github.com can have a bot, so the same name on
        // another host must not count as that repository.
        Address::OtherHost(_) => None,
    }
}

/// Canonical `owner/name` of a path that consists of just these two parts.
pub(super) fn repository_path_key(path: &str) -> Option<String> {
    let path = path
        .trim_matches('/')
        .trim_end_matches(".git")
        .trim_matches('/');
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repository = parts.next()?;
    (valid_repository_component(owner)
        && valid_repository_component(repository)
        && parts.next().is_none())
    .then(|| {
        format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repository.to_ascii_lowercase()
        )
    })
}

pub(super) fn valid_repository_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(super) fn explicit_or_current_repository(explicit: Option<&str>, cwd: &Path) -> Option<String> {
    if let Some(repo) = explicit {
        let (owner, name) = repo.split_once('/')?;
        return (valid_repository_component(owner) && valid_repository_component(name))
            .then(|| repo.to_ascii_lowercase());
    }
    TargetRepository {
        gh_repo: gh_repo_env(),
        ..TargetRepository::default()
    }
    .repository_key(cwd)
}

pub(super) fn valid_environment(name: &str) -> bool {
    // Keep the encoded name in one URL segment, with no `{}` placeholders.
    !name.trim().is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '%', '?', '#', '{', '}'])
        && !name.chars().any(char::is_control)
}

#[cfg(unix)]
pub(super) fn redirected_stdin() -> bool {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // fstat inspects stdin without reading bytes or moving the file offset.
    if unsafe { libc::fstat(libc::STDIN_FILENO, metadata.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: successful fstat initialized the result.
    matches!(
        unsafe { metadata.assume_init() }.st_mode & libc::S_IFMT,
        libc::S_IFIFO | libc::S_IFREG
    )
}

#[cfg(windows)]
pub(super) fn redirected_stdin() -> bool {
    use std::io::IsTerminal as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK, FILE_TYPE_PIPE};

    let stdin = std::io::stdin();
    // SAFETY: the call reads no memory, and an invalid handle only makes it
    // answer FILE_TYPE_UNKNOWN.
    let kind = unsafe { GetFileType(stdin.as_raw_handle()) };
    // The terminal of Git Bash is a pipe too, and `is_terminal` recognises it.
    matches!(kind, FILE_TYPE_DISK | FILE_TYPE_PIPE) && !stdin.is_terminal()
}

#[cfg(not(any(unix, windows)))]
pub(super) fn redirected_stdin() -> bool {
    false
}

/// The value of the last `--repo` or `-R`, which is the one `gh` uses.
pub(super) fn explicit_repo(args: &[OsString]) -> Option<String> {
    let mut args = args.iter();
    let mut last = None;
    while let Some(arg) = args.next() {
        let value = arg.to_str()?;
        if value == "--repo" || value == "-R" {
            last = Some(args.next()?.to_str()?.to_string());
        } else if let Some(repository) = attached_repo_value(value) {
            last = Some(repository.to_string());
        }
    }
    last
}

/// The value of `--repo=<r>`, or of the shorthand spelling upstream `gh`
/// also accepts, `-R=<r>`. The glued `-R<r>` form is not read: a comment body
/// such as `-Really?` would otherwise be taken for a repository.
pub(super) fn attached_repo_value(value: &str) -> Option<&str> {
    value
        .strip_prefix("--repo=")
        .or_else(|| value.strip_prefix("-R="))
        .filter(|repository| !repository.is_empty())
}
