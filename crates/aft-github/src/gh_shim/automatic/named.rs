//! Which repositories the words of a write name.
//!
//! The shim doesn't know every flag of every `gh` version, so it can't always
//! tell a target from the value of a flag. That may only cost a refusal:
//! wherever a write names a repository with a bot, it counts as aimed there,
//! and only `-R` or `GH_REPO` can show that it goes somewhere else.

use super::super::api_rules::{contains_placeholder, is_graphql_endpoint, with_path_segments};
use super::super::repo_scope::{address, repository_path_key, Address};
use super::*;

/// Commands that take `-R` and `GH_REPO` for the repository they act on.
const REPOSITORY_VERBS: &[&str] = &[
    "cache",
    "discussion",
    "issue",
    "label",
    "pr",
    "release",
    "ruleset",
    "run",
    "secret",
    "variable",
    "workflow",
];
/// Subcommands of `gh repo` whose argument is the repository they change.
const REPOSITORY_ARGUMENT: &[&str] = &["archive", "delete", "edit", "sync", "unarchive"];
/// Commands that act on an account or on this computer.
const OTHER_VERBS: &[&str] = &[
    "alias",
    "auth",
    "codespace",
    "completion",
    "config",
    "extension",
    "gist",
    "gpg-key",
    "help",
    "org",
    "project",
    "search",
    "ssh-key",
    "status",
    "version",
];
/// First path parts of API endpoints that act on no repository.
const OTHER_ENDPOINTS: &[&str] = &[
    "user",
    "users",
    "gists",
    "orgs",
    "notifications",
    "enterprises",
    "markdown",
];
/// Flags without a value. Behind any other flag, `-R` may be that flag's value.
///
/// A short flag is only here if it takes no value in any command.
const SWITCHES: &[&str] = &[
    "--admin",
    "--all",
    "--approve",
    "--auto",
    "--clobber",
    "--debug",
    "--delete-branch",
    "--delete-last",
    "--disable-auto",
    "--draft",
    "--edit-last",
    "--failed",
    "--fill",
    "--fill-first",
    "--fill-verbose",
    "--force",
    "--generate-notes",
    "--latest",
    "--merge",
    "--prerelease",
    "--rebase",
    "--request-changes",
    "--squash",
    "--undo",
    "--verify-tag",
    "--web",
    "--yes",
    "-w",
    "-y",
];
const API_VALUE_FLAGS: &[&str] = &[
    "--cache",
    "--field",
    "--header",
    "--hostname",
    "--input",
    "--jq",
    "--method",
    "--preview",
    "--raw-field",
    "--template",
    "-F",
    "-H",
    "-X",
    "-f",
    "-p",
    "-q",
    "-t",
];
const API_SWITCHES: &[&str] = &[
    "--allow-escape-sequences",
    "--include",
    "--paginate",
    "--silent",
    "--slurp",
    "--verbose",
    "-i",
];
/// Only the beginning of a longer argument is looked at for an address.
const LONGEST_ADDRESS: usize = 2_048;
/// So many short flags can share one dash before the value of the last one.
const MOST_JOINED_FLAGS: usize = 16;

/// The first repository with a bot that the command or `GH_REPO` names.
pub(super) fn bot(args: &[OsString], bots: &known::Bots) -> Option<String> {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let head = head(&words);
    let known = |repository: String| bots.has(&repository).then_some(repository);
    let found = words
        .iter()
        .flat_map(|word| spellings(word))
        .find_map(|word| repository_in(word).and_then(known));
    if found.is_some() {
        return found;
    }
    let found = match head {
        Some(("api", _)) => words
            .iter()
            .find_map(|word| in_api_word(word, bots))
            .or_else(|| in_filled_endpoint(&words, bots))
            .or_else(|| {
                // The text of a GraphQL call can name a repository anywhere.
                words
                    .iter()
                    .any(|word| is_graphql_endpoint(api_path(word)))
                    .then(|| words.iter().find_map(|word| bot_in_text(word, bots)))
                    .flatten()
            }),
        // Without an owner, `gh repo` means the person's own account, and
        // whether that is the owner here isn't known.
        Some(("repo", rest)) if !matches!(rest.first(), Some(&("create" | "fork" | "rename"))) => {
            rest.iter()
                .skip(1)
                .find_map(|word| without_owner(word, bots))
        }
        Some(("project" | "secret" | "variable", rest)) => repository_values(rest)
            .into_iter()
            .flat_map(|value| value.split(','))
            .find_map(|name| without_owner(name, bots)),
        _ => None,
    };
    if found.is_some() || acts_on_no_repository(&words) {
        return found;
    }
    let overridden = explicit(&words).is_some_and(|(value, sure)| sure && !value.is_empty());
    match gh_repo().filter(|_| !overridden).map(|value| read(&value)) {
        Some(Named::Repository(repository)) => known(repository),
        _ => None,
    }
}

/// The bot's repository with this name, whoever owns it.
fn without_owner(name: &str, bots: &known::Bots) -> Option<String> {
    let name = name.trim().trim_end_matches(".git").to_ascii_lowercase();
    bots.names()
        .find(|known| known.split_once('/').is_some_and(|(_, own)| own == name))
        .map(str::to_string)
}

/// The values of the flags that name repositories.
fn repository_values<'a>(words: &[&'a str]) -> Vec<&'a str> {
    let flags = ["--repos", "--repo", "-R", "-r"];
    let mut values = Vec::new();
    for (index, word) in words.iter().enumerate() {
        if flags.contains(word) {
            values.extend(words.get(index + 1));
        } else if let Some(value) = flags.iter().find_map(|flag| word.strip_prefix(flag)) {
            values.push(value.strip_prefix('=').unwrap_or(value));
        }
    }
    values
}

/// What `-R` or `GH_REPO` says about a write that names no known bot.
pub(super) enum Elsewhere {
    /// It goes to a repository without a bot, wherever the command runs.
    Yes,
    /// Nothing takes it out of the checkout it runs in.
    No,
    /// They name a repository that can't be read, or possibly this one.
    Unreadable(Option<String>),
}

pub(super) fn elsewhere(args: &[OsString], bots: &known::Bots) -> Elsewhere {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let Some((verb, _)) = head(&words) else {
        return Elsewhere::Unreadable(None);
    };
    let verdict = |value: &str| match read(value) {
        Named::Repository(_) => Elsewhere::Yes,
        Named::OtherHost(Some(like)) if bots.has(&like) => Elsewhere::Unreadable(Some(like)),
        Named::OtherHost(_) => Elsewhere::Yes,
        Named::Unreadable => Elsewhere::Unreadable(None),
    };
    let mut without_variable = Elsewhere::No;
    if REPOSITORY_VERBS.contains(&verb) || verb == "repo" {
        if let Some((value, sure)) = explicit(&words) {
            match verdict(value) {
                // `gh` ignores an empty value and then reads `GH_REPO`, too.
                Elsewhere::Unreadable(None) if !sure || value.is_empty() => {
                    without_variable = Elsewhere::Unreadable(None);
                }
                // It may be the value of another flag. Then the variable counts.
                Elsewhere::Yes if !sure => {}
                verdict => return verdict,
            }
        }
    }
    let Some(value) = gh_repo() else {
        return without_variable;
    };
    if REPOSITORY_VERBS.contains(&verb) || verb == "api" {
        return verdict(&value);
    }
    // `gh repo` doesn't read the variable. It can only confirm the repository
    // that the command names itself.
    let confirmed = verb == "repo"
        && matches!(read(&value), Named::Repository(own)
            if words.iter().any(|word| repository_in(word).as_ref() == Some(&own)));
    if confirmed {
        Elsewhere::Yes
    } else {
        Elsewhere::No
    }
}

/// Whether the command can write to a repository without naming it, such as a
/// GraphQL mutation by node id or a `/repositories/<id>` endpoint.
pub(super) fn hides_its_repository(args: &[OsString]) -> bool {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    matches!(head(&words), Some(("api", _))) && !endpoint_shows_its_target(&words)
}

fn endpoint_shows_its_target(words: &[&str]) -> bool {
    let Some(endpoint) = api_endpoint(words) else {
        return false;
    };
    with_path_segments(api_path(endpoint), |segments| match segments {
        ["repos", owner, name, ..] => {
            // `gh` fills placeholders from `GH_REPO` or the checkout. With only
            // one of them, the target is neither that repository nor a named one.
            match (contains_placeholder(owner), contains_placeholder(name)) {
                (true, true) => {
                    matches!(*owner, "{owner}" | ":owner") && matches!(*name, "{repo}" | ":repo")
                }
                (false, false) => repository_path_key(&format!("{owner}/{name}")).is_some(),
                _ => false,
            }
        }
        [first, rest @ ..] => {
            OTHER_ENDPOINTS.contains(first)
                && !rest
                    .iter()
                    .any(|part| part.eq_ignore_ascii_case("repositories"))
        }
        [] => false,
    })
    .unwrap_or(false)
}

/// Whether the command acts on an account or this computer, so that it needs
/// no repository.
pub(super) fn needs_no_repository(args: &[OsString]) -> bool {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    acts_on_no_repository(&words)
}

/// Whether `GH_REPO` decides which repository the command writes to.
pub(super) fn reads_gh_repo(args: &[OsString]) -> bool {
    command_head(args)
        .is_some_and(|(verb, _, _)| verb == "api" || REPOSITORY_VERBS.contains(&verb.as_str()))
}

/// Whether the command acts on the repository of the checkout if nothing names
/// another one. An extension does what it wants.
pub(super) fn takes_the_checkout(args: &[OsString]) -> bool {
    reads_gh_repo(args) || command_head(args).is_some_and(|(verb, _, _)| verb == "repo")
}

/// Whether the checkout has no say in what the command writes to: it needs no
/// repository, or it is an API call whose endpoint names one.
pub(super) fn needs_no_checkout(args: &[OsString]) -> bool {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let named = || {
        matches!(head(&words), Some(("api", _)))
            && endpoint_shows_its_target(&words)
            && api_endpoint(&words).is_some_and(|endpoint| !contains_placeholder(endpoint))
    };
    acts_on_no_repository(&words) || named()
}

pub(super) fn acts_on_no_repository(words: &[&str]) -> bool {
    match head(words) {
        Some(("api", _)) => {
            endpoint_shows_its_target(words)
                && api_endpoint(words).is_some_and(|endpoint| {
                    with_path_segments(api_path(endpoint), |segments| segments[0] != "repos")
                        .unwrap_or(false)
                })
        }
        Some((verb, rest)) => {
            let tuple = format!("{verb} {}", rest.first().unwrap_or(&""));
            if matches!(tuple.as_str(), "project link" | "project unlink") {
                return false;
            }
            OTHER_VERBS.contains(&verb) || ACCOUNT_WRITE_TUPLES.contains(&tuple.as_str())
        }
        None => false,
    }
}

/// The command word and what follows it, without flags in front of it.
pub(super) fn head<'a, 'b>(words: &'b [&'a str]) -> Option<(&'a str, &'b [&'a str])> {
    let owned: Vec<OsString> = words.iter().map(OsString::from).collect();
    let (_, _, index) = command_head(&owned)?;
    Some((words[index], &words[index + 1..]))
}

pub(super) fn gh_repo() -> Option<String> {
    std::env::var_os("GH_REPO")
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(super) enum Named {
    Repository(String),
    /// A repository on a host that isn't github.com by its name.
    OtherHost(Option<String>),
    Unreadable,
}

pub(super) fn read(value: &str) -> Named {
    match address(value) {
        Address::GitHub(path) | Address::Path(path) => {
            repository_path_key(path).map_or(Named::Unreadable, Named::Repository)
        }
        Address::OtherHost(path) if path.trim_matches('/').is_empty() => Named::Unreadable,
        Address::OtherHost(path) => Named::OtherHost(last_two(path)),
    }
}

/// The repository that the last two parts of a path would name.
pub(super) fn last_two(path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    let start = path
        .rmatch_indices('/')
        .nth(1)
        .map_or(0, |(index, _)| index + 1);
    repository_path_key(&path[start..])
}

/// The value of the last `-R` or `--repo`, and whether it surely is that flag
/// and not the value of another one. The last one counts even if it is empty.
pub(super) fn explicit<'a>(words: &[&'a str]) -> Option<(&'a str, bool)> {
    let mut found = None;
    let mut index = 0;
    while index < words.len() && words[index] != "--" {
        let sure = !may_be_a_value(words, index);
        let word = words[index];
        if matches!(word, "-R" | "--repo") {
            found = Some((words.get(index + 1).copied().unwrap_or(""), sure));
            index += 1;
        } else if matches!(word, "-R=" | "--repo=") {
            found = Some(("", sure));
        } else if let Some(value) = attached_repo_value(word) {
            found = Some((value, sure));
        } else if let Some(value) = word.strip_prefix("-R").filter(|_| sure) {
            // Behind another flag it is rather a text such as `-Really?`.
            found = Some((value, sure));
        }
        index += 1;
    }
    found
}

/// Whether the flag in front of this word may take it for its value. A single
/// `-` stands for standard input and is a value itself. `--comment` takes one
/// except in `gh pr review`.
pub(super) fn may_be_a_value(words: &[&str], index: usize) -> bool {
    index.checked_sub(1).is_some_and(|before| {
        let before = words[before];
        before.starts_with('-')
            && before != "-"
            && !before.contains('=')
            && !SWITCHES.contains(&before)
            && !(before == "--comment" && words.contains(&"review"))
    })
}

/// The repository that the command itself surely acts on, wherever it runs: by
/// the link to its thread, by its API endpoint, or as the argument of `gh repo`.
pub(super) fn own_target(args: &[OsString]) -> Option<String> {
    let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let (verb, rest) = head(&words)?;
    match verb {
        "api" => {
            let endpoint = api_path(api_endpoint(&words)?);
            with_path_segments(endpoint, |segments| match segments {
                ["repos", owner, name, ..] => repository_path_key(&format!("{owner}/{name}")),
                _ => None,
            })?
        }
        "repo" if REPOSITORY_ARGUMENT.contains(rest.first()?) => {
            repository_in(first_argument(rest)?)
        }
        "discussion" | "issue" | "pr" => {
            let link = first_argument(rest)?;
            let Address::GitHub(path) = address(link) else {
                return None;
            };
            let kind = path.trim_matches('/').split('/').nth(2)?;
            matches!(kind, "discussions" | "issues" | "pull").then(|| repository_in(link))?
        }
        _ => None,
    }
}

/// The first argument behind the subcommand that can't be a flag's value.
pub(super) fn first_argument<'a>(rest: &[&'a str]) -> Option<&'a str> {
    (1..rest.len())
        .find(|&index| !rest[index].starts_with('-') && !may_be_a_value(rest, index))
        .map(|index| rest[index])
}

/// Every part of an argument that can be a value of its own: the argument, what
/// follows `=`, what is joined to a short flag, and the entries of a list.
fn spellings(word: &str) -> Vec<&str> {
    let mut parts = vec![word];
    if let Some((_, value)) = word.split_once('=') {
        parts.push(value);
    }
    if word.starts_with('-') && !word.starts_with("--") {
        let values = word.char_indices().skip(2).take(MOST_JOINED_FLAGS);
        parts.extend(values.map(|(index, _)| &word[index..]));
    }
    parts.into_iter().flat_map(|part| part.split(',')).collect()
}

/// The repository at the start of an `owner/name` or a github.com address.
fn repository_in(word: &str) -> Option<String> {
    let word = beginning(word.trim());
    if word.contains(char::is_whitespace) {
        return None;
    }
    let path = match address(word) {
        Address::GitHub(path) => path.trim_start_matches('/'),
        // A path on this computer names no repository.
        Address::Path(path) if !path.starts_with(['/', '.', '~']) => path,
        Address::OtherHost(_) if !word.contains([':', '@']) => word,
        Address::Path(_) | Address::OtherHost(_) => return None,
    };
    let path = path.split(['?', '#', '@', ':']).next().unwrap_or(path);
    let path = aft_base::percent_decode::percent_decode(path)?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    repository_path_key(&format!("{}/{}", parts.next()?, parts.next()?))
}

/// The part of an argument that can hold an address, cut before an escape that
/// would be broken.
fn beginning(word: &str) -> &str {
    if word.len() <= LONGEST_ADDRESS {
        return word;
    }
    let end = (0..=LONGEST_ADDRESS)
        .rev()
        .find(|&end| word.is_char_boundary(end));
    let word = &word[..end.unwrap_or(0)];
    match word.rfind('%') {
        Some(escape) if word.len() - escape < 3 => &word[..escape],
        _ => word,
    }
}

/// A bot's repository anywhere in an API path, such as
/// `/orgs/<org>/teams/<team>/repos/<owner>/<name>`.
fn in_api_word(word: &str, bots: &known::Bots) -> Option<String> {
    let value = word.split_once('=').map_or(word, |(_, value)| value);
    [word, value].into_iter().find_map(|word| {
        let word = beginning(word);
        if word.contains(char::is_whitespace) {
            return None;
        }
        with_path_segments(api_path(word), |segments| {
            segments
                .windows(2)
                .filter_map(|pair| repository_path_key(&pair.join("/")))
                .find(|repository| bots.has(repository))
        })
        .flatten()
    })
}

/// The bot's repository that `gh` makes of an endpoint such as
/// `repos/{owner}/name`, whose placeholders it fills from `GH_REPO`.
fn in_filled_endpoint(words: &[&str], bots: &known::Bots) -> Option<String> {
    let Named::Repository(repository) = read(&gh_repo()?) else {
        return None;
    };
    let (owner, name) = repository.split_once('/')?;
    let endpoint = api_endpoint(words)?
        .replace("{owner}", owner)
        .replace(":owner", owner)
        .replace("{repo}", name)
        .replace(":repo", name);
    in_api_word(&endpoint, bots)
}

/// Whether a text names a repository with a bot.
pub(super) fn in_text(text: &str, bots: &known::Bots) -> bool {
    bot_in_text(text, bots).is_some()
}

fn bot_in_text(text: &str, bots: &known::Bots) -> Option<String> {
    let text = text.to_ascii_lowercase();
    let continues =
        |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'-');
    bots.names()
        .find(|name| {
            text.match_indices(name).any(|(start, _)| {
                let bytes = text.as_bytes();
                !continues(start.checked_sub(1).and_then(|index| bytes.get(index)))
                    && !continues(bytes.get(start + name.len()))
            })
        })
        .map(str::to_string)
}

/// The path of an API endpoint that is given as a full address.
pub(super) fn api_path(endpoint: &str) -> &str {
    match endpoint.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => endpoint,
    }
}

/// The endpoint of a `gh api` call, or `None` when a flag in front of it isn't
/// known: its value would look like the endpoint.
pub(super) fn api_endpoint<'a>(words: &[&'a str]) -> Option<&'a str> {
    let (_, rest) = head(words)?;
    let mut rest = rest.iter();
    while let Some(word) = rest.next() {
        if !word.starts_with('-') {
            return Some(word);
        }
        if API_VALUE_FLAGS.contains(word) {
            rest.next()?;
            continue;
        }
        let known = API_SWITCHES.contains(word)
            || API_VALUE_FLAGS.iter().any(|flag| {
                word.strip_prefix(flag)
                    .is_some_and(|value| !flag.starts_with("--") || value.starts_with('='))
            });
        if !known {
            return None;
        }
    }
    None
}
