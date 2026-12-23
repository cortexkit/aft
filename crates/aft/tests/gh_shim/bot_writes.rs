//! Commands that write to `example/project`, which has a bot. They run on every
//! system.
//!
//! Add a command here when `gh` gets a new way to name a repository. All flags
//! and address forms are covered by `gh_shim/automatic_target_tests.rs`.

pub(super) const HEADER: &str = "Accept: application/vnd.github+json";
pub(super) const COMMENTS: &str = "repos/example/project/issues/7/comments";
pub(super) const ISSUE: &str = "https://github.com/example/project/issues/7";
pub(super) const PULL: &str = "https://github.com/example/project/pull/7";
pub(super) const OTHER_ISSUE: &str = "https://github.com/example/other/issues/9";
pub(super) const MUTATION: &str =
    "query=mutation{addComment(input:{subjectId:\"I_1\",body:\"x\"}){clientMutationId}}";

/// Writes to the bot's repository from the checkout of another one.
pub(super) const FROM_ELSEWHERE: &[&[&str]] = &[
    &["issue", "comment", "7", "-R", "example/project", "-b", "x"],
    &["issue", "comment", "7", "--repo=Example/Project", "-b", "x"],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "https://github.com/example/project.git",
        "-b",
        "x",
    ],
    &["issue", "comment", ISSUE, "-b", "x"],
    &["api", COMMENTS, "-f", "body=x"],
    &["repo", "delete", "example/project", "--yes"],
    &["repo", "sync", "example/project"],
    &["issue", "comment", "7", "-Rexample/project", "-b", "x"],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "GitHub.com/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "https://www.github.com/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "ssh://git@github.com:22/example/project",
        "-b",
        "x",
    ],
    &[
        "issue",
        "comment",
        "https://www.github.com/example/project/issues/7",
        "-b",
        "x",
    ],
    &["issue", "comment", ISSUE, "-R", "example/other", "-b", "x"],
    &[
        "discussion",
        "comment",
        "https://github.com/example/project/discussions/7",
        "-b",
        "x",
    ],
    &["pr", "review", "-a", PULL, "-b", "LGTM"],
    &["pr", "review", "-r", PULL, "-b", "no"],
    &["pr", "review", "--approve", PULL],
    &["pr", "merge", "-m", PULL],
    &["pr", "merge", "-r", PULL],
    &[
        "api",
        "--method",
        "POST",
        "-H",
        HEADER,
        "/repos/example/project/issues/7/comments",
        "-f",
        "body=x",
    ],
    &[
        "api",
        "--header",
        HEADER,
        "-X",
        "DELETE",
        "/repos/example/project/git/refs/heads/x",
    ],
    &["api", "--hostname", "github.com", COMMENTS, "-f", "body=x"],
    &["api", "-q", ".id", COMMENTS, "-f", "body=x"],
    &[
        "api",
        "https://api.github.com/repos/example/project/issues/7/comments",
        "-f",
        "body=x",
    ],
    &[
        "api",
        "-X",
        "PATCH",
        "repos/example/project?x=1",
        "-f",
        "description=x",
    ],
    &[
        "api",
        "repositories/12345/issues/7/comments",
        "-f",
        "body=x",
    ],
    &["api", "graphql", "-f", MUTATION],
    &["issue", "transfer", "7", "example/project"],
    &["issue", "develop", "7", "--branch-repo", "example/project"],
    &["repo", "delete", "project", "--yes"],
    &["repo", "archive", "project", "--yes"],
    &["bot-comment-alias", "7"],
    &["issue", "comment", "7", "-R", "not-a-repository", "-b", "x"],
];

/// Writes in the bot's own checkout.
pub(super) const IN_ITS_CHECKOUT: &[&[&str]] = &[
    &["issue", "comment", "7", "-b", "x"],
    &["issue", "comment", "7", "-b", OTHER_ISSUE],
    &["issue", "close", "7", "-c", OTHER_ISSUE],
    &["issue", "close", "7", "--duplicate-of", OTHER_ISSUE],
    &[
        "issue",
        "create",
        "-t",
        "t",
        "-b",
        "b",
        "--parent",
        OTHER_ISSUE,
    ],
    &[
        "issue",
        "create",
        "-t",
        "t",
        "-b",
        "b",
        "--blocked-by",
        OTHER_ISSUE,
    ],
    &["issue", "edit", "7", "--add-blocked-by", OTHER_ISSUE],
    &["pr", "review", "7", "-a", "-b", OTHER_ISSUE],
    &["pr", "review", "7", "-r", "-b", OTHER_ISSUE],
    &["pr", "review", "7", "--approve", "-b", OTHER_ISSUE],
    &["pr", "merge", "7", "-m", "-t", OTHER_ISSUE],
    &["release", "create", "v1", "-n", OTHER_ISSUE],
    &["release", "create", "v1", "--notes", OTHER_ISSUE],
    &["api", "graphql", "-f", MUTATION],
    &["repo", "delete", "--yes"],
    // It prints the person's token; only git may ask for it.
    &["auth", "git-credential", "get"],
];
