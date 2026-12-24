//! A write that names its repository by a former name.
//!
//! No bot is listed under such a name, and Service Connections refuses GitHub's
//! redirect from it. So a repository without a bot is looked up by its name of
//! today ([`former_names`]). If that one has a bot, today's name replaces the
//! former one wherever the command carries it.

use std::ops::Range;

use super::super::api_rules::{contains_placeholder, is_graphql_endpoint, with_path_segments};
use super::super::former_names::{self, Today};
use super::super::repo_scope::{address, repository_path_key, Address};
use super::named::{self, Named};
use super::*;

/// The command with today's name.
pub(in crate::gh_shim) struct Rewritten {
    pub(super) args: Vec<OsString>,
    _variable: Option<RepoVariable>,
}

/// `GH_REPO` with another value until this is dropped. It names the repository
/// for the shim and for the real `gh` where the arguments don't.
struct RepoVariable(Option<OsString>);

impl RepoVariable {
    fn set(repository: &str) -> Self {
        let before = std::env::var_os("GH_REPO");
        std::env::set_var("GH_REPO", repository);
        Self(before)
    }
}

impl Drop for RepoVariable {
    fn drop(&mut self) {
        match self.0.take() {
            Some(before) => std::env::set_var("GH_REPO", before),
            None => std::env::remove_var("GH_REPO"),
        }
    }
}

/// A repository that a write goes to.
pub(super) struct Target {
    repository: String,
    /// The arguments name it, and not only `GH_REPO` or the checkout.
    spelled: bool,
}

impl Target {
    pub(super) fn has_a_bot(&self, bots: &known::Bots) -> bool {
        bots.has(&self.repository)
    }
}

/// Look the targets up. `None` when none of them has a bot today either.
pub(super) fn decide(
    args: &[OsString],
    targets: &[Target],
    bots: &known::Bots,
    root: &Path,
) -> Option<Decision> {
    for Target {
        repository,
        spelled,
    } in targets
    {
        if bots.has(repository) {
            return None;
        }
        let today = match former_names::today(root, repository, bots) {
            Today::Name(today) => today,
            // GitHub will answer the write in the same way.
            Today::NotFound => continue,
            Today::Unknown => {
                let command = write_command(args);
                let text = live_owners::former_name_unread(&command, repository);
                return Some(Decision::Refused(text));
            }
        };
        if today == *repository {
            continue;
        }
        let unread = match Decision::by(bots, &today) {
            Decision::Plain => continue,
            Decision::Governed { unread } => unread,
            decision => return Some(decision),
        };
        let renamed = rewrite(args, repository, &today);
        if *spelled && renamed == args {
            // The command spells the name in a way that `rewrite` can't replace.
            let text = live_owners::target_unread(&write_command(args), Some(&today));
            return Some(Decision::Refused(text));
        }
        let variable = named::gh_repo().and_then(|value| replaced(&value, repository, &today));
        return Some(Decision::Renamed {
            command: Rewritten {
                args: renamed,
                _variable: (!spelled || variable.is_some()).then(|| RepoVariable::set(&today)),
            },
            unread,
        });
    }
    None
}

/// Every repository that `gh` may write to with this command. More than one only
/// where the shim can't tell a target from the value of another flag.
pub(super) fn targets(args: &[OsString], cwd: &Path, bots: &known::Bots) -> Vec<Target> {
    let owned: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = owned.iter().map(AsRef::as_ref).collect();
    let (mut targets, complete) = in_words(args, &words);
    if complete || leaves_github(&words) || named::acts_on_no_repository(&words) {
        return targets;
    }
    let target = |repository, spelled| Target {
        repository,
        spelled,
    };
    targets.extend(link_behind_a_flag(&words).map(|(_, repository)| target(repository, true)));
    if let Some((value, sure)) = named::explicit(&words) {
        let last = sure && named::takes_the_checkout(args) && !value.is_empty();
        if let Named::Repository(repository) = named::read(value) {
            targets.push(target(repository, true));
        }
        if last {
            return targets;
        }
    }
    if named::reads_gh_repo(args) {
        if let Some(value) = named::gh_repo() {
            if let Named::Repository(repository) = named::read(&value) {
                targets.push(target(repository, false));
            }
            return targets;
        }
    }
    let has_bot = |repository: &str| bots.has(repository);
    if let target::Checkout::Of { gh, .. } = target::checkout(cwd, &has_bot) {
        targets.push(target(gh, false));
    }
    targets
}

/// The repositories that the command itself surely acts on, wherever it runs.
pub(super) fn spelled(args: &[OsString]) -> Vec<Target> {
    let owned: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = owned.iter().map(AsRef::as_ref).collect();
    in_words(args, &words).0
}

/// The repository that the governed path reads from the command.
pub(super) fn governed_targets(args: &[OsString], cwd: &Path) -> Vec<Target> {
    let owned: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = owned.iter().map(AsRef::as_ref).collect();
    let (targets, complete) = in_words(args, &words);
    if complete || leaves_github(&words) || named::acts_on_no_repository(&words) {
        return targets;
    }
    let target = TargetRepository::from_invocation(args);
    let spelled = target.explicit.is_some() || target.url.is_some();
    let repository = target.repository_key(cwd);
    repository
        .map(|repository| Target {
            repository,
            spelled,
        })
        .into_iter()
        .chain(targets)
        .collect()
}

/// What the endpoint, the link, the argument of `gh repo` or a GraphQL call
/// names, and whether nothing else can be the target.
fn in_words(args: &[OsString], words: &[&str]) -> (Vec<Target>, bool) {
    let target = |repository| Target {
        repository,
        spelled: true,
    };
    if is_api(words) {
        let endpoint = named::api_endpoint(words).unwrap_or_default();
        if other_host_of(endpoint, words) {
            return (Vec::new(), true);
        }
        if is_graphql_endpoint(named::api_path(endpoint)) {
            let mut targets: Vec<Target> = Vec::new();
            for mention in mentions(words) {
                if !targets.iter().any(|t| t.repository == mention.repository) {
                    targets.push(target(mention.repository));
                }
            }
            return (targets, false);
        }
        return match in_endpoint(endpoint) {
            Some(repository) => (vec![target(repository)], true),
            None => (Vec::new(), false),
        };
    }
    match named::own_target(args) {
        Some(repository) => (vec![target(repository)], true),
        None => (Vec::new(), false),
    }
}

/// The link in `gh pr merge -m <link>`: the flag may take it for its value, but
/// nothing else in the command can say which thread is meant.
fn link_behind_a_flag(words: &[&str]) -> Option<(usize, String)> {
    const TEXTS: &[&str] = &["-b", "--body", "-F", "--body-file", "-t", "--title"];
    let (verb, rest) = named::head(words)?;
    if !matches!(verb, "discussion" | "issue" | "pr") || named::first_argument(rest).is_some() {
        return None;
    }
    let first = words.len() - rest.len();
    (first + 1..words.len()).find_map(|index| {
        let Address::GitHub(path) = address(words[index]) else {
            return None;
        };
        let mut parts = path.trim_start_matches('/').split('/');
        let repository = format!("{}/{}", parts.next()?, parts.next()?);
        let thread = matches!(parts.next()?, "discussions" | "issues" | "pull");
        (thread && !TEXTS.contains(&words[index - 1]))
            .then(|| Some((index, repository_path_key(&repository)?)))?
    })
}

fn is_api(words: &[&str]) -> bool {
    matches!(named::head(words), Some(("api", _)))
}

/// `GH_HOST` makes `gh` take names without a host for repositories there.
fn leaves_github(words: &[&str]) -> bool {
    let host = std::env::var("GH_HOST").unwrap_or_default();
    let names_github = |word: &&str| word.to_ascii_lowercase().contains("github.com");
    !host.is_empty() && !is_github(&host) && !words.iter().any(names_github)
}

fn other_host_of(endpoint: &str, words: &[&str]) -> bool {
    if endpoint.contains("://") {
        return !matches!(address(endpoint), Address::GitHub(_));
    }
    let mut hosts = words.iter().enumerate().filter_map(|(index, word)| {
        if *word == "--hostname" {
            words.get(index + 1).copied()
        } else {
            word.strip_prefix("--hostname=")
        }
    });
    match hosts.next_back() {
        Some(host) => !is_github(host),
        None => leaves_github(words),
    }
}

fn is_github(host: &str) -> bool {
    matches!(address(&format!("{host}/owner/name")), Address::GitHub(_))
}

/// The repository of an endpoint such as `repos/<owner>/<name>/issues` or
/// `orgs/<org>/teams/<team>/repos/<owner>/<name>`.
fn in_endpoint(endpoint: &str) -> Option<String> {
    with_path_segments(named::api_path(endpoint), |segments| {
        let repos = segments.iter().position(|segment| *segment == "repos")?;
        let (owner, name) = (segments.get(repos + 1)?, segments.get(repos + 2)?);
        (!contains_placeholder(owner) && !contains_placeholder(name))
            .then(|| repository_path_key(&format!("{owner}/{name}")))?
    })?
}

/// The arguments with today's name. Texts such as a comment stay as they are.
fn rewrite(args: &[OsString], former: &str, today: &str) -> Vec<OsString> {
    let owned: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<&str> = owned.iter().map(AsRef::as_ref).collect();
    let mut rewritten = args.to_vec();
    let mut replace = |index: usize, text: Option<String>| {
        if let (Some(text), Some(_)) = (text, args[index].to_str()) {
            rewritten[index] = text.into();
        }
    };
    let position = |wanted: &str| {
        let same = |word: &&str| std::ptr::eq(word.as_ptr(), wanted.as_ptr());
        words.iter().position(same)
    };
    for (index, word) in words.iter().enumerate() {
        if matches!(*word, "-R" | "--repo") {
            if let Some(value) = words.get(index + 1) {
                replace(index + 1, replaced(value, former, today));
            }
            continue;
        }
        let joined = |flag: &str| {
            let value = word.strip_prefix(flag)?;
            Some(format!("{flag}{}", replaced(value, former, today)?))
        };
        let short = || joined("-R").filter(|_| !named::may_be_a_value(&words, index));
        replace(
            index,
            joined("--repo=").or_else(|| joined("-R=")).or_else(short),
        );
    }
    if is_api(&words) {
        if let Some(endpoint) = named::api_endpoint(&words) {
            if let Some(index) = position(endpoint) {
                replace(index, replaced_in_endpoint(endpoint, former, today));
            }
            if is_graphql_endpoint(named::api_path(endpoint)) {
                for (index, text) in replaced_in_graphql(&words, former, today) {
                    replace(index, Some(text));
                }
            }
        }
    } else if named::own_target(args).as_deref() == Some(former) {
        let argument = named::head(&words).and_then(|(_, rest)| named::first_argument(rest));
        if let Some((index, argument)) = argument.and_then(|word| Some((position(word)?, word))) {
            replace(index, replaced(argument, former, today));
        }
    } else if let Some((index, repository)) = link_behind_a_flag(&words) {
        if repository == former {
            replace(index, replaced(words[index], former, today));
        }
    }
    rewritten
}

/// An `owner/name` or an address that starts with it, with today's name.
fn replaced(value: &str, former: &str, today: &str) -> Option<String> {
    let path = match address(value) {
        Address::GitHub(path) | Address::Path(path) => path,
        Address::OtherHost(_) => return None,
    };
    let start = offset(value, path);
    let parts = parts(path);
    let [owner, name, ..] = parts.as_slice() else {
        return None;
    };
    swapped(
        value,
        start + owner.start..start + name.end,
        path.get(owner.start..name.end)?,
        former,
        today,
    )
}

fn replaced_in_endpoint(endpoint: &str, former: &str, today: &str) -> Option<String> {
    let path = named::api_path(endpoint);
    let start = offset(endpoint, path);
    let parts = parts(path);
    let repos = parts
        .iter()
        .position(|part| path[part.clone()] == *"repos")?;
    let (owner, name) = (parts.get(repos + 1)?, parts.get(repos + 2)?);
    swapped(
        endpoint,
        start + owner.start..start + name.end,
        path.get(owner.start..name.end)?,
        former,
        today,
    )
}

fn swapped(
    value: &str,
    range: Range<usize>,
    found: &str,
    former: &str,
    today: &str,
) -> Option<String> {
    let found = aft_base::percent_decode::percent_decode(found)?;
    (repository_path_key(&found).as_deref() == Some(former))
        .then(|| format!("{}{today}{}", &value[..range.start], &value[range.end..]))
}

/// Where a part of a text begins in it.
fn offset(text: &str, part: &str) -> usize {
    part.as_ptr() as usize - text.as_ptr() as usize
}

/// The parts of a path, without a query or an anchor.
fn parts(path: &str) -> Vec<Range<usize>> {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let mut parts = Vec::new();
    let mut start = 0;
    for part in path[..end].split('/') {
        if !part.is_empty() {
            parts.push(start..start + part.len());
        }
        start += part.len() + 1;
    }
    parts
}

/// What a place in a GraphQL call holds of a repository's name.
#[derive(Clone, Copy)]
enum Part {
    Whole,
    Owner,
    Name,
}

impl Part {
    fn of(self, repository: &str) -> &str {
        match (self, repository.split_once('/')) {
            (Self::Owner, Some((owner, _))) => owner,
            (Self::Name, Some((_, name))) => name,
            _ => repository,
        }
    }
}

/// A repository that a GraphQL call names, and the places of its name.
struct Mention {
    repository: String,
    places: Vec<Place>,
}

struct Place {
    /// The argument, and the bytes of the value in it.
    word: usize,
    range: Range<usize>,
    part: Part,
    quoted: bool,
}

/// One named value of a GraphQL call.
struct Value {
    key: String,
    text: String,
    word: usize,
    range: Range<usize>,
    quoted: bool,
}

/// The repositories that the document or its variables name by the usual words
/// for one: `repositoryNameWithOwner`, or `owner` beside `name`.
fn mentions(words: &[&str]) -> Vec<Mention> {
    let mut mentions = Vec::new();
    let mut variables = Vec::new();
    for (word, start) in fields(words) {
        let Some((key, text)) = words[word][start..].split_once('=') else {
            continue;
        };
        let start = start + key.len() + 1;
        if key == "query" {
            for values in objects(text, word, start) {
                mentions.extend(repositories(&values));
            }
        } else {
            let key = key.rsplit('[').next().unwrap_or(key);
            variables.push(Value {
                key: key.trim_end_matches(']').to_ascii_lowercase(),
                text: text.to_string(),
                word,
                range: start..words[word].len(),
                quoted: false,
            });
        }
    }
    mentions.extend(repositories(&variables));
    mentions
}

/// The arguments that hold a field of `gh api`, and where the field begins.
fn fields(words: &[&str]) -> Vec<(usize, usize)> {
    let mut fields = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        let long = ["--field=", "--raw-field="]
            .into_iter()
            .find(|flag| word.starts_with(flag));
        if matches!(word, "-f" | "-F" | "--field" | "--raw-field") {
            index += 1;
            if index < words.len() {
                fields.push((index, 0));
            }
        } else if let Some(flag) = long {
            fields.push((index, flag.len()));
        } else if word.starts_with("-f") || word.starts_with("-F") {
            fields.push((index, if word[2..].starts_with('=') { 3 } else { 2 }));
        }
        index += 1;
    }
    fields
}

/// The strings of each argument list and each object in a document.
fn objects(document: &str, word: usize, start: usize) -> Vec<Vec<Value>> {
    use apollo_parser::cst::{Argument, CstNode, ObjectField, Value as Written};

    let parsed = apollo_parser::Parser::new(document).parse();
    let tree = parsed.document();
    let string = |node| {
        let (name, value) = match ObjectField::cast(Clone::clone(&node)) {
            Some(field) => (field.name(), field.value()),
            None => {
                let argument = Argument::cast(node)?;
                (argument.name(), argument.value())
            }
        };
        let Some(Written::StringValue(value)) = value else {
            return None;
        };
        let range = value.syntax().text_range();
        Some(Value {
            key: name?.text().to_ascii_lowercase(),
            range: start + usize::from(range.start())..start + usize::from(range.end()),
            text: String::from(value),
            word,
            quoted: true,
        })
    };
    tree.syntax()
        .descendants()
        .map(|node| node.children().filter_map(string).collect::<Vec<_>>())
        .filter(|values| !values.is_empty())
        .collect()
}

fn repositories(values: &[Value]) -> Vec<Mention> {
    let place = |value: &Value, part| Place {
        word: value.word,
        range: value.range.clone(),
        part,
        quoted: value.quoted,
    };
    let mut mentions: Vec<Mention> = values
        .iter()
        .filter(|value| value.key.ends_with("namewithowner"))
        .filter_map(|value| {
            Some(Mention {
                repository: repository_path_key(&value.text)?,
                places: vec![place(value, Part::Whole)],
            })
        })
        .collect();
    let find = |keys: &[&str]| {
        values
            .iter()
            .find(|value| keys.contains(&value.key.as_str()))
    };
    let owner = find(&["owner", "repoowner", "repositoryowner"]);
    let name = find(&["name", "repo", "reponame", "repository", "repositoryname"]);
    if let (Some(owner), Some(name)) = (owner, name) {
        let repository = repository_path_key(&format!("{}/{}", owner.text, name.text));
        mentions.extend(repository.map(|repository| Mention {
            repository,
            places: vec![place(owner, Part::Owner), place(name, Part::Name)],
        }));
    }
    mentions
}

/// The arguments of a GraphQL call that change, with their new text.
fn replaced_in_graphql(words: &[&str], former: &str, today: &str) -> BTreeMap<usize, String> {
    let mentions = mentions(words).into_iter();
    let mut places: Vec<_> = mentions
        .filter(|mention| mention.repository == former)
        .flat_map(|mention| mention.places)
        .collect();
    // From the end, so that the other places stay where they are.
    places.sort_by_key(|place| std::cmp::Reverse(place.range.start));
    let mut replaced: BTreeMap<usize, String> = BTreeMap::new();
    for place in places {
        let text = replaced
            .entry(place.word)
            .or_insert_with(|| words[place.word].to_string());
        let part = place.part.of(today);
        let new = if place.quoted {
            format!("\"{part}\"")
        } else {
            part.to_string()
        };
        text.replace_range(place.range, &new);
    }
    replaced
}
