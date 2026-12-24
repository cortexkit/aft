# `shell.scan`: what a shell command would touch

Your module can ask AFT what a shell command would touch, before an agent runs
it. AFT reads the line with the same scanner that decides about its own `bash`
tool. It doesn't run the command, asks nobody and saves nothing.

Use it when your module has rules of its own, for example a `pre_tool` hook
that keeps one kind of agent inside its project. You don't need a second
scanner, and your rules see the same line in the same way as AFT.

**The answer is information, not permission.** AFT's own checks still run when
the command starts.

## Before you call it

- AFT's manifest declares the capability `shell-scan/v1`. Look for it, because
  an older AFT doesn't have the operation.
- Open a management route to the module `aft`. AFT accepts modules that the
  CortexKit service on this computer started, and the person's own apps. It
  refuses callers on another computer (`fed:`), MCP clients (`mcp:`) and callers
  that the service doesn't know.
- A route that AFT opens for your module serves `shell.scan` and nothing else.

### The project

The route decides which project is meant, so the request has no member for it.
AFT looks in this order:

1. **The scope of the route.** When you open the route with a scope, AFT takes
   the `workdir` that the service puts in the scope's stamp. Do this if you can.
2. **`project_root` in the identity of the route.** AFT reads it only when the
   route has no scope.

Both mean the same: the folder that counts as *inside*. It must be an absolute
path to a folder that exists. Without one, AFT answers `project_required`.

## Request

```json
{
  "op": "shell.scan",
  "params": {
    "command": "tar -cf /home/ada/archive/src.tar src",
    "cwd": "/home/ada/shop",
    "shell": "posix"
  }
}
```

| Member | Meaning |
|---|---|
| `command` | The line, at most 65,536 bytes. |
| `cwd` | Optional. The folder in which the line starts, as an absolute path. Default: the project folder. It can be outside the project. |
| `shell` | Optional. `posix` or `powershell`. Default: the shell that AFT's `bash` tool uses on this computer. |

AFT refuses a request with any other member.

## Reply

```json
{
  "op": "shell.scan",
  "status": "ok",
  "data": {
    "format": "shell-scan/v1",
    "shell": "posix",
    "project": "/home/ada/shop",
    "cwd": "/home/ada/shop",
    "readable": true,
    "commands": [{ "text": "tar -cf /home/ada/archive/src.tar src" }],
    "outside": [
      { "path": "/home/ada/archive/src.tar", "access": "write", "of": "path" }
    ],
    "unreadable": []
  }
}
```

**`project` and `cwd`** are the folders after AFT followed their links.

**`readable`** is `true` when the scanner read the whole line. When it is
`false`, any list can be incomplete, and `unreadable` says why.

**`commands`** holds the parts of the line in order, each as written, with its
redirects. There are at most 256. Text that a command passes on isn't a part:
`bash -c 'ls; rm x'` is one part. A command in `$( )` is a part of its own, and
its text is also in the part around it.

**`outside`** holds the files and folders outside the project that the scanner
knows, at most 256. An entry has these members:

| Member | Meaning |
|---|---|
| `path` | The absolute path, without `.` and `..`. |
| `access` | `read` or `write`. `write` also stands for a use that the scanner can't tell. |
| `of` | `path`: the command names this file or folder. `folder`: the command works in this folder or below it. |
| `resolves_to` | Only when `path` is or goes through a link: where it leads. |
| `protected` | `true` when AFT refuses this path whatever a person allows, for example a folder with keys. |

**`inside`** is there only when the line uses a protected file in the project.
Its entries have the same members, always with `protected`.

**`unreadable`** holds at least one entry when `readable` is `false`. An entry
has a `reason`, and `text` when one part of the line is the cause:

| `reason` | Meaning |
|---|---|
| `dynamic` | A name or a program is known only when the line runs: `cat "$FILE"`. |
| `unsupported_syntax` | The scanner doesn't read this syntax, or it is wrong. |
| `too_complex` | The line nests too deep, copies a tree with too many files, or has an endless path. |
| `starts_other_shell` | The line starts another shell, and AFT can't read what that shell runs. |
| `limit` | One of the limits on this page, or the time limit of 2 seconds. The lists hold what was found by then. |
| `other` | Any other cause, for example `alias`. |

### What the lists can't tell you

- **A command can touch more than `outside` shows.** AFT knows the files of
  common commands such as `cat`, `cp`, `rm`, `tar` and `git`, of options that
  write a file, of redirects, and of `cd`. It doesn't know what every program
  does with its words: `grep key /srv/other/a` names a file outside, and the
  reply doesn't show it. A script can also open anything. If your rule must hold
  for every program, allow only the programs you know, by `commands`.
- **AFT doesn't list folders for you.** For `cat /srv/other/*`, the reply has the
  folder `/srv/other` and no names in it. When a link in there leads to another
  place, `readable` is `false` with the reason `dynamic`.

## Rules for your module

- **Treat the reply as information.** AFT's checks run afterwards. What a path
  leads to can change between the scan and the command.
- **Treat a line as not readable when you don't know something in the reply:** a
  member, an `access`, an `of` or a `reason`. New optional members can come
  within `shell-scan/v1`. A changed meaning gets a new version, `shell-scan/v2`.
- **Decide what your module does when `readable` is `false`.** For a strict rule,
  refuse the line.
- **Ask again when the line changes.** Another hook can change the command after
  you read it.

## Refusals

AFT answers with `"status": "error"` and `data` with a `code` and a `message`:

| `code` | Meaning |
|---|---|
| `invalid_params` | A member is missing, unknown or has a wrong value. |
| `command_too_long` | The line has more than 65,536 bytes. |
| `shell_unsupported` | AFT can't read lines for this shell on this computer. |
| `project_required` | The route has no project folder, or it isn't a folder. |
| `busy` | Two scans of your module run already, and none ended within 2 seconds. Try again. |

A caller that may not use the operation gets an error frame with the code
`route_not_admitted`, or `route_refused` when it opens the route.

## Samples

[`test-vectors/shell-scan/v1`](../test-vectors/shell-scan/v1/README.md) holds a
request and its reply for each case on this page. AFT's own tests replay them,
so you can test your module against them.
