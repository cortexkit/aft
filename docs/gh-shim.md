# gh routing shim: declared rows

The shim classifies each `gh` invocation against a list of commands and routes
it by authority class. Which list that is depends on who decides which bot a
repository belongs to:

- **Service Connections decides** (it offers
  `plexus:github.bindings-authority/v1`): the list built into AFT counts, on
  every computer. A signed list has no effect then, whether it is missing, valid
  or damaged.
- **Otherwise** the signed `gh-routing-manifest` counts, with the owners it
  names. A row is only live when BOTH the signed manifest declares it AND this
  build's classifier allowlist admits it at that manifest version, so a signed
  artifact alone cannot widen what the shim will speak.

The user-only setting `github.shim` in `aft.jsonc` has three states:

- **Not set:** the shim governs only repositories that have a bot. Everywhere
  else `gh` works as if AFT were not there. See
  [Without a setting](#without-a-setting).
- **`true`:** the shim governs every repository. A bot command is refused where
  no bot is connected.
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

Four limits remain:

- Until AFT has its first answer from Service Connections, commands run under
  your own GitHub login.
- A shell that started before the first bot was connected has no shim until it
  ends.
- A write that names a renamed or transferred repository by a former name is
  looked up on GitHub, at most once a day for each name, and goes to the bot
  under today's name. If GitHub doesn't answer, the write is refused.
- The shim sees only the command line. What an extension sends to GitHub by
  itself outside a checkout with a bot goes out under your own login.

A shell or tool that AFT marks as a worker's never runs `gh` under your login. It
reads and writes only as the bot. `gh auth git-credential` works when git calls
it.

## The built-in list

The list is `crates/aft-github/src/gh_shim/command_list.json`. It has the
format of the signed manifest without repositories, a version, a date and a
signature: commands by class, `gh api` rules, the argument shape of each bot
command, and the reads of workers. It is the same on every computer, so it names
no repository, login or person. A new command for bots comes with an AFT update.

A computer without a signed list learns at the first shell start with the shim
switched on whether Service Connections decides. While no answer comes, a shell
start asks again at most once a minute. The daemon remembers a positive answer
across restarts. An empty list of bots is a full answer: no repository has a bot.
A refused or missing answer is not: AFT keeps the last list, and without one it
refuses every write that a bot might own.

A shell's start saves the list it started under. A bot write is sent only if
that list and the list in force both give the command to the bot. A saved
built-in list is known by the digest of its bytes. It has no version that must
rise and is not in the ledger of signed lists in `aft.db`, so an update of AFT,
the way back to an older AFT and another update do not stop a running command
because of a number. An AFT from before the built-in list can read such a record
but not check it; it asks to start the command again.

If who decides changes while a shell runs, the same rule applies across both
kinds of list. The bot, too, must still be the one the shell started with.

## Signing root

This section applies while the signed list decides.

The shim verifies lists only against this installation's policy root. The
operator pins the vault's signing root with `ck policy-root set --vault-key
<id>` and applies the printed digest with `ck config apply <digest>`. AFT starts
fetching policy after a route configured to enable the shim binds. That
includes per-client overrides such as `harnesses.opencode.github.shim`.
If a live settings update enables the shim on an already-bound route, the
next enabled shell launch starts fetching instead. Until then AFT does not
poll the pin or create policy state. AFT reads the pin before activating a
new list and every five minutes. The AFT relay, worker broker and speech
verifier use the pin in memory, never the cached pin on disk. Each new shell
gets the current key ID, public key and generation from AFT. The shim checks
them against `trust-root.json` beside the list. The cached key must also be the
current key in `trust-root-generation.json`, and must not be superseded or
retired there. This closes trust on a recorded rotation or clear even if the
old pin file is left behind. A worker shell gets a private copy of the list,
pin and generation record from AFT. There is no built-in signing key or
fallback key. The file is owner-only on Unix. On Windows it inherits the state
directory's ACL, so keep that directory private; there is no worker copy.

The filter prevents accidental writes under the person's GitHub login. It
doesn't protect against a shell that sets its own environment variables or
chooses to run the real `gh` directly. The key AFT gives a new shell keeps
another agent from replacing that shell's trust merely by changing shared
files. The AFT relay and worker broker still verify policy independently.

A root change makes lists signed by the retired key unusable. The vault must
publish a newer list signed by the new root before governed writes can resume.
AFT fetches the current list again when the generation changes. If the daemon
clears the pin, AFT removes the trust file. If refreshes fail, AFT and the shim
stop trusting a pin 15 minutes after AFT last read it from the daemon. Relaunch
a shell that started before the first pin arrived or before a rotation to
get the current key and generation. A worker shell's copy
of `trust-root.json` is made at launch and does not refresh; start a new
worker shell when that copy expires.
A shell AFT started with the shim enabled refuses writes without a verified
list, even before the first pin arrives. A list, a trust file, or a record of
a previous pin or accepted list also prevents fallback to the person's login.
For a direct `aft gh-shim` invocation with no launch marker or such files,
commands pass through only when the shim can rule out a daemon that handles
governed GitHub writes, as on a standalone install.

Commit attribution is separate. In `git.co_author: "auto"` mode, the Git
hook uses the committing agent's GitHub identity from Entorhinal, not the bot
bound to the repository in the list. For a worker, the daemon's parent link
must identify exactly one active head session that AFT can see. If the daemon
also names a sponsoring agent for the worker or a program it runs, that name
must agree with the head's identity. Auto attribution requires a shell launched
through a route where
the daemon identifies the agent and that agent has a GitHub identity in
Entorhinal. It does not require a verified list. A standalone shell, or one
launched without a daemon-stamped agent identity, gets no automatic trailer.
Start a new shell after upgrading to pick up the new hook environment.

## Shim status

`gh --status` prints one JSON document from local shim state, including
`cached_manifest` and `last_rung`. `cached_manifest.pinned_trust_root_key_id`
replaces `cached_manifest.compiled_trust_set_key_ids`. It reports the cached
pin only when it matches the key and generation AFT gave the shell at launch
and is fresh. `verified_by_key_id`
is unchanged and reports the key that verified the list.
While the built-in list decides, `cached_manifest.state` is `built_in` and the
other fields of `cached_manifest` are empty; `shim_version` names the AFT version
the list came with.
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
in force must also declare `graphql resolvereviewthread` or `graphql
unresolvereviewthread` as governed on this system (v22 and later on a signed
list; both are in the built-in list).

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

The same bypass works while the built-in list decides (no signed command list),
including in automatic mode (`github.shim` unset): when the target repository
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
`GH_SHIM_BYPASS` does not apply to undeclared invocations). Through the full
command entry point it falls under the unbound-write rules below, because a
GraphQL document outside the admitted form is read as an endpoint outside
`/repos/<owner>/<repo>`: without the bypass it refuses as `gh_shim_unbound_target`
(which already names the operator bypass), and with the bypass it runs through
the existing unbound audited bypass recorded as `api:POST:/graphql`, exactly
as before. A list that does not declare the row (such as a signed manifest
older than v22) likewise keeps its existing rule. Workers can never use this
bypass, and a shell holding bot credentials is refused before audit or
execution as described above.

## Commands on repositories no bot is bound to

A command aimed at a repository without a bot cannot be
bot speech, and upstream `gh` would run it under the operator's own login.
Unless it is known to be safe (below), such a command is refused with
`gh_shim_unbound_target` (exit 86, nothing sent) unless
`GH_SHIM_BYPASS=operator` is set. For example:

```text
gh-shim: gh_shim_unbound_target: `issue comment` targets earendil-works/pi, which is not a bot-bound repository (the signed gh routing manifest binds no bot to it); bot speech is not possible there, and upstream gh would run it under the operator's own login. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.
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
  `status`, `org list`, `gist` `list`/`view`, `variable get`,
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
operator bypass. With a list in force, commands that print the token are
refused with `gh_shim_operator_credentials` (exit 86, nothing sent) unless the
operator approves the bypass:

```text
gh-shim: gh_shim_operator_credentials: `auth token` prints the operator's GitHub token into this agent's session, and with it an agent could call the GitHub API directly, around the shim. The operator can approve it: re-run with GH_SHIM_BYPASS=operator, and the shim records an operator-attributed audit line.
```

With the bypass the command runs after an audit line
`{as_of_unix_secs, tuple: "auth token", repository: null}`.

**`gh auth status`.** Without a token flag, and while the built-in list
decides or a signed routing manifest is installed, the shim answers `gh auth status` itself, from local
state only: it runs neither the real `gh` nor a governance probe. The answer
names the repository resolved from the working directory (or `GH_REPO`), the
bot identity governed writes use there (or that the repository is unbound, so
writes are refused unless the operator bypass applies), the list in force (the
built-in one with its AFT version, or the manifest version and whether it
verified), and whether governed routing is ready, from the last
recorded rung. It exits 0 when governed writes work in that repository and 1
otherwise, with one `Governed writes unavailable: <reason>` line per reason,
mirroring upstream `gh`'s not-logged-in status. Only `--hostname github.com`
(`-h`) is accepted; other flags are refused by name. With no list in force, or with `github.shim` turned off, `gh auth status` passes through to
the real `gh` unchanged and reports the operator's own login.

**What the target is.** The same resolver the governed rows use: `--repo`/`-R`,
a thread URL, a `gh repo` subcommand's repository positional (`gh repo delete
owner/name`), a `/repos/<owner>/<name>` endpoint, `GH_REPO`, then the working
directory's `origin`. When that target is bound, the governed path applies
unchanged, and the bypass there still reaches only manifest-declared
administration. A command that is not bot speech, run from inside a bound
checkout, also stays on the governed path whatever it names, as before. On a
bound target the bypass reaches manifest-declared administration and the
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

The check needs the built-in list in force or a verified signed manifest to
compare against. Without one (no
manifest installed, or one that never verified) nothing is bound and the shim
may pass commands through subject to the native command guards. An installed
manifest that fails validation after an earlier one verified (a regressed
manifest) already refuses every
command that is not a read. Destructive forms keep their own refusal, and
`github.shim: false` turns the whole shim off.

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

The **Since** column names the minimum signed manifest version unless noted. The
built-in list has every row, except those refused as destructive.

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
| `workflow run`, `run rerun` | ADMINISTRATION (until v32) | v10 |
| `api` POST `/repos/*/*/actions/runs/*/approve` | ADMINISTRATION (fork-run safety check) | v30 |
| `secret list` (repository scope, names and update dates only) | ADMINISTRATION (operator read) | v30 |
| `api` PUT `/repos/*/*/environments/*` | ADMINISTRATION | v30 |
| `api` POST `/repos/*/*/environments/*/deployment-branch-policies` | ADMINISTRATION | v30 |
| `secret set NAME --env ENV` (repository scope, value from stdin) | ADMINISTRATION | v30 |
| `variable set NAME` (repository or repository environment scope) | ADMINISTRATION | v30 |
| `variable list` (repository or repository environment scope) | MECHANICAL | v30 |
| `run cancel` (including `--force`) | ADMINISTRATION-AS-OPERATOR (until v32) | v15 |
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

In the built-in list and from v33 on, `run cancel`, `run rerun` and `workflow
run` belong to the bot; see [the v33 rows](#the-v33-rows-workflow-runs). In older signed lists
`run cancel` uses the same operator gate as `run rerun`: without
`GH_SHIM_BYPASS=operator` it returns `gh_shim_admin_tier`; with the bypass
it appends and syncs the audit before upstream execution. Hung CI runs can
otherwise hold a seat until GitHub's timeout. `--force` is allowed because it
only changes the single selected run's cancellation endpoint to `force-cancel`,
not the scope of the operation (checked against gh 2.93.0 help and source).
Neither rerun nor cancel belongs in the unbound safe-read list: the existing
unbound-write refusal and audited bypass apply unchanged. The signed manifest
must declare cancellation at v15 or later on the bound-repository path; older
manifests retain their existing behavior. Code availability is not activation:
the credential-custody owner (CKCRED) signs the exact unsigned payload bytes for
an envelope-version-2 manifest, and the Subconscious daemon owner (SUBC)
coordinates placement. Production payloads and signing handoffs stay
outside git in `.alfonso/ceremonies/gh-routing-manifest-v15/`, never in public
docs or test fixtures. Prepare the payload from the trusted production v13
envelope with `python3 scripts/prepare-gh-shim-v15.py /path/to/v13-envelope.json`;
the script prints its SHA-256 and defaults to that private ceremony directory.
An optional second argument selects another output path. Verify the printed hash
before signing, and do not re-serialize the payload after signing.

Use `gh api --method POST repos/OWNER/REPO/actions/runs/ID/approve` for fork-run
approval. `-X POST` also works; put `api` first and omit all other flags. The
enabled shim requires `GH_SHIM_BYPASS=operator` and a signed v30 or newer
manifest declaring the row, even for repositories without a bot binding.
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
`admin:org`). These internal reads do not need additional signed manifest rows.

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

`secret list` is an audited operator read: it requires `GH_SHIM_BYPASS=operator`
and a signed v30 or newer manifest declaring the row. It never returns secret
values. Select a repository with `-R OWNER/REPO` or let the shim use `GH_REPO`
or the current checkout's GitHub origin. The `--app` choices are `actions`,
`dependabot`, and `codespaces`; `--json` accepts `name` and `updatedAt`.
Organization, user, and environment scopes are refused.

Deployment environment writes require the signed v30 rows and the audited
operator bypass, even for unbound repositories. PUT an environment or POST a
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
require a signed v30 or newer manifest, a GitHub repository (use `-R OWNER/REPO`
or the current repository), and may use `--env ENV`. Organization and user
scopes, bulk files, and `variable delete` are not admitted by these rows.
The `variable set` audit records the repository, optional environment, and
variable name, not the value. These commands are available in the main session,
not in shells launched for delegated workers.

The schema requires a non-empty `platform` list on tuples and API rules alike, so
no row is OS-neutral. The built-in list declares every row for `macos`, `linux`
and `windows`, except the reads of workers, which exist on `macos` and `linux`
only. The signed lists declare `macos` and `linux`. Where a list declares no row
for a system, the shim refuses every bot and administration command there as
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
merging stays operator-only on the admin `pr merge` row. The manifest must
declare `pr create` at v16 or later: under v15 and earlier it refuses as
`gh_shim_unclassified` (undeclared), even if an older manifest carries the row.

Declared `fields-only` (a pull request has no number until it exists) with the
body fields `title`, `body`, `base`, `head`, `draft`, in that order. The shim
reads only that exact declaration; a signed row naming other fields refuses.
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

Prepare the unsigned payload from the unsigned v15 bytes with
`python3 scripts/prepare-gh-shim-v16.py /path/to/unsigned-v15.json`; it writes
to `.alfonso/ceremonies/gh-routing-manifest-v16/` by default and prints the
SHA-256. It adds the one row and its canonicalization and keeps every other
byte of v15.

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
request and the caller's scoped identity; the GitHub route holder must support
this verb and boolean before activation.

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
This guard does not change other administration verbs or the v19 manifest.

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

Older manifests refuse both verbs as `gh_shim_unclassified`, whatever the
bypass says: the declaration and the code-side review are each version-gated at
v19.

The API setting matches exactly `/repos/<owner>/<repo>/private-vulnerability-reporting`
(with or without the leading slash in argv). Neither nested or neighbouring
paths nor POST/PATCH inherit its allowance. Field-free GET remains a mechanical
read. Both the tuple declarations and these API write rules require manifest
version 19 or later; adding code does not activate them.

The exact additive JSON fields are recorded in the synthetic
`crates/aft/tests/fixtures/gh_shim/v19-additions.json` fixture: append the rows to
the corresponding arrays of the trusted unsigned v18 payload, add the
`canonicalization["pr ready"]` entry, and set `manifest_version` to `19`.
Preserve all existing declarations and bindings. The fixture is an additions
fragment, not a complete production manifest and not signing material. CKCRED
signs the exact UTF-8 bytes of the complete reviewed unsigned payload; envelope
version 2 carries the complete payload verbatim as a JSON string in
`manifest_bytes` and the base64-encoded Ed25519 signature in `signature`. Do not
re-serialize after signing. No signed envelope, production identity, or activation
artifact is part of this change.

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
Each row is live only when the signed manifest declares its tuple at v14 or
later: `issue edit` in the governed tier, `pr edit` and `label create` in the
admin tier. Under the deployed v13 manifest none of them exists and the argv
stays `gh_shim_unclassified`.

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
`pr edit` has no bot-speech route: it refuses as `gh_shim_unclassified`, as it
did before v14.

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
worker's copy of the owners or the signed manifest is not daemon authority, and
the daemon checks the list in force itself (a signed one must be v20 or later)
before serving reads.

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
