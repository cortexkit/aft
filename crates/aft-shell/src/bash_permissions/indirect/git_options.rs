use super::{allowed_options::Options, word, Known, Word, Words};

mod config;

pub(super) use config::inert_key;

pub(super) fn check(subcommand: &str, mut args: Words<'_>, known_alias: bool) -> Known<()> {
    match subcommand {
        "config" => return config::check(args),
        "bisect" => return nested(args, BISECT, None),
        "submodule" => {
            while matches!(
                args.first().and_then(Word::as_deref),
                Some("-q" | "--quiet")
            ) {
                args = &args[1..];
            }
            return nested(args, SUBMODULE, None);
        }
        "stash" => return nested(args, STASH, Some(STASH_PUSH)),
        "worktree" => return nested(args, WORKTREE, None),
        "hook" => return nested(args, HOOK, None),
        "reflog" => return nested(args, REFLOG, Some(REFLOG_SHOW)),
        "remote" => return check_remote(args),
        _ => {}
    }
    if let Some((_, options)) = TABLE.iter().find(|(names, _)| names.contains(&subcommand)) {
        if matches!(
            subcommand,
            "clone" | "fetch" | "fetch-pack" | "ls-remote" | "pull" | "push" | "send-pack"
        ) {
            options.check_operands(args, check_transport_operand)
        } else {
            options.check(args)
        }
    } else if known_alias {
        // The caller checks the alias expansion separately.
        Ok(())
    } else {
        Err(())
    }
}

fn check_remote(args: Words<'_>) -> Known<()> {
    match args.first().and_then(Word::as_deref) {
        None if args.is_empty() => Ok(()),
        Some("-v" | "--verbose" | "-h" | "--help") if args.len() == 1 => Ok(()),
        Some("get-url") => Options::new("", "", &["push", "all"], &[]).check(&args[1..]),
        // Without -n, show can contact a remote. The cached form is local.
        Some("show") if args.get(1).and_then(Word::as_deref) == Some("-n") => {
            Options::EMPTY.check(&args[2..])
        }
        _ => Err(()),
    }
}

const REFLOG_SHOW: Options = Options::new("", "n", &["date-order"], &[]);
const REFLOG: &[(&str, Options)] = &[("show", REFLOG_SHOW), ("list", Options::EMPTY)];

fn check_transport_operand(word: &Word) -> Known<()> {
    if word
        .as_deref()
        .is_some_and(|operand| operand.starts_with("ext::"))
    {
        return Err(());
    }
    Ok(())
}

fn nested(args: Words<'_>, commands: &[(&str, Options)], default: Option<Options>) -> Known<()> {
    if args.is_empty() || args.len() == 1 && matches!(word(args, 0)?, "--help" | "-h") {
        return Ok(());
    }
    match args.first().and_then(Word::as_deref) {
        Some(name) if !name.starts_with('-') => commands
            .iter()
            .find(|(command, _)| *command == name)
            .ok_or(())?
            .1
            .check_operands(&args[1..], check_transport_operand),
        _ => default.ok_or(())?.check(args),
    }
}

const BISECT: &[(&str, Options)] = &[
    (
        "start",
        Options::new("", "", &["no-checkout", "first-parent"], &[]),
    ),
    ("good", Options::EMPTY),
    ("bad", Options::EMPTY),
    ("skip", Options::EMPTY),
    ("reset", Options::EMPTY),
    ("log", Options::EMPTY),
];

const SUBMODULE: &[(&str, Options)] = &[
    (
        "add",
        Options::new("fq", "b", &["force", "quiet"], &["branch", "name", "depth"]),
    ),
    ("init", Options::EMPTY),
    (
        "status",
        Options::new("q", "", &["quiet", "cached", "recursive"], &[]),
    ),
    ("sync", Options::new("q", "", &["quiet", "recursive"], &[])),
    (
        "update",
        Options::new(
            "fq",
            "j",
            &[
                "force",
                "quiet",
                "init",
                "recursive",
                "no-fetch",
                "checkout",
                "merge",
                "rebase",
                "remote",
            ],
            &["jobs", "depth"],
        ),
    ),
];

const STASH_PUSH: Options = Options::new(
    "pSkuaq",
    "m",
    &[
        "patch",
        "staged",
        "keep-index",
        "no-keep-index",
        "include-untracked",
        "all",
        "quiet",
    ],
    &["message"],
);
const STASH: &[(&str, Options)] = &[
    ("push", STASH_PUSH),
    ("list", LOG),
    ("show", DIFF),
    ("apply", Options::new("q", "", &["quiet", "index"], &[])),
    ("pop", Options::new("q", "", &["quiet", "index"], &[])),
    ("drop", Options::new("q", "", &["quiet"], &[])),
    ("clear", Options::EMPTY),
    ("branch", Options::EMPTY),
];

const WORKTREE: &[(&str, Options)] = &[
    (
        "list",
        Options::new("vz", "", &["verbose", "porcelain"], &[]),
    ),
    (
        "add",
        Options::new(
            "fq",
            "bB",
            &["force", "quiet", "detach", "no-checkout", "lock"],
            &["reason"],
        ),
    ),
    ("remove", Options::new("f", "", &["force"], &[])),
    (
        "prune",
        Options::new("nv", "", &["dry-run", "verbose"], &["expire"]),
    ),
    ("move", Options::new("f", "", &["force"], &[])),
];

const HOOK: &[(&str, Options)] = &[("run", Options::new("", "", &["ignore-missing"], &[]))];

const DIFF: Options = Options {
    optional_long: &["color", "word-diff", "unified"],
    attached_long: &["diff-filter", "output"],
    ..Options::new(
        "pszRw",
        "",
        &[
            "stat",
            "shortstat",
            "numstat",
            "name-only",
            "name-status",
            "check",
            "cached",
            "staged",
            "no-index",
            "quiet",
            "exit-code",
            "binary",
            "no-ext-diff",
            "no-textconv",
            "no-color",
            "patch",
            "no-patch",
            "no-renames",
            "ignore-space-change",
            "ignore-all-space",
        ],
        &[],
    )
};

const LOG: Options = Options {
    numeric_short: true,
    optional_long: &["pretty", "decorate", "color"],
    attached_long: &["format", "date", "diff-filter"],
    ..Options::new(
        "pstzg",
        "nSG",
        &[
            "oneline",
            "stat",
            "shortstat",
            "numstat",
            "name-only",
            "name-status",
            "no-ext-diff",
            "no-textconv",
            "patch",
            "no-patch",
            "no-decorate",
            "no-color",
            "all",
            "graph",
            "first-parent",
            "no-merges",
            "reverse",
            "follow",
            "abbrev-commit",
            "count",
        ],
        &["max-count", "skip", "author", "grep", "since", "until"],
    )
};

/// Keep the ordinary permission question for literal revisions and attached
/// line ranges, without admitting unknown options such as external diff code.
pub(super) fn plain_log_options(mut args: Words<'_>) -> bool {
    while let Some((arg, rest)) = args.split_first() {
        let Some(arg) = arg.as_deref() else {
            return false;
        };
        if arg == "--" {
            return true;
        }
        if let Some(range) = arg.strip_prefix("-L") {
            // The path must be in the same word so the protected-path scan
            // can see it as an attached option suffix.
            if !range.split_once(':').is_some_and(|(lines, path)| {
                !lines.is_empty()
                    && lines.bytes().all(|b| b.is_ascii_digit() || b == b',')
                    && !path.is_empty()
            }) {
                return false;
            }
            args = rest;
        } else {
            match LOG.take_option(&mut args) {
                Ok(true) => {}
                Ok(false) => args = rest,
                Err(()) => return false,
            }
        }
    }
    true
}

const CLONE: Options = Options {
    checked_short: "c",
    checked_long: &["config"],
    validate: |pair| config::check_key(pair.split_once('=').ok_or(())?.0),
    ..Options::new(
        "qvn",
        "obj",
        &[
            "quiet",
            "verbose",
            "bare",
            "mirror",
            "no-checkout",
            "single-branch",
            "no-tags",
            "recurse-submodules",
            "no-recurse-submodules",
        ],
        &["branch", "depth", "origin", "jobs", "filter", "template"],
    )
};

fn remote(value: &str) -> Known<()> {
    (!value.starts_with("ext::")).then_some(()).ok_or(())
}

const FETCH: Options = Options::new(
    "qvfpnt",
    "j",
    &[
        "quiet",
        "verbose",
        "all",
        "prune",
        "tags",
        "no-tags",
        "force",
        "dry-run",
        "unshallow",
    ],
    &["depth", "jobs", "filter"],
);

const TABLE: &[(&[&str], Options)] = &[
    (
        &["add"],
        Options::new(
            "AunfvN",
            "",
            &[
                "all",
                "update",
                "dry-run",
                "force",
                "verbose",
                "intent-to-add",
            ],
            &[],
        ),
    ),
    (
        &["blame"],
        Options::new("bclsw", "L", &["porcelain", "line-porcelain"], &[]),
    ),
    (
        &["apply"],
        Options::new(
            "Rv",
            "pC",
            &[
                "check", "stat", "numstat", "summary", "reverse", "index", "cached", "verbose",
            ],
            &["include", "exclude", "directory"],
        ),
    ),
    (
        &["archive"],
        Options {
            checked_long: &["remote"],
            validate: remote,
            ..Options::new(
                "v",
                "o",
                &["list", "verbose"],
                &["format", "output", "prefix"],
            )
        },
    ),
    (
        &["branch"],
        Options::new(
            "adDflmrv",
            "",
            &[
                "list",
                "show-current",
                "all",
                "remotes",
                "verbose",
                "delete",
                "force",
            ],
            &["sort", "format"],
        ),
    ),
    (&["cat-file"], Options::new("etsp", "", &[], &[])),
    (
        &["check-ignore"],
        Options::new(
            "qvnz",
            "",
            &["verbose", "quiet", "stdin", "non-matching", "no-index"],
            &[],
        ),
    ),
    (
        &["checkout"],
        Options::new(
            "qf",
            "bB",
            &["quiet", "force", "detach", "ours", "theirs", "no-track"],
            &[],
        ),
    ),
    (
        &["cherry-pick"],
        Options::new(
            "enxs",
            "m",
            &[
                "continue",
                "skip",
                "abort",
                "quit",
                "no-commit",
                "no-edit",
                "signoff",
            ],
            &["mainline", "strategy", "strategy-option"],
        ),
    ),
    (
        &["clean"],
        Options::new("fdxXnq", "e", &["force", "dry-run", "quiet"], &["exclude"]),
    ),
    (&["clone"], CLONE),
    (
        &["commit"],
        Options {
            terminal_scalar_short: "m",
            ..Options::new(
                "aqsvn",
                "mFC",
                &[
                    "all",
                    "amend",
                    "no-edit",
                    "no-verify",
                    "quiet",
                    "verbose",
                    "signoff",
                    "allow-empty",
                    "dry-run",
                ],
                &["message", "file", "reuse-message", "author", "date"],
            )
        },
    ),
    (
        &["describe"],
        Options::new(
            "",
            "",
            &["tags", "all", "contains", "always", "long", "exact-match"],
            &["match", "exclude", "abbrev"],
        ),
    ),
    (&["diff"], DIFF),
    (
        &["shortlog"],
        Options::new("sne", "", &["summary", "numbered", "email"], &[]),
    ),
    (
        &["difftool"],
        Options::new(
            "dy",
            "",
            &["dir-diff", "no-prompt", "prompt", "tool-help"],
            &[],
        ),
    ),
    (&["fetch"], FETCH),
    (
        &["fetch-pack"],
        Options::new(
            "qv",
            "",
            &["quiet", "verbose", "all", "no-progress"],
            &["depth"],
        ),
    ),
    (
        &["grep"],
        Options::new(
            "inIlLwqvzchEFGP",
            "ABCefm",
            &[
                "ignore-case",
                "line-number",
                "fixed-strings",
                "extended-regexp",
                "name-only",
                "count",
                "cached",
            ],
            &[
                "after-context",
                "before-context",
                "context",
                "max-count",
                "max-depth",
                "threads",
                "regexp",
            ],
        ),
    ),
    (
        &["init"],
        Options::new(
            "q",
            "b",
            &["bare", "quiet"],
            &["initial-branch", "template"],
        ),
    ),
    (&["instaweb"], Options::new("", "", &["stop"], &[])),
    (&["log", "show"], LOG),
    (
        &["ls-files"],
        Options::new(
            "cdomstuivz",
            "xX",
            &[
                "cached",
                "deleted",
                "modified",
                "others",
                "exclude-standard",
                "stage",
                "unmerged",
                "full-name",
                "error-unmatch",
            ],
            &["exclude", "exclude-from"],
        ),
    ),
    (
        &["ls-remote"],
        Options::new(
            "qhbt",
            "",
            &[
                "quiet",
                "heads",
                "branches",
                "tags",
                "refs",
                "symref",
                "get-url",
                "exit-code",
            ],
            &["sort"],
        ),
    ),
    (
        &["ls-tree"],
        Options::new(
            "rdtlz",
            "",
            &["name-only", "name-status", "full-name", "full-tree", "long"],
            &["format"],
        ),
    ),
    (
        &["merge"],
        Options::new(
            "qvn",
            "msX",
            &[
                "quiet",
                "verbose",
                "ff",
                "ff-only",
                "no-ff",
                "no-edit",
                "no-commit",
                "squash",
                "abort",
                "continue",
                "quit",
            ],
            &["message", "strategy", "strategy-option"],
        ),
    ),
    (
        &["merge-base"],
        Options::new(
            "a",
            "",
            &["all", "is-ancestor", "octopus", "independent", "fork-point"],
            &[],
        ),
    ),
    (
        &["mergetool"],
        Options::new("y", "", &["no-prompt", "prompt", "tool-help"], &[]),
    ),
    (
        &["mv"],
        Options::new("fknv", "", &["force", "dry-run", "verbose"], &[]),
    ),
    (
        &["pull"],
        Options::new(
            "qvfp",
            "j",
            &[
                "quiet",
                "verbose",
                "ff-only",
                "no-ff",
                "rebase",
                "no-rebase",
                "tags",
                "no-tags",
                "prune",
            ],
            &["depth", "jobs"],
        ),
    ),
    (
        &["push", "send-pack"],
        Options::new(
            "qufvn",
            "o",
            &[
                "quiet",
                "verbose",
                "set-upstream",
                "force",
                "dry-run",
                "atomic",
                "all",
                "tags",
                "follow-tags",
                "delete",
                "no-verify",
                "porcelain",
                "force-with-lease",
            ],
            &["push-option"],
        ),
    ),
    (
        &["rebase"],
        Options::new(
            "iqv",
            "CXs",
            &[
                "interactive",
                "quiet",
                "verbose",
                "continue",
                "skip",
                "abort",
                "quit",
                "autostash",
                "no-autostash",
                "rebase-merges",
            ],
            &["onto", "strategy", "strategy-option"],
        ),
    ),
    (
        &["reset"],
        Options::new(
            "qNp",
            "",
            &["quiet", "soft", "mixed", "hard", "merge", "keep", "patch"],
            &[],
        ),
    ),
    (
        &["restore"],
        Options::new(
            "qSWp",
            "s",
            &["quiet", "staged", "worktree", "patch", "ours", "theirs"],
            &["source"],
        ),
    ),
    (&["rev-list"], LOG),
    (
        &["rev-parse"],
        Options {
            optional_long: &["short"],
            ..Options::new(
                "q",
                "",
                &[
                    "verify",
                    "quiet",
                    "show-toplevel",
                    "show-prefix",
                    "git-dir",
                    "git-common-dir",
                    "is-inside-work-tree",
                    "is-shallow-repository",
                    "abbrev-ref",
                    "symbolic-full-name",
                    "end-of-options",
                ],
                &["git-path"],
            )
        },
    ),
    (
        &["rm"],
        Options::new(
            "qfnr",
            "",
            &["quiet", "force", "dry-run", "cached", "ignore-unmatch"],
            &[],
        ),
    ),
    (
        &["send-email"],
        Options {
            checked_long: &["smtp-server"],
            validate: |server| (!server.contains(['/', '\\'])).then_some(()).ok_or(()),
            ..Options::new("", "", &["dry-run", "quiet"], &["to", "cc", "from"])
        },
    ),
    (
        &["status"],
        Options {
            optional_long: &["porcelain", "untracked-files", "ignored"],
            ..Options::new(
                "sbz",
                "",
                &["short", "branch", "long", "show-stash", "no-ahead-behind"],
                &[],
            )
        },
    ),
    (
        &["switch"],
        Options::new(
            "qf",
            "cC",
            &[
                "quiet",
                "force",
                "detach",
                "discard-changes",
                "no-track",
                "guess",
                "no-guess",
            ],
            &["create", "force-create"],
        ),
    ),
    (
        &["tag"],
        Options::new(
            "ldf",
            "m",
            &["list", "delete", "force"],
            &["sort", "format", "message"],
        ),
    ),
];
