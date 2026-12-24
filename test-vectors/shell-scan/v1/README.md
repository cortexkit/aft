# shell-scan/v1

Requests and replies of AFT's management operation `shell.scan`. The page for
module authors is [docs/shell-scan.md](../../../docs/shell-scan.md).

`<case>.request.json` is the body of the request frame, `<case>.reply.json` the
body of the frame that answers it. The names are invented. Compare the replies
as JSON; the order of members has no meaning.

## The computer of the samples

The caller is a module, and the project of its route is `/home/ada/shop`.

- `/home/ada/shop` has `notes.txt`, `src/main.c` and `private/token.txt`.
- `/home/ada/shop/shared` is a link to `/home/ada/drafts`, which has `plan.txt`.
- `/home/ada/archive` has `old.log`. `/home/ada/vault` has `key.txt`.
- The person's AFT settings protect two folders with `/sandbox/read_deny`:
  `/home/ada/vault` and `/home/ada/shop/private`.

## Cases

| Case | What it shows |
|---|---|
| `plain` | A line that stays in the project |
| `two-parts` | Two commands in one line |
| `write-by-option` | An option names a file outside that is written |
| `redirect-outside` | A redirect writes outside |
| `cd-outside` | The line changes to a folder outside |
| `cwd-outside` | The line starts in a folder outside |
| `link-outside` | A link in the project leads outside |
| `wildcard-outside` | A wildcard outside: the reply has the folder, not the names in it |
| `unreadable` | Nobody can read what `eval "$CMD"` runs |
| `unknown-name` | One name is unknown, the other is still in the list |
| `protected` | A protected file outside the project |
| `protected-inside` | A protected file in the project |
| `too-many-parts` | More than 256 parts |
| `powershell` | A PowerShell line |
| `launcher` | A launcher starts a command, which has an entry of its own |
| `code-text` | A shell runs a fixed text |
| `launcher-in-launcher` | Launchers that start each other |
| `option-before-command` | An option stands between `git` and its command |
| `quoted-word` | `argv` has no quotes |
| `assignment-in-front` | `argv` has no `NAME=value` in front |
| `unknown-word` | `null` stands for the word that nobody knows |
| `one-part-unreadable` | One part isn't readable, both are in the list |
| `known-start` | Only the first folders of a path are known |
| `known-start-write` | The same for a relative path that is written |
| `known-start-process` | The same for a file of any process |
| `known-start-link` | A known start that is a link |
| `known-start-protected` | A known start that is protected |

## Refusals

| Case | What the caller did |
|---|---|
| `invalid-params` | Sent a member that `shell.scan` doesn't have |
| `command-too-long` | Sent a line of 65,537 bytes |
| `project-required` | Opened its route without a project folder |
| `busy` | Asked while two of its scans were running for 2 seconds |
| `shell-unsupported` | Asked on a Windows computer where `bash` has only `cmd.exe` |
| `route-not-admitted` | Is an MCP client. The reply is the body of an error frame. |

`crates/aft-subc/src/subc/shell_scan/tests.rs` replays the samples. To record
the replies again, run its tests with `UPDATE_AFT_SHELL_SCAN_VECTORS=1`, and
review each change.
