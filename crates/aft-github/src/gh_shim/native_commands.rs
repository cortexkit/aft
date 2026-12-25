//! Commands that upstream gh may dispatch to user-configured code.

use super::api_rules::command_is_hidden;
use super::{
    command_head, operator_bypass_requested, operator_credential_use, refuse, rename_guard,
    CredentialUse, RefusalCode,
};
use std::{ffi::OsString, fs, io, path::PathBuf};

const EXTERNAL: &str =
    "the shim only runs recognized built-in gh commands; aliases and extensions are not allowed";
const ALIASES_UNVERIFIED: &str =
    "operator bypass refused: the shim could not inspect gh's alias configuration";
pub(super) const CONFIG_CHANGES: &str = "gh configuration changes are not available through the shim with the operator bypass; ask the operator to manage gh configuration outside the shim";

// Core commands and built-in help topics registered by gh, not official
// extension stubs or names resolved by looking up the user's gh config.
pub(super) fn built_in(verb: &str) -> bool {
    matches!(
        verb,
        "alias"
            | "api"
            | "attestation"
            | "auth"
            | "browse"
            | "cache"
            | "codespace"
            | "completion"
            | "config"
            | "discussion"
            | "environment"
            | "exit-codes"
            | "extension"
            | "formatting"
            | "gist"
            | "gpg-key"
            | "help"
            | "issue"
            | "label"
            | "mintty"
            | "org"
            | "pr"
            | "project"
            | "reference"
            | "release"
            | "repo"
            | "ruleset"
            | "run"
            | "search"
            | "secret"
            | "ssh-key"
            | "status"
            | "variable"
            | "version"
            | "workflow"
    )
}

pub(super) fn refuse_direct(args: &[OsString]) -> Option<i32> {
    let first = args.first()?;
    if first.as_encoded_bytes().first() == Some(&b'-') {
        // Behind `--help` the word can still be an alias or an extension, which
        // gets the flag handed over.
        let handed_over =
            first == "--help" && command_head(args).is_some_and(|(verb, _, _)| !built_in(&verb));
        return handed_over.then(external_refusal);
    }
    refuse_head(args, first)
}

// Flags before the command words can make the shim and Cobra find different ones.
// Only exact root help/version forms can be forwarded without a known verb.
pub(super) fn refuse_native(args: &[OsString]) -> Option<i32> {
    refuse_direct(args)
        .or_else(|| refuse_leading_options(args))
        .or_else(|| command_is_hidden(args).then(external_refusal))
        // An alias can add a command that this version of `gh` lacks, also below
        // a built-in one: `discussion list` can stand for a comment.
        .or_else(|| super::automatic::may_be_an_alias(args).then(external_refusal))
}

fn refuse_leading_options(args: &[OsString]) -> Option<i32> {
    let first = args.first()?;
    let root_text = match args {
        [flag] => matches!(flag.to_str(), Some("-h" | "--help" | "--version")),
        [help, status] => help == "--help" && status == "--status",
        _ => false,
    };
    (first.as_encoded_bytes().first() == Some(&b'-') && !root_text).then(external_refusal)
}

fn external_refusal() -> i32 {
    refuse(RefusalCode::Unclassified, EXTERNAL)
}

fn refuse_head(args: &[OsString], head: &OsString) -> Option<i32> {
    let Some(verb) = head.to_str().filter(|verb| built_in(verb)) else {
        return Some(external_refusal());
    };
    if verb == "extension" && args.iter().any(|arg| arg == "exec") {
        return Some(external_refusal());
    }
    if operator_bypass_requested() {
        if args.iter().any(|arg| {
            arg.to_str()
                .is_some_and(|arg| arg == "--config-dir" || arg.starts_with("--config-dir="))
        }) {
            return Some(refuse(RefusalCode::Unclassified, ALIASES_UNVERIFIED));
        }
        if changes_config(args) {
            return Some(refuse(RefusalCode::OperatorCredentials, CONFIG_CHANGES));
        }
        match aliases_match(args, verb) {
            Some(false) => {}
            Some(true) => return Some(external_refusal()),
            None => return Some(refuse(RefusalCode::Unclassified, ALIASES_UNVERIFIED)),
        }
    }
    None
}

/// Whether a command changes the settings or the login of `gh` itself.
pub(super) fn changes_config(args: &[OsString]) -> bool {
    if operator_credential_use(args)
        .is_some_and(|(_, usage)| usage == CredentialUse::ChangesCredentials)
    {
        return true;
    }
    command_head(args).is_some_and(|(verb, command, _)| match verb.as_str() {
        "alias" => !matches!(command.as_deref(), None | Some("list" | "ls")),
        "config" => !matches!(command.as_deref(), None | Some("get" | "list" | "ls")),
        _ => false,
    })
}

pub(super) fn config_dir() -> PathBuf {
    let env = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    // Match go-gh's ConfigDir, including its relative fallback without a home.
    if let Some(dir) = env("GH_CONFIG_DIR") {
        return dir;
    }
    if let Some(dir) = env("XDG_CONFIG_HOME") {
        return dir.join("gh");
    }
    #[cfg(windows)]
    if let Some(dir) = env("AppData") {
        return dir.join("GitHub CLI");
    }
    env(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .unwrap_or_default()
        .join(".config/gh")
}

fn aliases_match(args: &[OsString], verb: &str) -> Option<bool> {
    let path = config_dir().join("config.yml");
    let doc = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path).ok()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(false),
        _ => return None,
    };
    alias_names_match(args, verb, &doc)
}

fn alias_names_match(args: &[OsString], verb: &str, doc: &str) -> Option<bool> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(doc, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut documents = root
        .named_children(&mut cursor)
        .filter(|node| node.kind() != "comment");
    let Some(document) = documents.next() else {
        return Some(false);
    };
    if document.kind() != "document" || documents.next().is_some() {
        return None;
    }
    let pairs = rename_guard::yaml_pairs(document, doc).ok()?;
    let Some((_, aliases)) = pairs.into_iter().find(|(key, _)| key == "aliases") else {
        return Some(false);
    };
    let mut matched = false;
    for (name, _) in rename_guard::yaml_pairs(aliases?, doc).ok()? {
        // Do not guess what gh's shell-word parser will do with quoted or
        // escaped alias names. For a nested alias, its final word can be a
        // command even if preceding words use built-in aliases or flags.
        let mut words = name.split_ascii_whitespace();
        let first = words.next()?;
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b' ' | b'\t'))
        {
            return None;
        }
        matched |= match words.last() {
            Some(last) => args.iter().any(|arg| arg == last),
            None => verb == first,
        };
    }
    Some(matched)
}
