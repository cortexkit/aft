# Shell tool surface

AFT offers shell tools through CortexKit. A session's tool catalog is the source
of truth for the names and options that session can use. Model Runner sessions
get their tools from their role. Personal OpenCode 2 and Pi chats can also hide
AFT tools with `disabled_tools`. That does not turn off the app's own tools.

## Shell options

| Option | What it does |
|---|---|
| `command`, `timeout`, `workdir`, `description` | Run a command in the named working directory. `timeout` limits run time. |
| `compressed` | Set to `false` to see raw output. `bash.compress` controls compression from settings. |
| `wait`, `background` | Wait for a command or start it in the background. Long commands can move to the background on their own when background work is enabled. |
| `pty`, `ptyRows`, `ptyCols` | Run a command in a terminal and choose its size. A terminal command is a background task. |
| `escape_sandbox` | Ask to run outside the sandbox when the session can request that approval. |
| `runon` | Use Remote Builds when the route and settings permit it. |

AFT can rewrite simple shell commands to file tools when `bash.rewrite` is on.
In hashline mode, a read through an accepted `cat`, `head` or `tail` rewrite
can return the line tags that `edit` needs. Outline, zoom and search do not mint
those tags.

## Background commands

Use the companion tools that your catalog offers: `bash_status` shows a snapshot,
`bash_watch` waits for output or completion, `bash_write` sends terminal input,
and `bash_kill` stops a task. Don't poll status to wait for completion. The
session may receive a completion reminder instead.

In personal OpenCode 2 and Pi chats, a new message can end a shell wait without
ending the command. Set `bash.detach_on_user_message` to `false` to keep
waiting. This does not change how Model Runner sessions wait.

In a local POSIX shell, `cd $DIR` fails instead of going home if the unquoted
expansion supplies no folder, unless the command contains a literal bare `cd`
or defines its own `cd` function. When an `rm` path starts with an expansion
followed by `/`, AFT refuses it if an operand names `/`, a top-level folder,
the home folder, or an ancestor of the home folder.

See the [tool reference](tools.md#bash) for shell calls and the
[module settings](module/aft.md#settings) for configuration.
