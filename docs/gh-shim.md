# gh routing shim: declared rows

The shim classifies each `gh` invocation against a list of commands and routes
it by authority class. The list is built into AFT. Which bot a repository belongs
to comes from Service Connections, while it offers
`plexus:github.bindings-authority/v1`. A row is live only when the list has it and
the classifier admits it, so neither alone widens what the shim will speak.

The user-only setting `github.shim` in `aft.jsonc` has three states:

- **Not set:** the shim governs only repositories that have a bot. Everywhere
  else `gh` works as if AFT were not there. See
  [Without a setting](#without-a-setting).
- **`true`:** the shim governs every repository. A bot command is refused where
  no bot is connected. While Service Connections isn't there or hasn't said which
  repositories have a bot, every write is refused, also with the operator bypass.
- **`false`:** AFT leaves the shim off the main agent shell's `PATH`, so `gh`
  always runs under your own GitHub login. Changes to the
effective setting apply to the next command AFT launches without a restart;
an already-running governed shell stays governed until it exits. The installed
`gh` entry stays enabled even if its launch marker (`AFT_GH_SHIM_ENABLED`) is
unset or invalid. It does not reread `aft.jsonc` to decide whether to turn off.
The off switch works by leaving the installed entry off new shells' `PATH`.
Workers can read GitHub through AFT's read broker only with a list in force and
`github.shim: true`, or without a setting once a bot is connected; with the shim off, a jailed worker's `gh` refuses
GitHub commands rather than running under your login.

## Without a setting

AFT puts the shim on an agent shell's `PATH` once any repository is known to
have a bot. For each command the shim then finds the repository it is aimed at:
the one the command or `GH_REPO` names, else the one `gh` itself would take from
the checkout (the choice of `gh repo set-default`, then the remotes `upstream`,
`github` and `origin`). A command that acts on an account, such as `repo create`,
follows the checkout.

A write counts as aimed at a repository with a bot when any of its arguments
names one: a link, `owner/name`, an API path or the value of any flag. In a
checkout of such a repository only `-R` or `GH_REPO` can aim a write elsewhere.
A link or an API path to another repository doesn't. `gh repo` ignores `GH_REPO`,
so there it counts only together with the same repository as an argument. An alias
counts as the command it stands for, and the shim runs none that writes to a
repository with a bot.

- **The repository has a bot:** its writes follow the same rules as with
  `github.shim: true`. This also holds when the bot belongs to another agent:
  writes are refused then. Reads, help and commands that only change the local
  computer run as usual and ask no daemon.
- **It has a bot that AFT may not use:** every write is refused, also with the
  operator bypass and for the agent the bot belongs to. Reads work. This applies
  with `github.shim: true`, too.
- **It has none:** the shim replaces itself with the real `gh` at once. It asks
  no daemon and prints nothing.
- **`gh` would take a repository with a bot, but the checkout's `origin` is
  another one:** a write is refused and names the `GH_REPO` to use, because the
  governed path reads `origin`.
- **The shim can't tell which repository a write is for:** it is refused, and
  the refusal says to name the repository with `GH_REPO`. If that one has no bot,
  the command then runs as usual. This happens for a GraphQL mutation or a
  `repositories/<id>` endpoint outside a checkout with a bot, for a `-R` that is
  no `owner/name`, and for a remote whose SSH host alias hides github.com while
  its path is that of a repository with a bot.

A repository is **known to have a bot** when the last complete list from Service
Connections names it. AFT keeps that list on disk, in `gh-live-owners.json`, so
it holds right after a restart of either side. A missing or refused answer
changes nothing. If Service Connections stops offering the list, the last one
moves to `gh-known-bots.json`; writes to its repositories are refused until a
list arrives. If the record is missing in such a shell, damaged or can't be read,
writes are refused everywhere until then. They are also refused while Service
Connections offers the list but hasn't delivered one. If it never offered one,
AFT leaves the shim off and every command runs as usual.

Only a list from Service Connections disconnects a bot. Service Connections can be behind for some
seconds after it starts, so a list older than the last one must come again after
a minute before it takes a repository out. If Service Connections is gone for
good, its last list stays in force, and `github.shim: false` turns the shim off.

Every start of a command asks for changes. Outside a repository with a bot it
waits at most 250 ms for the answer; a later answer counts for the next command.
A session without an agent asks only while no answer has come since AFT started,
or while the list is missing, at most once a minute.

Five limits remain:

- Until AFT has its first answer from Service Connections, commands run under
  your own GitHub login.
- A shell that started before the first bot was connected has no shim until it
  ends.
- A write that names a renamed or transferred repository by a former name is
  looked up on GitHub, at most once a day for each name, and goes to the bot
  under today's name. If GitHub doesn't answer, the write is refused.
- The shim sees only the command line. What an extension sends to GitHub by
  itself outside a checkout with a bot goes out under your own login.
- A login shell inside an agent's shell (`bash -lc`, `zsh -lc`) reads your
  profile. If that puts another folder with a `gh` in front of the `PATH`, as
  `brew shellenv` does, the login shell runs that `gh` under your own login. This
  holds with `github.shim: true`, too.

A shell or tool that AFT marks as a worker's never runs `gh` under your login. It
reads and writes only as the bot. `gh auth git-credential` works when git calls
it.

## The built-in list

The list is `crates/aft-github/src/gh_shim/command_list.json`: commands by class,
`gh api` rules, the argument shape of each bot command, and the reads of workers.
It is the same on every computer, so it names no repository, login or person. A
new command for bots comes with an AFT update.

The list is in force while Service Connections decides who owns a repository. AFT
learns that at a shell start. While no answer comes, a shell start asks again at
most once a minute. The daemon remembers a positive answer across restarts. An
empty list of bots is a full answer: no repository has a bot. A refused or missing
answer is not: AFT keeps the last list of bots, and without one it refuses every
write that a bot might own.

A shell's start saves the list it started under. A bot write is sent only if
that list and the list in force both give the command to the bot, and the bot is
still the one the shell started with. A saved list is known by the digest of its
bytes. It has no version that must rise, so an update of AFT, the way back to an
older AFT and another update do not stop a running command because of a number.

### What decides, and what happens to a write

A write never runs under the person's login because something is missing,
unreadable or unreachable. With `github.shim: true`:

| State | A write in a repository with a bot | A write in another repository | With `GH_SHIM_BYPASS=operator` |
| --- | --- | --- | --- |
| Service Connections decides and answers | sent as the bot | refused | the person's commands run, with an audit line |
| It decides, but nothing answers now | refused; the saved list of bots counts | refused | the person's commands run where no bot is connected; in a repository with a bot they are refused |
| It decides, but no list of bots came yet, or the saved one is damaged | refused | refused | refused where a bot may own the write; the person's own commands run |
| It isn't installed, is too old, or stopped deciding | refused | refused | refused |

Reads run in every state. A worker's shell never writes as the person and reads
only through AFT's broker. Without a setting the same holds for repositories with
a bot; see [Without a setting](#without-a-setting) for the others. On a computer
where no bot was ever connected, `gh` then works as if AFT were not there.

The filter prevents accidental writes under the person's GitHub login. It
doesn't protect against a shell that sets its own environment variables or
chooses to run the real `gh` directly. The AFT relay and worker broker decide
from the daemon's own memory, not from files that a shell can change.

### Files of earlier versions

Earlier versions of AFT could also download a signed list of commands. This one
doesn't. It ignores what that left in the shim's state folder
(`~/.local/state/cortexkit/aft/gh-shim`) and doesn't delete it:
`gh-routing-manifest.json`, `last-valid-manifest.json`,
`manifest-version-high-water.json`, `trust-root.json`, `trust-root-generation.json`
and `ever-governed`. A shell that started under such a list keeps refusing bot
writes until it is started again.

## Commit attribution

In `git.co_author: "auto"` mode, the Git
hook uses the committing agent's GitHub identity from Entorhinal, not the bot
of the repository. For a worker, the daemon's parent link
must identify exactly one active head session that AFT can see. If the daemon
also names a sponsoring agent for the worker or a program it runs, that name
must agree with the head's identity. Auto attribution requires a shell launched
through a route where
the daemon identifies the agent and that agent has a GitHub identity in
Entorhinal. It does not need Service Connections. A standalone shell, or one
launched without a daemon-stamped agent identity, gets no automatic trailer.
Start a new shell after upgrading to pick up the new hook environment.

## Shim status

`gh --status` prints one JSON document from local shim state, including
`cached_manifest` and `last_rung`. `cached_manifest.state` is `built_in` while the
list is in force, and `none` while nobody decides which repositories have a bot.
`last_rung` is the last check whether a write can reach the bot. `shim_version`
names the AFT version, and with it the list.
The audit fields are `bypass_audit_count`
(the total number of operator-bypass entries) and `bypass_audit_recent`
(the newest 10 entries, or all entries when fewer exist, with the newest last).
The summary streams the JSONL file and retains only those 10 entries in memory.

Use `gh --status --audit` to print the full list in the original `bypass_audit`
field instead of the count and recent entries. Both forms preserve each audit
entry's fields. A missing audit file means no bypasses have been recorded yet,
just like a readable empty file: the default reports count 0 and recent `[]`,
and `--audit` reports `bypass_audit: []`, with no error. If the audit file is
unreadable or corrupt, `bypass_audit_error` describes the failure and the
corresponding audit fields are `null`, not a zero count or an empty list.

## Authority classes

| Class | Tier | Identity the call runs under | Behavior |
| --- | --- | --- | --- |
| MECHANICAL | `mechanical` | none (upstream `gh`) | replaced by upstream `gh`; the shim holds no token |
| SPEECH-AS-BOT | `governed` | the seat's bot App | canonicalized into a structured request and routed to the holder |
| ADMINISTRATION | `admin` | the operator | refused unless `GH_SHIM_BYPASS=operator` and no bot credentials are detected; accepted bypasses record an operator-attributed audit line |

A command outside the list in force is unclassified and is refused with `gh_shim_unclassified` (exit 86,
nothing sent). A classification refusal names the verb the shim decided on.

## Operator bypass

`GH_SHIM_BYPASS=operator` is asserted by the caller, not an identity check.
Before any audited bypass, the shim checks the same ambient bot-credential
inventory used to admit governed routing: the list's credential
variables (including `GH_TOKEN`, `GITHUB_TOKEN` and `GH_ENTERPRISE_TOKEN`), wrapper configuration
directories, and a `GH_CONFIG_DIR` matching a declared bot directory pattern.
The built-in list declares the three variables above and no directories.
An ordinary operator `GH_CONFIG_DIR` outside those patterns is unchanged.

If bot credentials are detected, the shim refuses with
`gh_shim_bypass_bot_credentials` (exit 86): nothing is sent, upstream `gh` is
not run, and no operator-bypass audit row is written. For example:

```text
gh-shim: gh_shim_bypass_bot_credentials: GH_TOKEN is present; operator commands must run from a shell without bot credentials
gh-shim: gh_shim_bypass_bot_credentials: GH_CONFIG_DIR points to bot credentials; operator commands must run from a shell without bot credentials
```

This applies to every administration row and the audited unbound-write,
credential, label-only and review-thread bypasses. Workers still cannot write
to GitHub, even with the bypass set.

## Review-thread mutations

An inline `gh api graphql` document is bot speech only when it is exactly one
`mutation` operation selecting exactly one `resolveReviewThread` or
`unresolveReviewThread` field: no alias, fragment spread, directive or second
field, an `input` carrying only `threadId`, and `threadId` given either as a
node-id string literal or as the one variable the operation declares and one
`-f name=value` passes. Admitted argv is `graphql` (or `/graphql`), an optional
`-X POST`/`--method POST`, those fields (plus output filters, which only the
bot route refuses), and at most one `--repo`/`-R` after `api graphql`. The list
must also declare `graphql resolvereviewthread` or `graphql
unresolvereviewthread` as governed on this system, as the built-in one does.

On this admitted shape, bot speech is unchanged without the bypass. The shim
sends only `thread_id` and the repository to the route holder; Plexus checks
that the thread belongs to that repository and that the pull request was
opened by the calling bot. On a contributor's pull request Plexus refuses
with `review_thread_not_own`, and the refusal names the operator way out:

```text
gh-shim: gh_shim_seam_refusal: Plexus refused the bot write: review_thread_not_own. 'resolveReviewThread' works only on pull requests this repository's bot opened (app-fixture[bot]); #7 was opened by octocat. Reply to the finding as the bot, then resolve the thread as the operator. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line. Nothing reached GitHub. The agent must change the request.
```

**With `GH_SHIM_BYPASS=operator`.** This exact single-mutation form runs on
your own `gh` under your login through `dispatch_audited_bypass`, the same
audited bypass `pr enqueue` uses on a bot-bound repository. The shim appends
and syncs `{as_of_unix_secs, tuple, repository}` to `operator-bypass.jsonl`
before upstream `gh` starts, with `tuple` set to `"graphql resolvereviewthread"`
or `"graphql unresolvereviewthread"` and `repository` resolved from
`--repo`/`-R`, then `GH_REPO`, then the checkout's `origin` (`null` when none
is found). It sends nothing to the bot relay, so the pull request's author
does not matter. Upstream `gh` handles its own output flags (such as `--jq`)
on this path. Because upstream `gh api` has no `--repo` flag, on this
governed-path bypass `--repo`/`-R` is used to resolve `repository` and is
left out of the argv given to real `gh`.

The same bypass works in automatic mode (`github.shim` unset): when the target repository
is known in Service Connections to have a bot — named by `--repo` or `GH_REPO`,
or the checkout's own repository — the shim governs the call and the bypass
runs it under your login with the same audit line. In automatic mode on a
repository with no bot, the shim leaves `gh` to run directly under your own
login, as for other writes there. While the list of bots from Service
Connections is unread, an admitted review-thread mutation counts like `pr
enqueue` among commands that run as the operator everywhere, so the
unread-owner guard does not refuse it.

**Anything else keeps today's rule.** A document outside the admitted shape
(a second field or operation, a fragment, alias or directive, an extra input
field or variable, a `threadId` that is not a node id, or a `query` read from a
file with `-F`) never takes this review-thread path. Directly on the governed
dispatch it is unclassified (`gh_shim_unclassified`, and the refusal says
`GH_SHIM_BYPASS` does not apply to commands that are not in the list). Through the full
command entry point it falls under the unbound-write rules below, because a
GraphQL document outside the admitted form is read as an endpoint outside
`/repos/<owner>/<repo>`: without the bypass it refuses as `gh_shim_unbound_target`
(which already names the operator bypass), and with the bypass it runs through
the existing unbound audited bypass recorded as `api:POST:/graphql`, exactly
as before. Workers can never use this
bypass, and a shell holding bot credentials is refused before audit or
execution as described above.

## Commands on repositories no bot is bound to

A command aimed at a repository without a bot cannot be
bot speech, and upstream `gh` would run it under the operator's own login.
Unless it is known to be safe (below), such a command is refused with
`gh_shim_unbound_target` (exit 86, nothing sent) unless
`GH_SHIM_BYPASS=operator` is set. For example:

```text
gh-shim: gh_shim_unbound_target: `issue comment` targets earendil-works/pi, which is not a bot-bound repository (no bot is connected to it in Service Connections); bot speech is not possible there, and upstream gh would run it under the operator's own login. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.
```

With the bypass the command runs under the operator's own `gh`. Before starting
it, the shim appends and syncs an audit line in the same format the bypass
writes for `pr merge` and `release create`: `{as_of_unix_secs, tuple,
repository}`, where `tuple` is the verb (`repo create`) or
`api:<METHOD>:<endpoint>` and `repository` is `null` when none is known.

**What passes through.** The check is a safe list, not a list of writes: a
verb or subcommand the shim does not recognise (`codespace create`, or one a
future `gh` adds, even under a listed verb such as `config`) is refused like
any other write. Every entry is an exact subcommand. Only these pass through
unapproved:

- reads: `issue`/`pr`/`release`/`repo`/`run`/`workflow`/`label`/`cache`
  views, lists and downloads, `search` `issues`/`prs`/`repos`/`code`/`commits`,
  `status`, `org list`, `gist` `list`/`view`, `variable` `get`/`list`,
  `ruleset` `list`/`view`/`check`, `project`
  `list`/`view`/`field-list`/`item-list`, `ssh-key list`, `gpg-key list`,
  `codespace list`, `release verify`/`verify-asset`, `attestation verify`,
  `extension list`/`search`, and the `list`/`view` actions of
  `repo deploy-key` and `repo autolink`;
- commands that act only on the local machine: `auth status` (without a token
  flag), `config` `get`/`set`/`list`/`clear-cache`, `alias`
  `list`/`set`/`delete`/`import` (managing aliases), `completion` for bash,
  zsh, fish or powershell, `help` alone or for a gh command or help topic,
  `version`, `repo clone`, `gist clone`, `pr checkout`, and
  `browse --no-browser` with at most one location argument;
- built-in commands with `--help`, and `gh` with no verb;
- `gh api` reads: GET or HEAD (a method named with `--method`/`-X`, else POST
  once a field or `--input` is given, as upstream `gh` decides), and a
  `gh api graphql` call whose inline `query` holds no `mutation`.

A flag before the verb (`gh --something search issues`) is one the shim does
not model, so it cannot tell which verb upstream `gh` would run; the command
is refused. A value flag the shim reads as a subcommand (`gh status -o org`)
is refused the same way.

The enabled shim refuses unrecognized top-level verbs and `gh extension exec`,
even with `GH_SHIM_BYPASS=operator`. An extension can run a program and an alias
can expand into a write the shim cannot see. With operator bypass, the shim also
checks gh's alias configuration for matches, including aliases nested under
built-in commands. It refuses when it cannot inspect that configuration. It
does not expand aliases. Bypassed invocations and the shim's own preflight
reads use a temporary configuration with no aliases, so a change to the original
alias file cannot affect the delegated command. The snapshot keeps host login
information and does not change environment or keyring credentials. Local
alias and configuration writes are refused with the bypass. `gh alias list`
under the bypass reports the empty alias table from the snapshot.

## The operator's gh credentials

`gh auth token` and `gh auth status --show-token` (or `-t`) print the
operator's GitHub token into the agent's session, and with the token an agent
could call the GitHub API directly, around the shim. `gh auth login`,
`logout`, `refresh`, `switch` and `setup-git`, and any other `auth`
subcommand other than `status` and `token`, can change the operator's gh login
or git's credential configuration. The shim refuses those changes even with
operator bypass. With the list in force, commands that print the token are
refused with `gh_shim_operator_credentials` (exit 86, nothing sent) unless the
operator approves the bypass:

```text
gh-shim: gh_shim_operator_credentials: `auth token` prints the operator's GitHub token into this agent's session, and with it an agent could call the GitHub API directly, around the shim. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.
```

With the bypass the command runs after an audit line
`{as_of_unix_secs, tuple: "auth token", repository: null}`.

**`gh auth status`.** Without a token flag, and while the list is in force, the
shim answers `gh auth status` itself, from local state only: it runs neither the real `gh` nor a governance probe. The answer
names the repository resolved from the working directory (or `GH_REPO`), the
bot identity governed writes use there (or that the repository is unbound, so
writes are refused unless the operator bypass applies), the list with its AFT
version, and whether governed routing is ready, from the last
recorded rung. It exits 0 when governed writes work in that repository and 1
otherwise, with one `Governed writes unavailable: <reason>` line per reason,
mirroring upstream `gh`'s not-logged-in status. Only `--hostname github.com`
(`-h`) is accepted; other flags are refused by name. While no list is in force, or with `github.shim` turned off, `gh auth status` passes through to
the real `gh` unchanged and reports the operator's own login.

**What the target is.** The same resolver the governed rows use: `--repo`/`-R`,
a thread URL, a `gh repo` subcommand's repository positional (`gh repo delete
owner/name`), a `/repos/<owner>/<name>` endpoint, `GH_REPO`, then the working
directory's `origin`. When that target is bound, the governed path applies
unchanged, and the bypass there still reaches only the administration in the
list. A command that is not bot speech, run from inside a bound
checkout, also stays on the governed path whatever it names, as before. On a
bound target the bypass reaches the administration in the list and the
operator-bypass exceptions named above (`pr merge`/`pr enqueue`, label-only
edits and review-thread mutations).

**Account writes** never have a binding, so they need the bypass even from a
bound checkout: `repo create` (a new repository cannot be bound yet),
`repo fork`, `gist` writes, `ssh-key`/`gpg-key` add and delete, `project`
writes, and `gh api` writes to an endpoint outside `/repos/<owner>/<name>`
(such as `POST /user/repos` or a GraphQL mutation).

**No determinable target.** A command not on the safe list whose target cannot
be resolved (nothing named and no github.com `origin`, or a `--repo` that is
not a github.com `owner/name`) is refused the same way, and the refusal says
why.

While nobody decides which repositories have a bot, no list is in force, and
every command that is not on the safe list is refused with
`gh_shim_manifest_unavailable`, also with the bypass. Destructive forms keep their
own refusal, and `github.shim: false` turns the whole shim off.

The operator's own terminal is not affected. When the shim is enabled, AFT puts
its `shims` directory first on `PATH` for the bash and PTY children it spawns for
agents. It never edits shell startup files or the terminal's `PATH`, so a `gh`
the operator types reaches upstream `gh` directly.

## `gh` on Windows

In the `shims` directory `gh` is AFT's own program under the name `gh.exe`: a
hard link to `aft.exe`, or a copy where a link is not possible, for example on
another drive. It is not a script, because `cmd.exe` reads the arguments of a
`.cmd` file a second time and would damage a comment with quotes, `%`, `^`, `&`
or line breaks. What the calling shell does to its own arguments stays: Windows
PowerShell 5 loses quotes inside an argument for every program, so write such a
comment with `--body-file`. Do the same with a very long one: Windows allows
32,767 characters for a whole command line, including the path of `gh.exe`, which
is often longer in the `shims` directory.

- Before each shell AFT checks the entry and replaces a missing, damaged or older
  one in one step. A `gh.cmd` or a script `gh` of an earlier version is removed.
- Each shell of the daemon keeps its own link to the version it started with. A
  running `gh.exe` goes on through an update of AFT. Windows does not replace a
  program that is running, so without the daemon, where all shells share one
  entry, new shells use the old one until it is idle.
- If AFT cannot verify its program, a file `gh.refuses` beside `gh.exe` makes it
  refuse every command with exit 86.
- When a command goes on to the real `gh`, the shim waits for it and passes the
  exit code on. If the shim is killed, `gh` ends too.

Workers cannot read GitHub on Windows: their reads need a Unix socket. A worker's
`gh` refuses every GitHub command and never uses the person's login.

## Rows

The **Since** column names the version of the list that first had the row. The
list built into AFT has every row, except those refused as destructive.

| Row | Class | Since |
| --- | --- | --- |
| `issue view`, `issue list`, `pr view`, `pr list`, `pr diff`, `pr checks`, `run view`, `run list`, `repo clone`, `repo view` | MECHANICAL | v1 |
| `run watch`, `workflow view`, `workflow list` | MECHANICAL | v1 (classifier read-only set) |
| `api` GET `**` (field-free) | MECHANICAL | v1 |
| `issue comment`, `pr comment`, `pr review`, `issue reaction` | SPEECH-AS-BOT | v1 |
| `issue close`, `issue reopen`, `pr close`, `pr reopen` | SPEECH-AS-BOT | v12 |
| **`issue create`** | **SPEECH-AS-BOT** | **v14** |
| **`api` PATCH `/repos/*/*/issues/comments/*`** | **SPEECH-AS-BOT** | **v14** |
| **`pr create`** (same-repository head, `--base` required) | **SPEECH-AS-BOT** | **v16** |
| `pr ready` (including `--undo`) | SPEECH-AS-BOT | v19 |
| `run cancel` (including `--force`), `run rerun`, `workflow run` (`--ref` required) | SPEECH-AS-BOT | v33 |
| `api` POST `/repos/*/*/actions/runs/*/cancel`, `force-cancel`, `rerun` and `rerun-failed-jobs`, `/repos/*/*/actions/jobs/*/rerun`, `/repos/*/*/actions/workflows/*/dispatches` | SPEECH-AS-BOT | v33 |
| `pr merge`, `release create` | ADMINISTRATION | v1 |
| `repo edit`, `run delete` | ADMINISTRATION | v9 |
| `api` POST `/repos/*/*/actions/runs/*/approve` | ADMINISTRATION (fork-run safety check) | v30 |
| `secret list` (repository scope, names and update dates only) | ADMINISTRATION (operator read) | v30 |
| `api` PUT `/repos/*/*/environments/*` | ADMINISTRATION | v30 |
| `api` POST `/repos/*/*/environments/*/deployment-branch-policies` | ADMINISTRATION | v30 |
| `secret set NAME --env ENV` (repository scope, value from stdin) | ADMINISTRATION | v30 |
| `api` GET `/repos/*/*/security-advisories`, GET and PATCH `/repos/*/*/security-advisories/*` | ADMINISTRATION | v34 |
| `api` DELETE `/repos/*/*/issues/comments/*` and `/repos/*/*/pulls/comments/*` (strangers' comments, at most ten in 24 hours per bot) | SPEECH-AS-BOT | v34 |
| `api` DELETE `/repos/*/*/issues/comments/*` and `/repos/*/*/pulls/comments/*` under `GH_SHIM_BYPASS=operator` (comment id in digits) | ADMINISTRATION | v34 |
| `variable set NAME` (repository or repository environment scope) | ADMINISTRATION | v30 |
| `variable list` (repository or repository environment scope) | MECHANICAL | v30 |
| `repo rename`, `repo create` | ADMINISTRATION-AS-OPERATOR | v19 |
| `workflow disable`, `workflow enable` | ADMINISTRATION-AS-OPERATOR | v19 |
| `api` PUT and DELETE `/repos/*/*/private-vulnerability-reporting` | ADMINISTRATION-AS-OPERATOR | v19 |
| `release edit`, `release upload` | ADMINISTRATION | v13 |
| `cache delete` | ADMINISTRATION | v32 |
| `extension install`, `extension upgrade`, `extension remove` | ADMINISTRATION | v22 |
| `api` POST `/repos/*/*/rulesets`, PUT `/repos/*/*/rulesets/*` | ADMINISTRATION | v1 (any administration rule) |
| `api` PUT `/repos/*/*/actions/permissions` and its `workflow`, `fork-pr-contributor-approval` and `fork-pr-workflows-private-repos` settings | listed as ADMINISTRATION, but refused (see below) | — |
| `api` PUT and DELETE `/repos/*/*/branches/*/protection` | ADMINISTRATION | v13 |
| **`issue edit`, label flags only, under `GH_SHIM_BYPASS=operator`** | **ADMINISTRATION (operator label row)** | **v14** |
| **`pr edit`, label flags only, under `GH_SHIM_BYPASS=operator`** | **ADMINISTRATION (operator label row)** | **v14** |
| **`label create`, under `GH_SHIM_BYPASS=operator`** | **ADMINISTRATION (operator label row)** | **v14** |
| `graphql resolvereviewthread`, `graphql unresolvereviewthread` (single-mutation `gh api graphql` form) | SPEECH-AS-BOT | v22 |
| **`graphql resolvereviewthread`, `graphql unresolvereviewthread` under `GH_SHIM_BYPASS=operator`** (same single-mutation form) | **ADMINISTRATION (audited operator bypass of a bot-speech row)** | **v22** |
| `release delete`, `release delete-asset`, and any `release` verb with a `--delete-*` flag | refused as destructive | — |

`run cancel`, `run rerun` and `workflow run` belong to the bot; see
[the v33 rows](#the-v33-rows-workflow-runs). A hung CI run can otherwise
stay active until GitHub's timeout. `--force` is allowed because it only changes the
single selected run's cancellation endpoint to `force-cancel`, not the scope of
the operation (checked against gh 2.93.0 help and source). Neither rerun nor
cancel belongs in the unbound safe-read list: the existing unbound-write refusal
and audited bypass apply unchanged.

Use `gh api --method POST repos/OWNER/REPO/actions/runs/ID/approve` for fork-run
approval. `-X POST` also works; put `api` first and omit all other flags. The
enabled shim requires `GH_SHIM_BYPASS=operator`, even for repositories without a
bot binding.
All approval requests target `github.com`.
The run must be awaiting approval (`action_required`) for `pull_request`,
`pull_request_review`, or `pull_request_review_comment`. Before auditing or
sending the POST, the shim checks the workflow in the fork at its head SHA and
in the target repository at the SHA of the merge commit used by the run. The
run's `referenced_workflows` must identify that commit through local reusable
workflows and a `refs/pull/NUMBER/merge` ref. If the run's `pull_requests` list
is nonempty, it must include that PR number. An empty or omitted list provides
no association; the PR read must still match the run's head repository and
SHA. The merge commit's first parent must equal the PR's reported base tip or
be an ancestor of it, and its second parent must match the run's head SHA. Runs
without that evidence, including runs with no reusable workflows, are refused.
Because one approval may release other held runs, the shim checks every
`action_required` run at the same head SHA, even if the listing omits its PR
association. A failed sibling check names the run and blocks the POST.
It also lists `.github/workflows` at both commits and checks every workflow file,
including those that do not yet have a held run. It refuses a directory listing
that might be incomplete.

The shim follows local reusable workflows at the same commit, up to four levels
of calls. Cycles and remote reusable workflows are refused. Each job must use
only listed GitHub-hosted runner labels: `ubuntu-latest`, `ubuntu-24.04`,
`ubuntu-24.04-arm`, `ubuntu-22.04`, `windows-latest`, `windows-2025`,
`windows-2022`, `windows-11-arm`, `macos-latest`, `macos-26`, `macos-26-intel`,
or `macos-15`. The shim checks every possible label of a static
matrix axis, the two literal branches of a simple input conditional, or a
single literal expression. It refuses other expressions, self-hosted and
unknown labels, runner groups, and unreadable or uninspectable workflows.

A hosted-looking label can also belong to a self-hosted runner. The shim reads
the paginated repository and organization self-hosted runner inventories and
the organization runner groups allowed to serve the repository, including
inherited groups. It refuses if any registered runner could satisfy all
requested labels for any checked job, or if any required read fails or appears
incomplete. The operator credential must have repository and, for organization
repositories, runner inventory access (classic tokens need `repo` and
`admin:org`). These internal reads do not need rows of their own.

Keep runner scale sets (including Actions Runner Controller) out of the
repository's reach. GitHub's REST runner inventory does not enumerate idle
scale sets. Revisit this check before introducing a scale set to the
organization. Inventory is a snapshot, not a reservation: do not change runner
registrations, labels, or access while approving a run. Keep the operator's
normal diff review; the check verifies runner selection, not that running the
PR's code is safe. It does not protect approval outside the enabled shim.
The enabled shim also refuses REST writes to Actions runner and policy settings,
including runner groups and Actions permissions, even with operator bypass.

The shim refuses `gh run rerun` and the REST rerun endpoints for fork runs,
including `rerun-failed-jobs` and single-job reruns. Rerunning a same-repository
run follows the existing policy once the shim can verify that the run's head
repository matches the target on `github.com`. Name a run or job ID instead of
using the interactive picker, and an explicit repository if the default is
ambiguous. For REST approval or rerun, use `repos/OWNER/REPO`, not the numeric
`repositories/ID` alias. Put `api` before the flags; unsupported spellings of
these endpoints (including operation suffixes like `approve.json`) are refused
rather than forwarded unchecked. Only the exact approval command built by the
shim after its checks can reach native `gh`.

Use literal endpoints for `gh api` writes. Upstream gh expands `{owner}`, `{repo}`,
`{branch}`, `:owner`, `:repo`, and `:branch`; the shim refuses endpoints with
those placeholders rather than guessing what gh will send. Write arguments
must be UTF-8 with valid percent escapes. Requests whose arguments do not
establish a read are checked as writes. For all commands and shim preflight
reads, unset `GH_HOST` or set it to a bare hostname. `gh api --hostname` also
takes a bare hostname, not a URL, path, query, fragment, or user information.
Noncanonical GraphQL endpoints such as `graphql.json` are refused rather than
treated as generic REST endpoints.

Checks API check-run and check-suite rerequests are refused even with operator
bypass: the shim cannot verify the head repository for those operations. The
same applies to GraphQL check rerun and rerequest mutations. GraphQL requests
that would run under native `gh` must provide inspectable inline query fields;
files, stdin, and other opaque payloads cannot rule out a check rerequest. For
same-repository Actions runs,
use `gh run rerun` or an Actions REST rerun endpoint.

`secret list` is an audited operator read: it requires
`GH_SHIM_BYPASS=operator`. It never returns secret values. Select a repository with `-R OWNER/REPO` or let the shim use `GH_REPO`
or the current checkout's GitHub origin. The `--app` choices are `actions`,
`dependabot`, and `codespaces`; `--json` accepts `name` and `updatedAt`.
Organization, user, and environment scopes are refused.

Deployment environment writes require the audited operator bypass, even for unbound repositories. PUT an environment or POST a
deployment branch/tag policy by naming an explicit GitHub repository and one
environment path segment. Supply the API body as `--input -` or as `-f`/`-F`
fields, not both. File-based input and extra options are refused. Field-free
GETs and previously declared operations keep their existing routing. An
undeclared write to an environment or its subresources, or `secret delete`
with an environment selector, cannot use the generic unbound bypass.

For `secret set NAME --env ENV`, select the repository with `-R OWNER/REPO`
or use the current repository. Pipe or redirect the value into stdin;
interactive input, `--body`/`-b`, `--env-file`, and other scopes and options
are refused. The shim sends stdin directly to upstream gh and suppresses its
output; the exit status still reports success or failure. The audit identifies
the repository, environment, and secret name, not the value.

`variable set NAME` is an audited operator action. Supply a nonempty `--body`
or `-b` value, or pass the value on stdin from a pipe or file. `variable list`
is a read and does not need the operator bypass or add an audit line. Both
require a GitHub repository (use `-R OWNER/REPO`
or the current repository), and may use `--env ENV`. Organization and user
scopes, bulk files, and `variable delete` are not admitted by these rows.
The `variable set` audit records the repository, optional environment, and
variable name, not the value. These commands are available in the main session,
not in shells launched for delegated workers.

The schema requires a non-empty `platform` list on tuples and API rules alike, so
no row is OS-neutral. The list declares every row for `macos`, `linux`
and `windows`, except the reads of workers, which exist on `macos` and `linux`
only. Where it declares no row for a system, the shim refuses every bot and administration command there as
unclassified or unbound and sends nothing. Only the safe commands above run,
under the person's login.

## The v14 rows

Both are the same authority class as `issue comment` and `issue close`: public
speech under the bot identity that creates no authority and lands no code.

### `issue create`

Declared with the `fields-only` argv form, because a create names no target that
exists yet — the issue has no number until it exists, so the declaration carries
body fields and an empty target.

Admitted: `--title`, `--body`, `--body-file` (including the stdin spelling `-`),
`--label` once per label, and `--repo`. Repeated labels are collected into
GitHub's plural `labels` field.

Refused with `gh_shim_unsupported_flag` (exit 86, nothing sent, refused while
argv is read): `--assignee`, `--milestone`, `--project`, `--web`, `--template`,
`--recover`. Assignment, milestones and projects hand out work rather than
speak; the rest need an interactive terminal the governed seam cannot reproduce.
Short spellings of the refused flags are not admitted either — they refuse as
`gh_shim_unclassified`, also without sending anything.

A missing `--title` is upstream's error to report, not the shim's: `gh issue
create` already fails with its own text, and relaying that is more useful than a
second refusal invented here.

### `api` PATCH `/repos/*/*/issues/comments/*`

The id-addressed comment edit behind `edit(issue://N/comments/K)`, which refused
before v14 because no PATCH rule existed.

The endpoint carries the target (repository and comment id) and the row is
body-only: the shim parses the payload itself — a JSON object behind `--input`,
including the stdin spelling `-`, or a single `body` field — and forwards only
the field it recognized, rather than handing the holder bytes it never read. A
payload carrying anything besides `body` is not the declared request. Any other
flag is refused, because a governed route never runs upstream `gh` and silently
dropping a flag would change what the caller asked for.

Ownership is the route holder's check: the comment's author must be the calling
seat's bot. PATCH on any other path — including `/repos/*/*/issues/*`, the issue
itself — is not admitted by this row, and every other PATCH stays as v13 has it.

## The v16 row: `pr create`

Bots may open pull requests. Opening one proposes a change under the bot
identity and lands nothing, so it is speech, the same class as `issue create`;
merging stays operator-only on the admin `pr merge` row.

Declared `fields-only` (a pull request has no number until it exists) with the
body fields `title`, `body`, `base`, `head`, `draft`, in that order. The shim
reads only that exact declaration; a row naming other fields refuses.
The request travels in the same envelope as `issue create`:
`{"action":"pr create","target":{},"body":{"title","body","base","head","draft"}}`
plus the repository, which Plexus checks against the bot's binding.

Admitted: `--title`/`-t`, `--body`/`-b`, `--body-file`/`-F` (read by the shim,
including the stdin spelling `-`, and sent as text), `--base`/`-B`,
`--head`/`-H`, `--draft`/`-d` (sent as a boolean, `false` when absent), and
`--repo`/`-R`. Each value flag may appear once.

`--base`, `--head` and `--title` are required on the governed path and refuse
as `gh_shim_unclassified` when missing or empty. Upstream `gh` would default the
base to the repository's default branch and the head to the local branch, or
prompt; the shim can look up neither and does not guess.

The head must be a branch of the target repository. A cross-repository head
(`owner:branch`) refuses as `gh_shim_unsupported_flag` before anything is sent.
Whether the head branch exists is GitHub's check: its refusal (for example a
422 for an invalid `head`) comes back from Plexus as a `gh_shim_seam_refusal`
carrying Plexus's code verbatim, and is not retried or handed to upstream `gh`.

Refused with `gh_shim_unsupported_flag` (exit 86, nothing sent): `--assignee`,
`--reviewer`, `--label`, `--milestone`, `--project` (and their short forms `-a`,
`-r`, `-l`, `-m`, `-p`), `--fill`/`-f`, `--fill-first`, `--fill-verbose`,
`--web`/`-w`, `--editor`/`-e`, `--template`/`-T`, `--recover`, `--dry-run`, and
`--no-maintainer-edit`. Any other flag or a positional argument refuses as
`gh_shim_unclassified`. On success the shim prints the new pull request's URL,
as `gh pr create` does.

## The v19 rows

`pr ready` changes a pull request's public state as the calling session's bot,
like `pr close` and `pr reopen`; it never uses the operator's credentials on the
bound-repository path, even with the bypass set. It requires a bot-bound target
and a session that delegates its bot identity. `--undo` marks the pull request as
a draft again. The governed form takes one pull request positional and optional
`--repo`/`-R`, plus the boolean `--undo`; other flags are refused. As with the
other thread-state verbs, a missing positional is refused rather than guessing
from the current branch.

The canonicalization is `argv_forms: ["target-and-state"]`,
`target_fields: ["number"]`, `body_fields: ["undo"]`. The daemon receives the
thread-state wire shape with `verb: "pr ready"`, `repository`, `number`, and
`undo: false` by default or `undo: true` for `--undo`, alongside the usual
schema, manifest-version, rung and metadata fields. The relay preserves the
request and the caller's scoped identity.

A repository's private security reports are read and changed only as
administration under `GH_SHIM_BYPASS=operator`, and the shim records each use
before the command runs:
`gh api repos/OWNER/REPO/security-advisories` (GET) and
`gh api repos/OWNER/REPO/security-advisories/GHSA-xxxx-xxxx-xxxx` (GET or PATCH).
Reading counts too, because a report can describe a hole that isn't fixed yet.
Nothing else on these endpoints runs, also not with the bypass: no other method
(a field without `--method` makes a POST), no request for a CVE number, no other
spelling of the path, no full address, no `--hostname`, and no header except
`Accept` and `X-GitHub-Api-Version`. The shim sends the request to `github.com`.

Without the bypass the refusal says the way out first:

```text
gh-shim: This GitHub command is not a bot operation. If it should run as the operator, run it again with GH_SHIM_BYPASS=operator; the shim records that use. gh_shim_admin_tier: `api:GET:/repos/*/*/security-advisories` runs under the operator's identity, not the bot's.
```

A comment on an issue or pull request is deleted as bot speech on a repository
with a bot: `gh api -X DELETE repos/OWNER/REPO/issues/comments/ID` or
`gh api -X DELETE repos/OWNER/REPO/pulls/comments/ID` (`ID` digits) sends the
`api:DELETE:/repos/*/*/issues/comments/*` or `api:DELETE:/repos/*/*/pulls/comments/*`
request (`comment_id` in `target` only, actions `comment_delete` and
`review_comment_delete`). It is for removing a harmful comment, such as one
that tells readers to paste and run malware. It deletes only comments of
strangers: the author is a person's `User` account (never a bot's), with
`author_association` `NONE`, `FIRST_TIMER` or `FIRST_TIME_CONTRIBUTOR`, and
collaborator `permission` and `role_name` both `read` or both `none` — never a
member's. At most ten per bot in 24 hours. Service Connections checks this right
before deleting and saves the text. A completed deletion prints one JSON object
with `deleted` and `comment` (the saved text). A refusal prints the service's own
sentence with its code (`comment_author_has_ties`, `deletion_limit_reached`, or
`not_present` when the comment is already gone); a bot without the permission or
a Service Connections that doesn't know the action yet gives today's
missing-permission or unknown-action sentence. On `outcome_unknown` nobody knows
whether the comment is gone: the shim says so, exits 87, and still prints the
saved `comment`; `comment` is printed whenever the reply has one. Deleting a
comment cannot be undone, so save its text before deleting it (Service
Connections also keeps it in its 30-day receipt). A warning for readers is a
separate comment (`gh issue comment` or `gh pr comment`), not part of the
deletion. A worker never deletes a comment.

With `GH_SHIM_BYPASS=operator` the same two commands stay the operator form, for
repositories without a bot as well as for running a deletion under your own
login on `github.com`, with the audit line first. On a repository without a bot
and without the variable, the deletion refuses with `gh_shim_unbound_target`
and names `GH_SHIM_BYPASS=operator` as the way out. Only the strict spelling of
these two comment endpoints runs on the operator path: no field or `--input`,
no query string, no `--hostname`, and no header except `Accept` and
`X-GitHub-Api-Version`. Every other DELETE (a comment list, a reaction, a commit
comment, an issue, a label, or a review) keeps its earlier route and its earlier
answer.

`repo rename`, `repo create`, and the PUT/DELETE private vulnerability reporting
setting run only as administration under `GH_SHIM_BYPASS=operator`, with the audit
synced before upstream execution. A new repository cannot already be bot-bound:
`repo create` therefore takes the existing account-write refusal and audited
operator bypass, including from a bound checkout. There is no unapproved create
exception. These commands do not enter the bot-speech relay.

Before an operator-bypassed `repo rename`, the shim checks the existing target
repository using the real `gh` and the operator's login: `-R`/`--repo` wins,
otherwise `gh` selects the current repository (including `GH_REPO`). It reads
one recursive tree of the default branch and only fetches workflow blobs from
that tree. Any `action.yml` or `action.yaml` anywhere, or a direct
`.github/workflows/*.yml`/`*.yaml` file whose parsed YAML `on` includes
`workflow_call`, refuses the rename with exit 86 and `gh_shim_rename_published`.
The refusal names up to five paths and the total count. GitHub does not redirect
other repositories' `uses: owner/repo[/path]@ref` or reusable-workflow references
after a rename, so those workflows would silently break.

The check fails closed with exit 86 and `gh_shim_rename_unverified` on API errors,
an incomplete/truncated tree, a missing default branch, invalid or uninspectable
workflow YAML (including trigger aliases, anchors or merged mappings), or a
limit: 15 seconds for the whole check, 128 workflow files, 16 MiB for tree output
and 1 MiB per workflow. The operator can explicitly accept the risk with
`GH_SHIM_RENAME_PUBLISHED=allow` alongside `GH_SHIM_BYPASS=operator`; only the exact
value `allow` enables the override, which still runs this bounded inspection but
never refuses the rename based on its result. The synced `operator-bypass.jsonl`
line records `rename_published_override: "allow"`
and the full sorted `published_paths` list, including an empty array when the
inspection succeeds without finding any. If inspection fails or times out, it
records `published_paths: null` and the reason in `published_paths_unverified`.
This guard does not change other administration verbs.

`workflow disable` and `workflow enable` take the same operator gate, for the
same reason `run cancel` does: a workflow that keeps refusing every attempt
otherwise piles up failed runs with no way to stop it short of a token only the
operator holds. Switching one off is repository administration, not speech, so
neither verb enters the bot-speech relay and both record the usual
operator-attributed audit line before upstream `gh` runs. The real flags are the
workflow name or id positional and `--repo`/`-R`; the shim models no flags for
these rows, exactly as for `run cancel`, so a flag these verbs do not have is
forwarded unchanged and refused by upstream `gh`'s own argument parser before it
makes any request. `workflow view`/`workflow list` stay mechanical reads.

The API setting matches exactly `/repos/<owner>/<repo>/private-vulnerability-reporting`
(with or without the leading slash in argv). Neither nested or neighbouring
paths nor POST/PATCH inherit its allowance. Field-free GET remains a mechanical
read.

## The v33 rows: workflow runs

A repository's bot can cancel a workflow run, run it again, and start a
workflow, without the operator bypass. The raw endpoints
`.../actions/runs/ID/cancel`, `force-cancel`, `rerun` and `rerun-failed-jobs`,
`.../actions/jobs/ID/rerun` and `.../actions/workflows/FILE_OR_ID/dispatches`
build the same requests as the commands.

- `gh run cancel` takes one run ID or a run URL
  (`https://github.com/OWNER/REPO/actions/runs/123`), and `--force`.
- `gh run rerun` takes a run the same way, or `--job` with a job ID, and
  `--debug`. `--failed` goes with a run only.
- A bot can't rerun a run whose code comes from a fork. Service Connections
  checks that right before it sends, and the shim shows `run_from_a_fork`. The
  shim's own check, described above, covers only reruns as the person.
- `gh workflow run` takes a workflow's file name or number, `--ref`, and inputs
  from `-f`/`--raw-field`, `-F`/`--field` or `--json` on standard input. `--ref`
  is required because the shim can't look up the default branch, and the name in
  a workflow file isn't accepted because the shim can't look that up either.
  Service Connections takes at most 25 inputs with 65,535 bytes.
- A command without a run or a workflow, for which `gh` would ask in a terminal,
  is refused.
- Success prints what `gh` prints. Outside a terminal `gh run rerun` prints
  nothing, and `gh workflow run` the URL of the run, or nothing when GitHub
  names none.

With `GH_SHIM_BYPASS=operator` the commands run as the person with an audit
line, as before. In a repository with a bot the bypass doesn't apply to the raw
endpoints, as before.

## Operator label rows (v14)

Maintainers running the shared design gate put `design-approved` on issues and
`trivial` on pull requests, and create those labels where a repository lacks
them. Labels are repository administration, not bot speech, so these rows run
under the operator's own `gh` with `GH_SHIM_BYPASS=operator`, like `pr merge`.
The list has `issue edit` in the governed tier, `pr edit` and `label create` in the
admin tier.

Upstream `gh` runs the whole argv, so every argument outside a row refuses by
name (exit 86, nothing sent, no audit line), even beside an admitted flag: a
title, body or reviewer change riding along with a label would otherwise run
under the operator's identity without being recorded. The refusal names the
flag without echoing its value. The audit line is appended and synced before
upstream `gh` is spawned, so an attempt that dies mid-call is still on record.

### `issue edit` and `pr edit`, labels only

Admitted, and nothing else: `--add-label` and `--remove-label` (`--flag value`
or `--flag=value`, comma-separated labels, repeatable), `--repo`/`-R`, and
exactly one positional — an issue number or `https://github.com/<o>/<r>/issues/<n>`
URL for `issue edit`, a pull request number or
`https://github.com/<o>/<r>/pull/<n>` URL for `pr edit`. At least one label flag
is required. A branch name is not admitted for `pr edit`: the audit line records
the number that changed. `pr edit` works on any pull request, not only the
bot's own.

Audit line: `{as_of_unix_secs, tuple, repository, issue_number, labels_added,
labels_removed}` for `issue edit`, and the same with `pr_number` in place of
`issue_number` for `pr edit`.

Without the bypass `issue edit` stays on the governed own-issue route, and
`pr edit` has no bot-speech route: it refuses as `gh_shim_unclassified`.

### `label create`

Admitted, and nothing else (the flags `gh label create --help` lists): one
positional, the label name; `--color`/`-c` and `--description`/`-d` with a value;
`--force`/`-f`; `--repo`/`-R`. A second positional or any other flag refuses.

Audit line: `{as_of_unix_secs, tuple: "label create", repository, label, color}`;
`color` is `null` when none was given and upstream picks one.

Without the bypass it refuses as `gh_shim_unclassified`. `label delete` and
`label edit` stay undeclared.

## Worker broker security boundary and GET query contract

Worker reads use a command-scoped bearer at a dedicated Unix socket. This
boundary separates **independently jailed commands**; it does not isolate an
unsandboxed process owned by the same user. Such a process can read a mode-0600
capability file and use its matching endpoint. The host and other unsandboxed
same-user processes are trusted. Processes within an authorized command may
intentionally delegate its read capability until command revocation. Neither a
particular `gh` executable nor process ancestry is authenticated by the bearer.

The daemon derives the command identity, live scope and repository binding; it
admits only session-context lookup and the typed governed read operation. The
worker's copy of the owners is not daemon authority, and the daemon checks the
list in force itself before serving reads.

Only the worker broker's `github.repo.get` query map has the following closed
key set. Existing operator/head execution paths retain their current behavior.

- Pagination: `page`, `per_page`.
- Native content/run reads: `ref`, `branch`, `head_sha`, `event`, `actor`, `status`,
  `check_suite_id`.
- Repository REST filters: `state`, `labels`, `milestone`, `assignee`, `creator`,
  `mentioned`, `since`, `sort`, `direction`, `base`, `head`, `path`, `sha`.

At most 16 pairs are permitted; each decoded value is at most 4096 UTF-8 bytes
and must contain no control characters. Unknown keys, including `q`, `query`,
`url`, `method`, and header-like keys, are refused before upstream work with a
typed refusal naming the key and listing the allowed keys. Dedicated search
requests still accept an unqualified search term; repository/organization/user
qualifiers, boolean operators and parentheses remain forbidden there. A GET
request cannot substitute a GraphQL endpoint.

Revocation invalidates the registry grant and closes the endpoint and its
connections. Production relay operations own cancellation-safe, bounded route
cleanup rather than relying on a canceled client's future to release a lease.
Endpoint ownership records and generation locks live outside worker-writable
scratch; startup reclaims endpoints of dead generations without PID-based
ownership guesses or deleting a live replacement.

On Linux, pathname AF_UNIX connection itself is not restricted by the deployed
Landlock ABI, so capability-file isolation is essential. A separately jailed
command can also consume another command's **pre-authentication** socket slots
without learning its capability. Per-endpoint/global caps and short frame
read deadlines bound the resources, but repeated connections can still starve
reads. This is a known availability limit, not cross-command read authority.

Worker GET paths are decoded exactly once before policy checks. Encoded GraphQL,
malformed/double encoding, dot segments and control characters are refused. A
slash-containing branch, commit or release-tag reference remains encoded as
`%2F` in its designated single endpoint segment; other encoded slashes cannot
change endpoint structure. AFT forwards the canonical checked path, not the
caller's alternate spelling. This worker-only rule does not alter existing
head/operator path behavior.

Query pairs are sent to the upstream provider as typed JSON strings; AFT does not
construct the final GitHub URL and does not attest the downstream URL encoder.
Worker GET values therefore refuse `&`, `=`, `#` and percent escapes as well as
control characters. This prevents a value such as `state=open&x=y` from reaching
that boundary as an extra or truncated parameter. Existing head/operator query
values retain their previous behavior.

### Regression labels and their actual scope

Two test names changed between the earlier broker implementation and its
lifecycle fixes; a third payload name was left stale and is corrected now:

- `gh_shim_broker_revocation_discards_in_flight_reply` became
  `gh_shim_broker_revocation_during_lookup_refuses_before_upstream`: the original
  case revokes during lookup and requires **zero** upstream calls. Its old name
  was reused for a separately added test with one held upstream call and a
  post-revocation discarded result; that is not a third historical rename.
- `worker_gh_read_t10_cancel_midflight_discards_the_upstream_reply` became
  `worker_gh_read_t10_cancel_midflight_terminates_reader_without_output`: it kills
  the reader and observes no output. Independent broker suppression is proved
  by `worker_gh_read_revocation_suppresses_reply_to_surviving_observer` instead.
- `task_store_paths_are_denied_while_held_payload_fd_remains_readable` now becomes
  `task_store_paths_are_denied_while_explicit_stdin_remains_readable`: approved
  payload bytes arrive deliberately through stdin while sibling-store reads
  are denied. It does not claim arbitrary high-descriptor inheritance.
