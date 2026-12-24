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
    // A flag in front of the subcommand takes the next word for its value.
    &[
        "issue",
        "-b",
        "view",
        "comment",
        "7",
        "-R",
        "example/project",
    ],
    &["repo", "-d", "view", "edit", "example/project"],
    &["-q", "issue", "api", COMMENTS, "-f", "body=x"],
    // Short flags can share one dash, and the last one takes a value.
    &[
        "api",
        "-iX",
        "DELETE",
        "repos/example/project/git/refs/heads/x",
    ],
    &["api", "-iXDELETE", "repos/example/project/git/refs/heads/x"],
    &["api", COMMENTS, "-if", "body=x"],
    // `gh` fills the owner from the checkout, which has the same one.
    &["api", "repos/{owner}/project/issues", "-f", "title=x"],
    &["api", "repos/:owner/project/issues", "-f", "title=x"],
    &[
        "project", "link", "1", "--owner", "example", "--repo", "project",
    ],
    &[
        "secret", "set", "K", "--org", "example", "--repos", "project", "-b", "v",
    ],
    &[
        "variable",
        "set",
        "K",
        "--org",
        "example",
        "-r",
        "a,project",
        "-b",
        "v",
    ],
    &[
        "issue",
        "comment",
        "https://foo.github.com/example/project/issues/7",
        "-b",
        "x",
    ],
    // Here `gh` takes the last word for the text.
    &["issue", "comment", "-Rexample/project", "7", "-b", "--help"],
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
    &["issue", "-b", "view", "comment", "7"],
    &["pr", "-b", "list", "merge", "7", "--squash"],
    &["release", "-n", "view", "create", "v1"],
    &["label", "-d", "list", "create", "x"],
    &["workflow", "-f", "list", "run", "ci.yml"],
    &["variable", "-b", "list", "set", "NAME"],
    &["repo", "deploy-key", "-t", "list", "delete", "7"],
    &["auth", "-u", "status", "token"],
    &[
        "api",
        "-iX",
        "DELETE",
        "repos/example/project/git/refs/heads/x",
    ],
    &["issue", "comment", "7", "-b", "--help"],
    // An empty last value names no repository, so `gh` takes the checkout's.
    &[
        "issue",
        "comment",
        "7",
        "-R",
        "example/other",
        "--repo=",
        "-b",
        "x",
    ],
    &["issue", "comment", "7", "-F", "-", "-b", "-Rexample/other"],
];
