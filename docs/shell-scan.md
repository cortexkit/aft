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

When you open the route with a scope, AFT takes the `workdir` the service
verified for that scope and sent in the bind. Do this if you can. AFT refuses
a request that also sends `params.project_root` on a scoped route.

Otherwise, look for `shell-scan-project/v1` in AFT's manifest. When it is
present, send `project_root` in the request's `params`. A version without the
capability reads the folder from the route identity's `project_root` instead
and refuses the request member.

The project is the folder that counts as *inside*. It must be an absolute
path to a folder that exists, not `/`. Without one, AFT answers
`project_required`.

The CortexKit service lets only certain modules open a route with a scope. A
module that has only a `pre_tool` hook can't, so `project_root` is the right way
for such a module.

## Request

```json
{
  "op": "shell.scan",
  "params": {
    "command": "tar -cf /home/ada/archive/src.tar src",
    "project_root": "/home/ada/shop",
    "shell": "posix"
  }
}
```

| Member | Meaning |
|---|---|
| `command` | The line, at most 65,536 bytes. |
| `project_root` | For routes without a scope, when the manifest declares `shell-scan-project/v1`: the absolute path to the project folder. Omit on scoped routes. |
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
    "commands": [
      {
        "text": "tar -cf /home/ada/archive/src.tar src",
        "argv": ["tar", "-cf", "/home/ada/archive/src.tar", "src"]
      }
    ],
    "outside": [
      { "path": "/home/ada/archive/src.tar", "access": "write", "of": "path" }
    ],
    "unreadable": []
  }
}
```

**`project` and `cwd`** are the folders after AFT followed their links.

**`readable`** is `true` when the scanner read the whole line. When it is
`false`, any list can be incomplete, and `unreadable` says why. The lists still
hold the parts that the scanner could read. [What you still
get](#what-you-still-get-when-readable-is-false) says more.

**`commands`** holds the commands that run, in the order of the line, at most
256. An entry has these members:

| Member | Meaning |
|---|---|
| `text` | The command as written, with its redirects. |
| `argv` | The words that the program gets. It isn't there when AFT can't split the command into words. |

- A command in `$( )` is an entry of its own. Its text is also in the entry
  around it.
- A command that another command starts is an entry of its own, directly after
  the one that starts it. `timeout 5 git stash` gives two entries, and so does
  `bash -c 'git stash'`. AFT writes the `text` of a started command from its
  words, so its quotes can differ from the line.
- AFT follows the launchers that it knows, for example `timeout`, `env`, `nice`,
  `nohup`, `sudo`, `xargs`, `find -exec` and `bash -c` with a fixed text.
- For a launcher that AFT knows but can't follow, such as `strace git stash`,
  there is only the entry of the launcher, and `readable` is `false`. A program
  that AFT doesn't know can start commands too. Then `readable` can be `true`.
  In both cases, the words are in the `argv` of the launcher.
- `ssh` and `docker exec` start a command on another computer or in a container.
  That command is an entry too. It can be missing when `readable` is `false`.

**`argv`** holds the words after the shell removed the quotes and backslashes.
Redirects and a `NAME=value` in front aren't in it. A part that starts no
command, such as `A=1`, `> file` or `[[ -f x ]]`, has `[]`.

`null` stands for a part of the command that AFT doesn't know before the line
runs. **One `null` can stand for no word, one word or several words.** So the
words after a `null` can be in another place than their index says. AFT gives
`null` for:

- a word with a variable or with `$( )`: `"$D"`, `a$x`
- a pattern that the shell expands: `*.txt`, `{a,b}`
- a word that starts with `~`
- the words that `xargs` and `find -exec` add to the command they start
- a word that the shell can read in another way than AFT: a `~`, `{` or `}`
  inside a word (`HEAD~1`, `stash@{0}`), an escape such as `$'\u00e4'`, and
  `$"text"`

```json
{
  "text": "X=1 git -C \"$D\" stash",
  "argv": ["git", "-C", null, "stash"]
}
```

To find `git stash`, a rule must also allow for the options of `git`:
`git -C sub stash` gives `["git", "-C", "sub", "stash"]`.

In a `powershell` line, AFT follows no launchers. A word is `null` there also
when it has a backtick, or when it has `,`, `*`, `?` or `[` outside quotes.

**`outside`** holds the files and folders outside the project that the scanner
knows, at most 256. An entry has these members:

| Member | Meaning |
|---|---|
| `path` | The absolute path, without `.` and `..`. |
| `access` | `read` or `write`. `write` also stands for a use that the scanner can't tell. |
| `of` | `path`: the command names this file or folder. `folder`: the command works in this folder or below it. |
| `resolves_to` | Only when `path` is or goes through a link: where it leads. |
| `protected` | `true` when AFT refuses this path whatever a person allows, for example a folder with keys. |

When only the first folders of a path are known, the entry names the deepest
folder that is certain. For `cat /srv/other/$F`, AFT gives this entry:

```json
{ "path": "/srv/other", "access": "read", "of": "folder" }
```

`readable` is `false` then, with the reason `dynamic`. **The command can still use
another folder**, because the unknown part can contain `../`. AFT gives no entry
when it knows nothing about the start (`cat $F`), or when only `/` is known
(`cat /$F`). A known start in the project is not in `outside`. A known start
above the project, as in `cat ../$F`, is in `outside`, although the file can be
in the project. In a `powershell` line, and for the folder that a launcher
changes to (`env -C /srv/$X`), AFT gives no entry for a known start.

**`inside`** is there only when the line uses a protected file in the project.
Its entries have the same members, always with `protected`. A folder can be there
as a known start too.

**`unreadable`** holds at least one entry when `readable` is `false`. An entry
has a `reason`, and `text` when one part of the line is the cause:

| `reason` | Meaning |
|---|---|
| `dynamic` | A name or a program is known only when the line runs: `cat "$FILE"`. |
| `unsupported_syntax` | The scanner doesn't read this syntax, or it is wrong. |
| `too_complex` | The line nests too deep, copies a tree with too many files, or has an endless path. |
| `starts_other_shell` | The line starts another shell, and AFT can't read what that shell runs. |
| `limit` | One of the limits on this page, the time limit of 2 seconds, or more than 256 KiB of `text` and `argv` together. The lists hold what was found by then. |
| `other` | Any other cause, for example `alias`. |

### What you still get when `readable` is `false`

**Each part of the line is in `commands`, also when AFT can't read another part.**
For `X="$1" ls; git push origin main`, the reply has both parts:

```json
"readable": false,
"commands": [
  { "text": "X=\"$1\" ls", "argv": ["ls"] },
  {
    "text": "git push origin main",
    "argv": ["git", "push", "origin", "main"]
  }
],
"outside": [],
"unreadable": [{ "reason": "dynamic", "text": "X=\"$1\" ls" }]
```

The other lists hold what AFT knows about the parts that it could read.

There are three exceptions:

- **The reason is `unsupported_syntax` without a `text`.** AFT can't tell where a
  command of the line starts and ends, for example because the syntax is wrong.
  `commands` can be empty then.
- **The reason is `too_complex`.** The lists can be empty, or end early.
- **The reason is `limit`.** The lists hold what AFT found by then. When
  `commands` is full, it can have a command and not the ones that it starts.

There are two more exceptions for some lines. When a line can change what its
words mean, for example with `shopt -s expand_aliases`, AFT gives no paths for it
and no commands that its launchers start. In a `powershell` line, `outside` has
nothing from the parts after the first part that AFT can't read, and it can be
empty.

### What the lists can't tell you

- **A command can touch more than `outside` shows.** AFT knows the files of
  common commands such as `cat`, `cp`, `rm`, `tar` and `git`, of options that
  write a file, of redirects, and of `cd`. It doesn't know what every program
  does with its words: `grep key /srv/other/a` names a file outside, and the
  reply doesn't show it. A script can also open anything. The commands of a
  script file aren't in `commands` either, also when the same line writes the
  file and starts it. If your rule must hold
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
  refuse the line. For another rule, judge the entries that are there.
- **Treat `null` in `argv` as any words.** `["git", null]` can be `git stash`.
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
