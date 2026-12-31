# Agent Foundational Toolkit

Agent Foundational Toolkit (AFT) gives your agents the tools they need to work with files and code. With it, an agent can read, search and change files, run commands and undo its own edits. AFT also decides what an agent may reach on your computer, and asks you when something needs your approval. It is for everyone who lets a Fonso (your long-lived AI partner) or a coding app work on their computer. Its module id is `aft`.

## What it does

- **Reads and explains code.** An agent sees the outline of a file or folder, opens only the part it needs, and follows which code calls which.
- **Searches.** An agent finds text, file names, or code by what it does. AFT keeps an index of each project so that a search is fast.
- **Changes files.** An agent replaces text or a whole function, or changes many files in one step. When Local history is on, AFT saves earlier versions so changes can be undone.
- **Runs commands.** An agent runs builds, tests and other programs, in the background if they take long. AFT shortens long output, so that the agent sees what matters.
- **Checks code.** An agent asks for errors, unused code, repeated code and functions that are too complex.
- **Works with GitHub.** If you turn it on, an agent reads issues and pull requests, and writes comments.
- **Keeps limits.** AFT refuses, or asks you, when an agent wants to leave its project, use a saved secret or run a command outside its sandbox. A sandbox is a fence around a command that limits what it can read and change.

These modules give AFT's tools to agents:

- [Model Runner](https://docs.cortexkit.io/modules/broca), for Fonsos and their workers. A worker is a helper that a Fonso gives a task to.
- [Third-Party Harnesses](https://docs.cortexkit.io/modules/thalamus-harness), for Fonsos and workers that run in OpenCode, Pi or Claude Code.
- [MCP Gateway](https://docs.cortexkit.io/modules/subc-mcp), for other apps that you connect. By default, the gateway offers the AFT tools that the app doesn't already have.

AFT uses these modules when they are there:

- [Approvals](https://docs.cortexkit.io/modules/cingulate) shows AFT's questions in the Alfonso apps and lists what you allowed.
- [Credential Vault](https://docs.cortexkit.io/modules/claustrum) keeps the keys and other secrets that AFT may use.
- [Local AI Engine](https://docs.cortexkit.io/modules/synapse) runs the models for search by meaning on your computer.
- [Service Connections](https://docs.cortexkit.io/modules/plexus) holds the GitHub bots that agents write as.
- [Remote Builds](https://docs.cortexkit.io/modules/motor) runs commands on a build server.
- [Fonsos and Projects](https://docs.cortexkit.io/modules/entorhinal) knows your projects and the GitHub identity of each Fonso.
- [Connected Devices](https://docs.cortexkit.io/modules/callosum) lets a Fonso on another of your computers ask to work in a folder on this one.

## How to use it

Run the commands on this page in a terminal on the computer where CortexKit runs.

### Start using AFT

`ck setup` installs AFT with the rest of CortexKit. If you left it out, add it:

```sh
ck setup aft
```

There is nothing to connect: agents in CortexKit get AFT's tools on their own. To see whether AFT runs well:

```sh
ck health aft
```

### Ask for what you want

Say what you want in your own words. The agent chooses the tools. For example:

- "Show me how this module is built before you change anything."
- "Find where we limit the number of requests."
- "Which code breaks if I change this function?"
- "Run the tests in the background and tell me when they're done."
- "Undo your last change."

### Local history

Local history has one computer-wide switch, on by default. Turn it off with `/backup/enabled` in your user settings to stop saving new undo steps and checkpoints. Existing copies stay until they expire or are cleaned up as usual. Changes made while Local history is off cannot be undone with AFT.

Turning Local history back on starts a fresh undo sequence. You can still restore an unexpired checkpoint by name.

Local history does not change Git, chats, command output, search indexes, or computer backups.

### Answer a card

When an agent needs your approval, a card appears in the Alfonso apps on your desktop and phone. AFT asks about:

| Question | What your answer covers |
| --- | --- |
| Read or change files outside the project | This one call, or the file or folder you allow until that agent's session ends. |
| Run a command outside the sandbox | This one command, with the folders outside the project that the card shows. On macOS and Linux, the card can also offer **Always allow these programs for this project**. |
| [Start a listed program outside the sandbox](#when-a-program-starts) | This one start, or future starts of the same program in this project if the card offers **Always allow in this project**. |
| [Run `sudo`](#when-a-command-starts-sudo) | This one start. The card never offers **Always allow**. |
| Use a saved secret | The use that the card describes. |
| Let a Fonso on another of your computers work in a folder here | What the card shows. |

When a Fonso asks to read or change a file, **Always allow** can let you choose the file's folder or an eligible folder above it. The Git repository around the file is suggested if it is eligible; otherwise the suggestion is the file's folder. With older versions of Approvals or the app, you see only the suggested folder. Files directly in your home folder or in `/etc` still get a file-only card. A card for a file directly in a shared temporary folder can offer the folder, but that does not open files AFT normally refuses there, such as other sessions' scratch files.

A worker's question about a folder goes to its Fonso first. The Fonso can answer it, or pass it on to you. A worker's request to leave the sandbox comes to you; with `/sandbox/worker_escape_route`, you can let its Fonso see it first. The Fonso can never approve such a request.

For cards that ask about a program start, the command's time limit pauses while the card is open. If the card expires, the program doesn't start. Some other cards, such as a card for a saved web secret, can stay open after the command ends.

### See and remove what you allowed

Open the Permissions page in the Alfonso apps. AFT lists the folders that you allowed for an agent and the programs that may run outside the sandbox.

- **You remove a folder:** the agent has to ask again the next time. AFT also stops a command that still runs in a sandbox with that folder.
- **You remove programs:** a later command or program start can't use the permission you removed. A command or program that already runs goes on.

### Choose how strict AFT is

The quickest way is a CortexKit safety level. See which one your settings match, or choose one:

```sh
ck safety
ck safety set careful
```

The [Settings](#settings) part shows what each level writes for AFT. You can also change one setting only. The most important ones are:

- `/file_access/outside_project`: may file tools leave the project?
- `/sandbox/profile/head` and `/sandbox/profile/worker`: how tight is the fence around commands?
- `/sandbox/escape`: must a Fonso ask before a command leaves the sandbox?

At Locked, Strict still lets commands write in allowed locations outside the project. On Linux, these include the CortexKit settings folder.

### Change settings

In the Alfonso app, open Settings and choose Agent Foundational Toolkit. Or edit the settings file, which is JSON with comments. A name such as `/sandbox/escape` on this page is the setting `escape` inside `sandbox`.

| Settings | macOS and Linux | Windows |
| --- | --- | --- |
| Yours | `~/.config/cortexkit/aft.jsonc` | `%APPDATA%\cortexkit\aft.jsonc` |
| A project's | `.cortexkit/aft.jsonc` in the project folder | the same |

If `XDG_CONFIG_HOME` is set, AFT looks for `cortexkit/aft.jsonc` in that folder instead. If both files have the same setting, the project's one counts there. But a project can't weaken the settings that protect you. CortexKit reads them only from a project folder that you approved.

After you edit the file, check that CortexKit accepts it:

```sh
ck config status
```

### Let agents use GitHub

AFT has two separate parts for GitHub. The first is off until you turn it on. The second works by itself wherever a GitHub bot is connected.

- **Read and comment.** `/github/read` lets agents read issues, pull requests and their changes. `/github/write` also lets them write and edit comments.
- **Managed `gh` command.** AFT puts its own `gh` in front of the real GitHub command in agent shells. Agents then post as the GitHub bot of the repository, not as you. Connect the bots in Service Connections. With `/github/shim`, you can make this stricter or turn it off. See [GitHub commands](#github-commands) for the rules.

To name a co-author in the commits that agents make, set `/git/co_author`.

### Use a paid provider for search

Search by meaning finds code by what it does. Under CortexKit, it runs on your computer and needs a model, which you download once with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB). Until then, search works with text and names. To use an online provider instead, save its key in Credential Vault. Then name the key in your settings. Don't write the key itself there:

```jsonc
{
  "semantic": {
    "backend": "openai_compatible",
    "base_url": "https://api.openai.com/v1",
    "model": "text-embedding-3-small",
    "api_key": "{vault:apikey:openai}"
  }
}
```

The part after `vault:` is the credential's name in Credential Vault. AFT refuses a key that is written into the file.

### Use a secret in a command

An agent can use a secret from Credential Vault in a web request without ever seeing it. It writes a placeholder such as `{{ck-secret:weather-api}}` where the key belongs. When the command sends the request, AFT asks you if needed, and puts the real value in on the way out. This works on macOS and Linux, only for `https` requests, and only to the web address that the secret is meant for. A secret can also be meant for a server at another port or at an IP address. The card stays open for up to a day, also when the command has ended or AFT restarts. If you allow it later, the agent gets a message and can run the command again. The same goes for SSH, Git and `sudo` with a secret from Credential Vault. If AFT couldn't put the value in, the agent sees that in the command's result.

If your company inspects encrypted traffic, it can read these keys, too.

On macOS and on Linux with bubblewrap, a running sandboxed command without a terminal can keep using saved keys, Git over HTTPS and SSH when AFT restarts or is updated. This works at `credentials`, `standard` and `strict` when neither the main-agent nor the worker sandbox is set to `off`. With only Landlock, or without a sandbox, a running command's sign-ins stop when AFT restarts. AFT doesn't resume a request that was in progress. It asks Credential Vault again on the next request, and the vault may return a card that's still open.

A command still running from before this protection was added may be able to read or change the files AFT uses to restore sign-ins. A command running outside the sandbox can also reach those files, including when you turn the sandbox off for just one project.

### When a program starts

On macOS and Linux, a local Fonso command that can show approval cards starts in its usual sandbox. When the command calls a listed program by name, such as `docker ps`, AFT can ask before the program starts. The card shows the call and its working folder. As the card says: “Only this program runs outside the sandbox. The rest of the command stays inside.” If you decline, the program doesn't start. **Run once** covers only that start, even in a loop.

AFT doesn't ask about every call to a listed program. For example, `npm test` doesn't ask, but `npm publish` can ask when it uses a saved login. A call that supplies its own token, or one that needs no saved login, can stay inside. Starting a program by its full path or otherwise skipping the command wrapper doesn't take it out of the sandbox. To reach a closed Docker socket without starting `docker`, use `escape_sandbox` for the whole command.

This way of asking doesn't apply to workers, terminal (`pty`) commands, commands with a secret placeholder, remote commands, standalone AFT, Windows, or routes that can't show approval cards. Workers can still ask for the whole command to leave the sandbox where `escape_sandbox` is available. At Open (`off`), only `sudo` uses this way of asking.

**Always allow in this project** saves a permission for this program, not the whole shell command. It can cover registered worktrees if you include them on the card. With `/sandbox/escape` set to `ask`, AFT asks again if the program's file changes contents. The pin covers only the file AFT starts. It doesn't cover a script's interpreter or modules, or what the program reads or runs from the project. Publishing cards never offer **Always allow**. With `/sandbox/escape` set to `allow`, ordinary listed programs that would ask can run outside without a card; `sudo`, `su`, `doas` and `pkexec` don't use that setting for their approval.

To add a program of your own or keep a listed one inside without asking, use [`/sandbox/programs`](#sandboxprograms) in your user settings. Keeping a program inside doesn't open its logins or sockets. Remove your entry to restore the default.

A path such as `/dev/fd/63` from shell process substitution (`<(…)`) doesn't work outside the sandbox. On macOS, Stop can't reach a process that has left the program's group and session if AFT can no longer trace it back to the program.

### When a command starts `sudo`

For the same local Fonso commands, `sudo` by name can ask at every level, including Open. When `sudo` needs a password and **Sign-in cards** is on, AFT asks for it on a password card. When Sign-in cards is off and the Mac's fingerprint module for `sudo` is set up, an ordinary approval card asks first; after you approve, macOS asks for your fingerprint or password. If neither is available, AFT can't ask for the password.

If AFT can confirm that `sudo` needs no password, it still shows an approval card at a level with a sandbox, but there is no fingerprint or password prompt. At Open, the call runs without a card. You can't save an approval for future `sudo` calls.

For eligible commands at Open, AFT refuses a literal call to `sudo` by absolute path in the command text. There is no sandbox to enforce this for every `sudo` call. A script file that names `/usr/bin/sudo`, or a command that puts `/usr/bin` first on `PATH`, starts it without an AFT card.

### Give a saved password to a program

In **Sign-ins & keys**, add the program as an allowed place for the saved password. A Fonso can then write one command like `/opt/homebrew/bin/restic -r /Volumes/Backup snapshots <<< '{{ck-secret:backup}}'`. The card shows the program, its arguments, the working folder, and the command's description. If you say yes, AFT starts that program in the usual sandbox and gives it the password through standard input. The Fonso doesn't see the password.

The program itself gets the password. AFT can't tell what it does with it, so allow only a program you trust. Programs that read passwords only from a terminal, an environment variable, or a file don't work this way. This isn't available on Windows yet.

### Run commands on a build server

If you use Remote Builds, set `/remote_exec/enabled` to `true`. An agent can then send a build or test to a Linux, Windows or macOS build computer. Nothing runs there unless an agent asks for it. The build computer works on a copy of the project. Only the output, the result and the files that the agent names come back.

Windows: agents can run commands on your build servers, as on macOS and Linux, if Remote Builds is installed and `remote_exec` is on. Projects on a network folder can't be used for this.

### Keep files out of the index

AFT leaves out everything that Git ignores. To leave out more, add a file named `.aftignore` to the project, with the same rules as `.gitignore`. An agent can still open such a file by its name, so this doesn't hide secrets.

### Use AFT on its own

You can use AFT without CortexKit, as a plugin for OpenCode, Pi or OMP (oh-my-pi). You need Node.js. Run:

```sh
npx @cortexkit/aft@latest setup
```

Setup finds the coding apps on your computer, asks which ones should use AFT, and lets you choose the features. Start a new session afterwards. Some things are different without CortexKit:

- Your coding app asks the questions. There are no cards and no Permissions page.
- Agents can't ask to leave the sandbox, use saved secrets or use a build server.
- Search by meaning uses a small model on your processor. AFT downloads it at first use.
- Pi and OMP don't get the tools for patches and for finding files by name.

## Features

### Files and code

- Read text files, folders, images and PDF files. Images and PDF files work only if the model accepts them.
- Read a file as it was at an earlier point in Git, if you turn on `/revision_reads`.
- Outline and open parts of a web page, too.
- Replace text, one function, or the same text in many files. Change code by its structure, not only by its letters.
- Format a file after an edit, and check it for errors, if you turn that on.
- Undo the last step, or go back to a saved point. AFT keeps up to 20 steps for each file. It removes the steps of a session that has been idle for 72 hours, and saved points after 14 days.

AFT outlines these languages: TypeScript, JavaScript, Python, Rust, Go, C, C++, C#, CUDA, Metal, Zig, Java, Kotlin, Scala, Swift, Ruby, PHP, Lua, Perl, Pascal, R, Groovy, Objective-C, Solidity, Nix, Bash, HTML, SCSS, Vue, Markdown, YAML, JSON and TOML. For Luau, SystemVerilog and HLSL (shader files), it downloads a small add-on the first time a project needs it. After that, it works without a network. SystemVerilog files aren't part of search by meaning. Text search works in every text file.

### Search

- Text and file name search work at once, even while AFT still builds its index. An answer says when it isn't complete.
- Search by meaning finds code by what it does, also if you don't know the right word. It covers code files, not documents.
- A ranking model puts the best results first when the question is a sentence.

### Commands

- Commands that take longer than 15 seconds move to the background. The agent goes on and hears when they end.
- An agent can use a program that waits for input, such as a debugger. This doesn't work in the Windows sandbox.
- AFT stops a background command after 30 minutes, unless the agent asked for another limit or a worker still waits for it.
- You can limit the memory of each command with `/bash/memory_limit_mib`.
- AFT can load each project's own tool versions with mise, direnv or your own program.
- AFT refuses commands that would end far more programs than meant, such as "end every program of this user". This check works on macOS and Linux.
- A module of your own can ask AFT which files and folders a command would touch, before an agent runs it. The page for module authors is [`shell.scan`](https://github.com/cortexkit/aft/blob/main/docs/shell-scan.md).

### Code health

- Errors and warnings come from language servers. These are programs that check code as you type in an editor. AFT installs many of them when a project needs them.
- Unused exports and import loops: JavaScript and TypeScript only.
- Unused code: JavaScript, TypeScript, Rust, Go, C, C++, CUDA, Metal, Zig and C#.
- Repeated code: these languages, and Python, YAML and TOML.
- Complex functions: most languages.

Unused code is a hint. Code that is reached only in an indirect way can appear in the list by mistake.

### Differences between systems

| Feature | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Command sandbox | Built in | Best with bubblewrap | Needs a recent Windows 11 |
| **Always allow these programs** | Yes | Yes | No; you approve each command |
| Saved secrets in commands | Yes | Yes | No |
| Send commands to a build server | Yes | Yes | Yes |
| Shell | Your shell | Your shell | Git Bash, PowerShell or the Command Prompt |

On the phone, you answer cards and remove permissions. AFT itself runs on your computers.

## Security

### What AFT can reach

AFT runs in your user account, so AFT itself can open every file that you can open. It limits what it does for an agent:

- **File tools** work in the project. With the default `ask_to_change`, a Fonso reads outside the project without a card and asks before changing files there. With `ask`, even reading asks, but a Fonso can still use its account's ordinary files in temporary folders without a card, including `/tmp` and `/var/tmp` on Linux and macOS. Workers still need your permission for temporary folders outside their project.
- **Some places are open for reading without a question.** Fonsos and workers can read the downloaded source code of Rust libraries. A Fonso can also read the other checkouts (working copies) of its own Git project, and the folders that you approved for its project. Workers can't. With `refuse`, these places are closed to a Fonso.
- **Saved logins are closed to sandboxed commands.** They can't open the usual places for passwords and keys. Examples are SSH and GPG keys, and the logins of the GitHub, cloud, Docker, npm, Python, Kubernetes and Cargo tools. For the additional places covered by the program list, see [Service sockets and other login files](#service-sockets-and-other-login-files).
- **File tools always refuse your saved logins, too:** those of SSH, GPG, AWS, Google Cloud, Azure, GitHub's `gh`, Git, npm, Docker, Kubernetes, Cargo and Python, and `.netrc`. This also counts if you chose `allow` for `/file_access/outside_project` or saved a permission. Searches leave these files out. Edit such a file yourself. Files with the same names inside a project, such as its own `.npmrc`, are not closed.
- **The most sensitive CortexKit data is closed to file tools:** databases, keys, connection files, saved state and AFT's own storage. They can't change the Message Bus's files. For other files of a module, file tools follow `/file_access/outside_project`. To close almost all of the CortexKit data folder, turn on `/sandbox/close_cortexkit_data`.
- **The CortexKit settings folder.** By default, a Fonso's file tools read it without asking and ask before a change. Shell commands don't ask for file permission, even in the sandbox. On Linux, even `strict` lets commands write to the settings folder. If you turn on **Settings protection** in Alfonso's Settings, a change to a module's settings takes effect only after you approve it. Keys and other secrets never belong there; use Credential Vault.
- **Secrets inside a project are not protected.** An agent can read a file such as `.env` in its own project. To close such a file, add it to `/sandbox/read_deny`. File tools then always refuse it. Commands can't read it either, except at the level Off.
- **Apps that you connect with MCP Gateway get less.** Their file tools stay inside the project. They have no GitHub tools and no build server, and can never leave the sandbox. They can run a command only if the app itself can ask you and you agree. On macOS, such a command can still read most of your files, but not your saved logins.

### The command sandbox

Every shell command of an agent runs at one of four levels. You choose one level for Fonsos and one for workers. At first, Fonsos have no sandbox and workers use Standard.

On macOS:

| Level | What it does | What it leaves open |
| --- | --- | --- |
| `off` | No fence. | Everything that you can do yourself. |
| `credentials` | Closes your saved logins, the macOS keychain, your SSH agent and the paths in `/sandbox/read_deny`. Protects the folders in `/sandbox/write_deny` from changes. | All other files, for reading and changing. |
| `standard` | Also closes CortexKit's own data. Commands can't change your shell start-up files, your Git settings, the programs that start when you log in, or other checkouts that AFT knows. | Other files. Secrets in places that AFT doesn't know. |
| `strict` | Commands can write only in the project, in folders that you added, in temporary folders and in the caches of build tools. | Reading most files. |

On Linux with bubblewrap, a small program that hides files from a command:

| Level | What it does | What it leaves open |
| --- | --- | --- |
| `off` | No fence. | Everything that you can do yourself. |
| `credentials` | Closes your saved logins, your SSH agent and the paths in `/sandbox/read_deny`. Protects the folders in `/sandbox/write_deny` from changes. | All other files, for reading and changing. |
| `standard` | Also closes CortexKit's own data. Commands can't change your shell start-up files, your Git settings, or other checkouts that AFT knows. | Other files. A protected settings file that doesn't exist yet can be created in the project. |
| `strict` | Commands can write in the project, the CortexKit settings folder, folders that you added, temporary folders and the caches of build tools. They can read little more than that and the system's own files. Needs Linux 6.2 or newer; without it, AFT refuses the command. | Some connections to other programs on the computer. |

On Linux without bubblewrap:

- A command can't open your saved keys itself, and it can't ask the system to start a program outside its limits. The launcher normally blocks local socket connections outside the project, the task's temporary folder and AFT's own sockets. See [the two exceptions](#service-sockets-and-other-login-files).
- At `credentials` and `standard`, nothing stops a command from changing files, not even in the folders in `/sandbox/write_deny`.
- CortexKit's own files aren't protected.
- `strict` still limits where a command can write, but doesn't protect settings files inside the project.

So install bubblewrap. `ck doctor` tells you when it is missing or can't start. On Ubuntu 24.04, bubblewrap alone isn't enough, because the system blocks it. Run:

```sh
sudo apt install bubblewrap apparmor-profiles
sudo install -m 644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/
sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict
```

On Windows:

| Level | What it does | What it leaves open |
| --- | --- | --- |
| `off` | No fence. | Everything that you can do yourself. |
| `credentials` | Closes your saved logins. Commands can write only in the project, in folders that you approved, in temporary folders and in the caches of build tools. A folder in `/sandbox/write_deny` stays protected inside them. | Reading files that Windows lets a sandboxed program read. |
| `standard` | Also protects settings files in the project from changes by workers. | The same. |
| `strict` | Also blocks workers from shared build helpers on the computer. | The same. |

The Windows sandbox needs Windows 11, build 26100.9278 or a later 26100 build, or build 26200.9278 or later. The command `winver` shows yours. It also needs PowerShell 7, or Git Bash from Git for Windows 2.98 or later. If something is missing, a level that you chose yourself makes AFT refuse the command. If you chose nothing, commands run without a fence.

On every system:

- **Protect your other projects.** Put the folder that holds them in `/sandbox/write_deny`. Then commands at `credentials` and `standard` can change only their own project in it, and folders that you approved.
- **The sandbox isn't a network filter.** Commands can use the internet. On Windows, they can't reach other computers in your local network. If `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` is set for AFT, commands in the sandbox get the proxy's address without its name and password. If none of them is set, they get the address of the proxy in the network settings of macOS or Windows.
- **On macOS, and on Linux with bubblewrap, a command in a sandbox can't open apps, files or links on your desktop.**
- **On macOS, `ps` and `top` don't work in a sandbox.** `pgrep` does.
- **A project can choose a stricter level than you, never a looser one.**
- **A command that leaves the sandbox can do everything that you can do.** The same is true for each program that you allow always, and for every program that it starts. Don't allow a shell, or a tool that runs scripts from the project, unless you trust everything it may run.

### Service sockets and other login files

On macOS and Linux, at every level with a sandbox, AFT closes additional saved logins and service sockets for local Fonso and worker commands that can ask to leave the sandbox. This includes terminal and secret-placeholder commands that can use `escape_sandbox`, even though they can't ask at each program start.

The closed places include Docker and Podman sockets, sockets and keys for tools such as Lima and Colima, and saved logins such as Helm's registry config and Vercel's `auth.json`. AFT also closes a Unix socket named by `DOCKER_HOST` or `CONTAINER_HOST` in the command's starting environment. These added shell restrictions don't apply to routes that can't request `escape_sandbox`, remote runs, standalone AFT or Windows. Existing restrictions still apply. The file tools refuse the additional login files and folders regardless of the route or sandbox level.

On Linux with Landlock alone, there are two known gaps in local socket protection. AFT can't filter these connections in a container that blocks `pidfd_getfd`. At `credentials` and `standard`, a command can still reach a socket hard-linked into the project.

### GitHub commands

With `/github/shim` on, AFT checks each `gh` command that an agent runs:

- **Reading** passes, with your own GitHub login if the command can reach it (see "Your own GitHub login" below).
- **Posting** goes out as the GitHub bot of the repository. Examples are a comment, a review, a new issue or a pull request. If the repository has no bot, AFT refuses, unless the agent puts `GH_SHIM_BYPASS=operator` in front of the command. Then it posts with your login, and AFT writes it to a list.
- **Managing** is refused at first. Examples are a merge, a release and repository settings. An agent can run such a command under your login only if it says `GH_SHIM_BYPASS=operator`. AFT writes each of these to a list. The words are only a statement by the agent; they don't prove that you agreed.
- **Commands that AFT doesn't know** are refused, and so are changes to your GitHub login.
- **Workers** can only read.

This keeps an agent from posting as you by accident. It isn't a wall:

- An agent without a sandbox can start the real `gh` directly, or change its environment.
- It doesn't cover `git push`, or other programs that talk to GitHub.
- For workers, the ban on writing is strongest at `standard` and `strict` on macOS and on Linux with bubblewrap. At other levels and on Windows, a worker that tries can get around it.

Without this setting, the same rules apply only to repositories that have a bot. Everywhere else, `gh` works as it does without AFT. If AFT can't tell whether a command writes to a repository with a bot, it refuses.

With `/github/shim` off, `gh` works as it does without AFT. A worker's `gh` doesn't get your login at `standard` and `strict` on macOS and on Linux with bubblewrap.

**Your own GitHub login** is one of your saved logins, and a sandbox closes those. The managed `gh` command keeps its usual checks. If it would start the real `gh` with your own login, it can [ask at program start](#when-a-program-starts). That question doesn't change the rules for bots or workers. A Fonso can also ask to run the whole command outside the sandbox. At `off`, there is no sandbox to close the login.

### Secrets

- **API keys for AFT** stay in Credential Vault. AFT's settings hold only their names.
- **Placeholders in commands:** the agent sees the placeholder, not the secret. AFT sends the real value only to the address that Credential Vault has for it. If that website sends the secret back, it can appear in the output.
- **Build servers:** AFT doesn't send environment variables with names that look like secrets, such as those with `TOKEN`, `SECRET` or `PASSWORD` in them. The command itself and the files in the copy aren't filtered. Placeholders don't work there.

### What AFT stores

| What | macOS and Linux | Windows |
| --- | --- | --- |
| Indexes, copies for undo, command output and logs | `~/.local/share/cortexkit/aft` | `%LOCALAPPDATA%\cortexkit\aft` |
| Downloaded language servers | `~/.cache/aft` | `%LOCALAPPDATA%\aft` |

`XDG_DATA_HOME` and `XDG_CACHE_HOME` move these folders. On macOS and Linux, only your account can open the storage folder. The files aren't encrypted. Copies for undo and command output can contain secrets that were in your files. AFT deletes the output of a command 24 hours after the command has ended and the agent has its result. It also deletes data that nobody needs any more: web pages after a day, and the undo steps and check results of deleted folders. In CortexKit, it deletes indexes that nobody used for a week, too. The next use of a checkout builds its index again.

### What leaves your computer

AFT itself connects to other computers mainly in these cases:

- **Search:** if you choose an online provider, it gets pieces of your code and your search text. The default provider under CortexKit runs on your computer.
- **Web pages:** when an agent opens an address, AFT gets the page. It refuses addresses in your own network unless you turn on `/url_fetch_allow_private`.
- **Downloads:** language servers come from npm and GitHub, and add-ons for some languages from GitHub. A local search model can be downloaded, too. AFT waits seven days before it uses a new version of a language server, because a harmful one is usually found by then. In `/lsp/versions` you can name the version yourself.
- **Updates:** if you use AFT as a plugin for OpenCode, the plugin checks for a newer version.
- **Saved secrets:** a web request with a placeholder goes to the address that the secret is meant for.
- **GitHub:** what agents read and write there.
- **Build servers:** the build computer gets a copy of the project, with changes that aren't committed yet. An approval that you remove on your computer doesn't stop a command there.
- **Problem reports:** `doctor --issue` sends a report only after you have read it and agreed.

Commands that agents run can send data on their own. AFT doesn't check that.

### macOS privacy questions

macOS protects some folders itself: Desktop, Documents, Downloads, Pictures, Music and Movies. When an agent opens a file there for the first time, macOS may ask whether Agent Foundational Toolkit may access the folder. That is AFT's name in macOS. Allow it only if you want your agents to work there.

On macOS, when a search starts in your home folder or above it, AFT skips protected folders the search didn't name and tells you what it skipped. Start the search in a protected folder, or name that folder as a starting point, to include it. macOS may then ask for access as usual. This applies to AFT's search tools and to common recursive commands such as `find`, `rg`, and `grep -r` when invoked by name.

If the answer was no, AFT shows a card with the way to change it: **System Settings > Privacy & Security > Files and Folders**. Allow Agent Foundational Toolkit for the folder, and try again. AFT doesn't ask for Full Disk Access, the camera, the microphone or control of other apps.

Shell commands use the same permissions as AFT. To stop that, turn on `/bash/disclaim_privacy`.

## Settings

Change these settings on the Settings page or in the settings file; see [Change settings](#change-settings). A name such as `/bash/compress` stands for `compress` inside `bash`:

```jsonc
{
  "bash": { "compress": false }
}
```

The lines under each setting mean:

- **Set in:** where the setting counts. A project setting is in the project's own file.
- **Applies:** when a change starts to work. "At once" means from the next command or request; something that already runs keeps the old value. "After AFT restarts" usually needs nothing from you: CortexKit restarts AFT when AFT has finished its work. To do it yourself, run `ck module restart aft`.
- **Used by:** some settings are only for people who use AFT as a plugin, without CortexKit's own agents.

[//]: # (settings:begin)

The Settings page in the Alfonso apps shows these settings in the same order:

- **File access:** `/file_access`
- **Command sandbox:** `/sandbox`
- **Sign-ins:** `/secrets`
- **Shell commands:** `/bash`
- **Edits:** `/edit_mode`, `/format_on_edit`, `/formatter`, `/formatter_timeout_secs`, `/validate_on_edit`, `/checker`, `/type_checker_timeout_secs`
- **Undo backups:** `/backup`
- **GitHub:** `/github`
- **Git:** `/git`
- **Background indexes:** `/indexes`
- **Search:** `/search`
- **Meaning search:** `/semantic`
- **Code health:** `/inspect`
- **Language servers:** `/lsp`
- **Tools:** `/revision_reads`, `/url_fetch_allow_private`
- **Remote runs:** `/remote_exec`
- **Shell environment:** `/shell`
- **Always-indexed folders:** `/index`
- **Managed gh program:** `/gh_shim`
- **Storage:** `/storage`
- **Disk write safety:** `/durability`
- **Idle cleanup:** `/idle`
- **Experimental features:** `/experimental`
- **Memory profile:** `/memory`

A CortexKit safety level sets these AFT settings:

| Setting | Open | Balanced | Careful | Locked |
| --- | --- | --- | --- | --- |
| `/file_access/outside_project` | `allow` | `ask_to_change` | `ask` | `refuse` |
| `/sandbox/profile/worker` | `credentials` | `standard` | `standard` | `strict` |
| `/sandbox/profile/head` | `off` | `credentials` | `credentials` | `strict` |
| `/sandbox/escape` | `allow` | `ask` | `ask` | `ask` |
| `/bash/project_filters` | `always` | `trusted_only` | `trusted_only` | `trusted_only` |

### `/file_access`

**File access.** Settings for how AFT tools access files and folders.

### `/file_access/outside_project`

**Access outside the project.** Choose what AFT's file tools may do outside the project. With `ask_to_change`, a Fonso reads there without a question and asks you before it writes, moves or deletes something. In AFT 1.0, `ask_to_change` also lets your own OpenCode or Pi chat read outside the project through CortexKit, subject to your OpenCode permission rules. With `ask`, it asks before reading, too. Workers always ask. Saved logins stay closed in every case. The sandbox level is the limit for shell commands: with the sandbox off, a Fonso's commands can use every folder without asking.

- **Values:** `allow`, `ask_to_change` (Ask before a change), `ask` (Ask before reading too), `refuse`
- **Default:** `ask_to_change`
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox`

**Command sandbox.** Choose how strictly AFT limits what agent shell commands can read and write.

### `/sandbox/profile`

**Sandbox levels.** Choose the sandbox level for each kind of session.

### `/sandbox/profile/worker`

**Worker sandbox level.** Choose how strictly AFT limits shell commands in worker sessions. See "The command sandbox" under Security for what each level does on your system. On Windows without a working sandbox, the default is `off`.

- **Values:** `off`, `credentials` (Credentials only), `standard`, `strict`
- **Default:** `standard`
- **Set in:** user or project settings; a project can only choose a stricter value
- **Applies:** at once

### `/sandbox/profile/head`

**Main agent sandbox level.** Choose how strictly AFT limits a main agent's shell commands. This is also the level for the main session of OpenCode, Pi and OMP. The old value `relaxed` means `standard`.

- **Values:** `off`, `credentials` (Credentials only), `standard`, `strict`
- **Default:** `credentials`
- **Set in:** user or project settings; a project can only choose a stricter value
- **Applies:** at once

### `/sandbox/write_allow`

**Extra writable folders.** List more absolute folders that commands may write to at the Strict level. At Credentials only and Standard, such a folder stays writable inside one that you list in `/sandbox/write_deny`.

- **Values:** a list of full folder paths
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox/write_deny`

**Extra protected folders.** List more absolute folders that sandboxed commands may not change. The project itself and folders that you approved stay writable. It counts at Credentials only and Standard; Strict already allows less. You can list the folder that holds all your projects: each command can then change only its own project in it. A folder inside the project can be listed, too. If `/sandbox/write_allow` names the same folder, it is protected. On Linux, this needs bubblewrap, and a folder that doesn't exist yet isn't protected. AFT's file tools don't use this list; for them, see `/file_access/outside_project`.

- **Values:** a list of at most 64 full folder paths; `~` means your home folder
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox/read_deny`

**Extra blocked paths.** List more absolute paths that agents may not read. File tools always refuse them; commands do when their sandbox is on. No approval opens them. Without CortexKit, a project's settings can add paths, but can't remove yours.

- **Values:** a list of full paths
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox/close_cortexkit_data`

**Keep file tools out of the CortexKit data folder.** When on, file tools refuse every path in the CortexKit data folder. A session can still read its own command output, worker checkouts and the staging folder. A Fonso whose project has no folder can also still use its own working folder, `prefrontal/agents/<agent id>/workspace`. This doesn't change what shell commands can reach.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings; a project can only turn it on
- **Applies:** at once

### `/sandbox/escape`

**Sandbox escape.** Choose whether a Fonso needs your approval to run a command outside its sandbox. Workers always need it, except for programs that you always allow in this project. Even with `ask`, a Fonso's command also runs without a card when you allowed all of its programs for the project.

- **Values:** `allow`, `ask` (Ask me)
- **Default:** `ask`
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox/programs`

**Programs that ask before they start.** These programs use your logins or work outside the sandbox. When a Fonso's command starts one, you're asked. Add your own programs, or let one run inside the sandbox without a question.

- **Values:** `ask` (Ask me), `inside` (Run inside the sandbox)
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/sandbox/worker_escape_route`

**Worker requests to run outside the sandbox.** Who first sees a worker's request to run one command outside its sandbox. "Ask the worker's Fonso" sends it to the Fonso that started the worker when that Fonso's sandbox is looser than the worker's. The Fonso can run the command itself, decline, or pass the request to you, but it can never approve it. Otherwise the request comes to you. A project can choose "Ask you" but not "Ask the worker's Fonso".

- **Values:** `person` (Ask you), `head` (Ask the worker's Fonso)
- **Default:** `person`
- **Set in:** user or project settings; a project can only choose a stricter value
- **Applies:** at once

### `/secrets`

**Sign-ins.** Choose how a Fonso's commands use your sign-ins.

### `/secrets/local`

**Sign-in cards.** Cards for sudo, SSH and Git sign-ins.

### `/secrets/local/enabled`

**Ask before a Fonso's command uses your sign-ins.** When a command needs your password for sudo, your SSH key or your Git login, a card asks you. The command uses it, and the Fonso never sees it. On Windows there is no card for sudo. If the sandbox is off, a command can also use your SSH keys without a card.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/bash`

**Shell commands.** Control how agents run shell commands and how AFT handles their output.

### `/bash/changed_files`

**Report changed files.** After each shell command, report the project files that the command changed. Changes that another program made at the same time can appear in the report, too.

- **Values:** `off`, `list` (List of files), `diff` (Changes)
- **Default:** `off`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/bash/enabled`

**Allow shell commands.** Let agents run shell commands; when off, AFT refuses every shell command.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/rewrite`

**Rewrite common commands.** Run common commands such as cat, grep, find and ls through AFT's own tools, for faster and shorter output.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/compress`

**Shorten command output.** Shorten the output of common build, test and Git commands so agents read less noise.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/project_filters`

**Project output filters.** Choose whether AFT uses every project's own output filters, even if you haven't approved that project's settings. This setting has no effect when Bash output compression is off. Such a filter can hide errors from the agent, so trust a project before you let it use its own.

- **Values:** `always`, `trusted_only` (Trusted projects only)
- **Default:** `trusted_only`
- **Set in:** your user settings only
- **Applies:** at once

### `/bash/background`

**Allow background commands.** Let agents run long shell commands in the background.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/bash/host_fallback`

**Fall back to host shell.** When AFT's command service is down, run shell commands directly on this machine after you approve each one.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** when the coding app next starts, at the latest
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/subagent_background`

**Subagent background commands.** Let subagents run shell commands in the background.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** when the coding app next starts, at the latest
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/detach_on_user_message`

**Stop waiting on new message.** Stop waiting on a long shell command when you send a new message. When off, the text `&detach` in a message still ends the wait.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** to new sessions
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/match_unreadable_text`

**Check unreadable commands by text.** In OpenCode 2, check a shell command that AFT cannot read against your permission rules by its text instead of always asking you.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** at once
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/db_schema_hints`

**Database schema hints.** Add a database schema hint when a command fails on a missing SQLite table or column. This doesn't work on Windows.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/long_running_reminder_enabled`

**Running command reminders.** Remind the agent from time to time that a background shell command is still running.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/long_running_reminder_interval_ms`

**Reminder interval (milliseconds).** Remind the agent this often, in milliseconds, that a background command is still running.

- **Values:** a whole number above 0
- **Default:** `600000`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/foreground_wait_window_ms`

**Move to background after (milliseconds).** Move a shell command to the background after it runs for this many milliseconds.

- **Values:** a whole number above 0; AFT uses at least 5000
- **Default:** `15000`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/watch_sync_max_ms`

**Maximum watch wait (milliseconds).** Set the longest time, in milliseconds, that one wait on a background command can block the agent. This limit is for the main session in OpenCode, Pi and OMP. In CortexKit, a Fonso is told when a command ends, and workers use `/bash/worker_wait_max_ms`.

- **Values:** a whole number above 0; AFT uses at least 1000 and at most 1800000
- **Default:** `120000`
- **Set in:** user or project settings
- **Applies:** at once
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/worker_wait_max_ms`

**Maximum subagent wait (milliseconds).** Set the longest time, in milliseconds, that a subagent waits on one command before it gets control back. The command keeps running after the wait ends. The limit also applies when a main agent waits for a command to finish.

- **Values:** a whole number, 60000 or more
- **Default:** `1800000`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/priority`

**Priority of commands and indexing.** Choose Give way to your apps if builds, tests and other commands of your Fonsos, or the indexing of a new project, slow your own apps down. Those then stay quick, but large builds and the first index take longer, on a Mac several times as long.

- **Values:** `low` (Give way to your apps), `normal`
- **Default:** `normal`
- **Set in:** your user settings only
- **Applies:** at once

### `/bash/linux_scope`

**Linux command scopes.** On Linux, group each shell command's processes so AFT can limit and stop them together. It needs systemd. Interactive commands in a sandbox don't use it. Commands in such a group can keep running while AFT restarts.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** your user settings only
- **Applies:** at once
- **Works on:** Linux only

### `/bash/linux_scope_max_runtime_secs`

**Command scope time limit (seconds).** On Linux, stop a shell command that runs longer than this many seconds unless it sets its own time limit.

- **Values:** a whole number from 1 to 4294967295
- **Default:** `86400`
- **Set in:** your user settings only
- **Applies:** at once
- **Works on:** Linux only

### `/bash/memory_limit_mib`

**Command memory limit (MiB).** Limit the memory, in MiB, that each local shell command can use. It doesn't count for remote builds.

- **Values:** a whole number from 1 to 4294967295
- **Default:** not set: no limit
- **Set in:** user or project settings; a project can only lower it
- **Applies:** at once

### `/bash/disclaim_privacy`

**Withhold macOS privacy access.** On macOS, stop agent shell commands from using the privacy access that macOS gave the app; other systems ignore this setting. Commands then can't open folders such as Downloads with that access, but AFT's own file tools still can.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings; a project can only turn it on
- **Applies:** at once
- **Works on:** macOS only

### `/bash/powershell_tool`

**Pi PowerShell tool.** In Pi, add the PowerShell tool when Pi does not report which of its tools are on.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** to new sessions
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bash/env`

**Environment variables.** Set environment variables for every local shell command that agents run. AFT refuses names that could change which program or code runs, such as `LD_PRELOAD`, `NODE_OPTIONS` or `GIT_SSH`. Don't put secrets here.

- **Values:** names with text values
- **Default:** empty
- **Set in:** user or project settings; a project's values count only after you trust the project, and yours win
- **Applies:** at once

### `/bash/filters`

**Command output filters.** Define your own filters for command output. A project can bring its own filters too. A settings file can define up to 50 filters, each up to 4 KiB. Your own filters always count; for those of a project, see `/bash/project_filters`.

- **Values:** one entry for each name you choose, with the settings below
- **Default:** none
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/filter`

**Filter details.** Say which commands the filter is for.

### `/bash/filters/filter/matches`

**Commands to match.** The names of the programs whose output the filter shortens.

- **Values:** a list of program names without spaces
- **Default:** the filter's own name
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/filter/description`

**Description.** A note about the filter for people. It changes nothing in the output.

- **Values:** text
- **Default:** not set
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/strip`

**Text to remove.** Remove lines from the output.

### `/bash/filters/strip/patterns`

**Patterns to remove.** AFT removes each line that one of these patterns matches.

- **Values:** a list of regular expressions
- **Default:** empty
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/truncate`

**Long lines.** Shorten long lines.

### `/bash/filters/truncate/line_max`

**Maximum characters per line.** AFT cuts longer lines in the middle.

- **Values:** a whole number of characters
- **Default:** no limit
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/cap`

**Line limit.** Limit the number of lines.

### `/bash/filters/cap/max_lines`

**Maximum lines.** AFT leaves out the lines that go beyond this number.

- **Values:** a whole number; with 0, the agent sees no output
- **Default:** no limit
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/cap/keep`

**Which lines to keep.** Which part stays when the output is too long.

- **Values:** `head` (the beginning and the last few lines), `tail` (the end), `middle` (half from the beginning, half from the end)
- **Default:** `tail`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/class_cap`

**Line limit by category.** Limit the lines of one kind, such as warnings, before the general limit counts.

### `/bash/filters/class_cap/class`

**Category.** The kind of line that the patterns find.

- **Values:** `error`, `warning`, `failure`, `issue`, `list`, `inventory`, `timing`
- **Default:** `list`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/class_cap/max`

**Maximum lines in the category.** How many lines of this kind stay.

- **Values:** a whole number
- **Default:** a number that fits the kind
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/class_cap/patterns`

**Category patterns.** A line belongs to the kind when one of these patterns matches it.

- **Values:** a list of regular expressions
- **Default:** empty
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/shortcircuit`

**Replace matching output.** Replace the whole output with one text, for example when a tool found nothing.

### `/bash/filters/shortcircuit/when`

**When to replace output.** AFT replaces the output when this pattern matches it. It needs a replacement text, too.

- **Values:** a regular expression
- **Default:** not set
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/shortcircuit/replacement`

**Replacement text.** The text that the agent sees instead.

- **Values:** text
- **Default:** not set
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/filters/ansi`

**Terminal formatting.** Colors and other terminal formatting.

### `/bash/filters/ansi/strip`

**Remove terminal formatting.** Remove colors and other terminal formatting from the output.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/bash/runon_env`

**Variables sent to remote runs.** Choose which variables set in bash.env also go to commands on the remote build server. A project's values never leave this computer.

- **Values:** a list of variable names from `/bash/env`
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/edit_mode`

**Edit style.** Choose how agents read and edit files. With `hashline`, each line that an agent reads carries a tag, and the agent's edits name those tags.

- **Values:** `default` (Find and replace), `hashline` (Tagged lines)
- **Default:** `default`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/format_on_edit`

**Format after edits.** Format each file with its language's formatter after an agent edits it. It finds the formatter from your project's own files, such as `biome.json`, `.prettierrc`, `Cargo.toml` or `go.mod`.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** at once

### `/formatter`

**Formatter per language.** Choose a formatter for each language, instead of AFT's default.

- **Values:** one entry for each language, such as `typescript`, `python`, `rust`, `go` or `nix`, set to `biome`, `oxfmt`, `prettier`, `deno`, `ruff`, `black`, `rustfmt`, `goimports`, `gofmt`, `nixfmt` (only for `nix`) or `none`
- **Default:** empty
- **Set in:** user or project settings
- **Applies:** at once

### `/formatter_timeout_secs`

**Formatter time limit (seconds).** Stop a formatter that runs longer than this many seconds and report formatting as skipped.

- **Values:** a whole number from 1 to 600
- **Default:** `10`
- **Set in:** your user settings only
- **Applies:** at once

### `/validate_on_edit`

**Validation after edits.** Check each file after an agent edits it. When this isn't set, AFT runs no extra check.

- **Values:** `syntax` (Syntax only), `full` (Syntax and types)
- **Default:** not set: no extra check
- **Set in:** user or project settings
- **Applies:** at once

### `/checker`

**Type checker per language.** Choose a type checker for each language, instead of AFT's default.

- **Values:** one entry for each language, such as `typescript`, `python`, `rust` or `go`, set to `tsc`, `tsgo`, `biome`, `pyright`, `ruff`, `cargo`, `go`, `staticcheck` or `none`
- **Default:** empty
- **Set in:** user or project settings
- **Applies:** at once

### `/type_checker_timeout_secs`

**Type checker time limit (seconds).** Stop a type checker that runs longer than this many seconds.

- **Values:** a whole number from 1 to 600
- **Default:** `30`
- **Set in:** your user settings only
- **Applies:** at once

### `/backup`

**Undo backups.** Set how AFT keeps undo backups of the files that agents change.

### `/backup/enabled`

**Local history.** Save earlier versions of files so a Fonso can undo changes or restore a checkpoint. Turning this off stops new copies. It does not delete earlier ones. Changes made while it is off cannot be undone with AFT.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** your user settings only
- **Applies:** at once

### `/backup/max_depth`

**Undo steps per file.** Set how many undo steps AFT keeps for each file.

- **Values:** a whole number above 0
- **Default:** `20`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/backup/max_file_size`

**Maximum file size (bytes).** Set the largest file, in bytes, that AFT backs up before an edit; zero turns automatic backups off. The default is 64 MiB. An agent can still change a larger file, but nobody can undo that change with AFT.

- **Values:** a whole number, 0 or more
- **Default:** `67108864`
- **Set in:** user or project settings
- **Applies:** at once

### `/github`

**GitHub.** Choose what agents can do on GitHub.

### `/github/shim`

**GitHub bots.** Not set: agents write on GitHub as a bot wherever one is connected, and use gh as usual everywhere else. On: they can write only where a bot is connected. Off: they always use your own sign-in. See "GitHub commands" under Security for what this can and can't stop.

- **Values:** `true` or `false`
- **Default:** not set
- **Set in:** your user settings only
- **Applies:** at once

### `/github/read`

**Read issues and pull requests.** Let agents read issues and pull requests through AFT. Turning on comment posting also turns this on.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/github/write`

**Post and edit comments.** Let agents post and edit comments on issues and pull requests, which also lets them read these.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/git`

**Git.** Choose how commits that agents make name a co-author.

### `/git/co_author`

**Co-author credit.** Add a co-author to commits that agents make: off, auto, or a `Name <email>` that you choose.

- **Values:** `off`, `auto` (the GitHub identity of the Fonso behind the commit) or a name and address in the form `Name <email>`
- **Default:** `off`
- **Set in:** user or project settings
- **Applies:** at once

### `/indexes`

**Background indexes.** Choose which search indexes AFT builds in the background. A project's setting can turn an index off, but can't turn on one that you turned off.

### `/indexes/trigram`

**Text index.** Build a text index that makes grep, glob and search faster; when off, they scan the folder.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** when a session next opens in the project

### `/indexes/semantic`

**Meaning search index.** Build an index that lets search find code by meaning; it can download a model and use CPU.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** when a session next opens in the project

### `/indexes/callgraph`

**Call graph index.** Build an index of which functions call which, for the call graph tool and search.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** when a session next opens in the project

### `/search`

**Search.** Settings for AFT's code search.

### `/search/rerank`

**Result reranking.** Reorder the top search results with a ranking model.

### `/search/rerank/backend`

**Provider.** Choose the reranking provider. Without CortexKit, the default is `off`. `onnx` downloads a model and uses a lot of processor time. `remote` sends your question and pieces of your code to the server you choose.

- **Values:** `off`, `onnx` (Local ONNX model), `remote` (Remote server), `synapse` (Local AI Engine)
- **Default:** `synapse`
- **Set in:** user or project settings; a project can only choose `off`
- **Applies:** at once

### `/search/rerank/model`

**Model.** Choose the reranking model; a remote server needs one, and Local AI Engine uses its default when none is set.

- **Values:** the name of a model; for `onnx`: `bge-reranker-base`, `bge-reranker-v2-m3`, `jina-reranker-v1-turbo` or `gte-reranker-modernbert-base`
- **Default:** `bge-reranker-base` for `onnx`; with Local AI Engine, its own default; a remote server needs one
- **Set in:** your user settings only
- **Applies:** at once

### `/search/rerank/endpoint`

**Server address.** Set the base address of the remote reranking server. AFT adds `/rerank` to the address. Put `tei+` in front of it for a Hugging Face TEI server.

- **Values:** an address that starts with `http://` or `https://`; `{env:NAME}` takes the text from an environment variable
- **Default:** not set
- **Set in:** your user settings only
- **Applies:** at once

### `/search/rerank/api_key`

**API key credential.** Name the CortexKit vault credential for the remote reranking server using a `{vault:<credential id>}` reference. Never put the key itself here; AFT refuses it.

- **Values:** `{vault:<credential id>}`; without CortexKit, `{env:NAME}`
- **Default:** not set
- **Set in:** your user settings only
- **Applies:** at once

### `/search/rerank/top_n`

**Results to rerank.** Set how many of the top search results get reordered.

- **Values:** a whole number above 0; AFT uses at most 200, and each provider has its own lower limit
- **Default:** `20`
- **Set in:** your user settings only
- **Applies:** at once

### `/search/rerank/timeout_ms`

**Reranking time limit (milliseconds).** Keep the original result order when reranking takes longer than this many milliseconds.

- **Values:** a whole number above 0; AFT uses at least 50 and at most 15000
- **Default:** `1500`
- **Set in:** your user settings only
- **Applies:** at once

### `/semantic`

**Meaning search.** Choose the service that powers meaning search, and how AFT connects to it.

### `/semantic/backend`

**Provider.** Choose the embedding provider for meaning search. Without CortexKit, the default is `fastembed`, which runs on this computer. With `openai_compatible`, AFT sends pieces of your code to the server you choose.

- **Values:** `fastembed`, `openai_compatible` (OpenAI-compatible), `ollama`, `synapse` (Local AI Engine)
- **Default:** `synapse`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/semantic/model`

**Model.** Choose the embedding model; Local AI Engine uses its default model when none is set. For an OpenAI-compatible or Ollama server, name a model that the server has. A new model makes AFT build the index again.

- **Values:** the name of a model
- **Default:** with Local AI Engine, its own default; otherwise `all-MiniLM-L6-v2`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/semantic/base_url`

**Server address.** Set the base address of the embedding provider's server; OpenAI-compatible providers need one.

- **Values:** an address that starts with `http://` or `https://`; `{env:NAME}` takes the text from an environment variable
- **Default:** `http://localhost:11434` for Ollama, otherwise not set
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/semantic/api_key`

**API key credential.** Name the CortexKit vault credential for the embedding provider using a `{vault:<credential id>}` reference. Never put the key itself here; AFT refuses it. A new key works within five minutes.

- **Values:** `{vault:<credential id>}`; without CortexKit, `{env:NAME}`
- **Default:** not set
- **Set in:** your user settings only
- **Applies:** at once

### `/semantic/timeout_ms`

**Indexing request time limit (milliseconds).** Set the starting time limit, in milliseconds, for each embedding request; AFT raises it for large or slow batches.

- **Values:** a whole number above 0; AFT uses at most 120000
- **Default:** `25000`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/semantic/query_timeout_ms`

**Search time limit (milliseconds).** Wait up to this many milliseconds for the embedding of a search query. After that, the search uses words only.

- **Values:** a whole number above 0; AFT uses at least 500 and at most 30000
- **Default:** `3000`
- **Set in:** your user settings only
- **Applies:** at once

### `/semantic/query_instruction`

**Search instruction.** Choose the instruction that AFT sends to the embedding model with each search query.

- **Values:** `auto` (what the model's maker advises), `off` or your own text
- **Default:** `auto`
- **Set in:** user or project settings
- **Applies:** at once

### `/semantic/max_batch_size`

**Maximum batch size.** Set the most items that AFT sends to the embedding provider in one batch.

- **Values:** a whole number above 0; AFT uses at most 1024
- **Default:** `64`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/semantic/max_input_tokens`

**Maximum input size (tokens).** Set the most tokens a remote embedding provider gets per item; a change rebuilds the index.

- **Values:** a whole number above 0
- **Default:** not set: AFT keeps each item short enough for small models
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/semantic/max_files`

**Maximum files.** Set the most project files that meaning search indexes. Meaning search doesn't find files past this number; text search still does.

- **Values:** a whole number above 0
- **Default:** `20000`
- **Set in:** user or project settings
- **Applies:** to new sessions

### `/inspect`

**Code health.** Set up code health checks for the project.

### `/inspect/enabled`

**Allow code health checks.** Let agents run code health checks.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings
- **Applies:** at once

### `/inspect/diagnostics_timeout_ms`

**Error check time limit (milliseconds).** Wait up to this many milliseconds for language servers to report errors during a health check.

- **Values:** a whole number above 0; AFT uses at least 10000 and at most 600000
- **Default:** `120000`
- **Set in:** user or project settings; a project can only raise it
- **Applies:** at once

### `/inspect/tier2_pass_timeout_ms`

**Deep scan time limit (milliseconds).** Stop one deep code scan after this many milliseconds.

- **Values:** a whole number above 0
- **Default:** `600000`
- **Set in:** user or project settings
- **Applies:** at once

### `/inspect/categories`

**Checks to run.** Choose which kinds of code health checks run.

### `/inspect/categories/diagnostics`

**Errors and warnings.** Report errors and warnings from the project's language servers.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/todos`

**To-do comments.** Find to-do comments in the code.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/dead_code`

**Unused code.** Find code that nothing uses.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/unused_exports`

**Unused exports.** Find exports that no other file uses.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/duplicates`

**Duplicate code.** Find blocks of code that repeat in more than one place.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/cycles`

**Dependency cycles.** Find files and modules that depend on each other in a loop.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/categories/complexity`

**Complex code.** Find functions that are hard to follow because they are too complex.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/inspect/duplicates`

**Duplicate code options.** Settings for the duplicate code check.

### `/inspect/duplicates/expected_mirrors`

**Expected mirrored files.** List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Values:** a list, with the settings below
- **Default:** empty
- **Set in:** user or project settings
- **Applies:** at once

### `/inspect/duplicates/expected_mirrors/source`

**Source pattern.** The original files, as a path pattern. The pattern can have wildcards, such as `plugin/**`, and starts at the project folder.

- **Values:** text
- **Default:** none; each entry needs one
- **Set in:** user or project settings
- **Applies:** at once

### `/inspect/duplicates/expected_mirrors/mirror`

**Mirror pattern.** Their copies, as a path pattern. Write it in the same way.

- **Values:** text
- **Default:** none; each entry needs one
- **Set in:** user or project settings
- **Applies:** at once

### `/lsp`

**Language servers.** Set up the language servers that check code for errors.

### `/lsp/idle_minutes`

**Idle shutdown (minutes).** Stop a language server after its repository goes this many minutes without AFT tool use.

- **Values:** a whole number; AFT uses at least 5 and at most 1440
- **Default:** `60`
- **Set in:** user or project settings; a project can only lower it
- **Applies:** at once

### `/lsp/idle_shutdown`

**Shut down idle servers.** Stop language servers that sit idle, to free memory.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it on
- **Applies:** at once

### `/lsp/max_servers`

**Maximum running servers.** Set the most language servers that can run at once; AFT stops the least recently used one first.

- **Values:** a whole number, 0 or more; with 0, AFT starts none
- **Default:** `8`
- **Set in:** user or project settings; a project can only lower it
- **Applies:** at once

### `/lsp/worker_rust_analyzers`

**Maximum worker rust-analyzers.** Set the most rust-analyzer processes that subagent sessions can run at once.

- **Values:** a whole number, 0 or more; with 0, AFT starts none
- **Default:** `2`
- **Set in:** user or project settings; a project can only lower it
- **Applies:** at once

### `/lsp/servers`

**Custom language servers.** Add language servers of your own, each under a name you choose. Use the name of a built-in server to change that server.

- **Values:** one entry for each name you choose, with the settings below
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/extensions`

**File extensions.** The file endings that this server handles, such as `.tf` and `.tfvars`.

- **Values:** a list of file endings
- **Default:** for a built-in server, its own; a new server needs some
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/binary`

**Command.** The program that AFT starts.

- **Values:** a program name or a full path
- **Default:** for a built-in server, its own; a new server needs one
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/args`

**Arguments.** Arguments for the program.

- **Values:** a list
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/root_markers`

**Project root markers.** Files or folders that mark the top of a project. AFT looks for them from the opened file upward.

- **Values:** a list of file or folder names
- **Default:** `.git`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/disabled`

**Disabled.** Turn this server off, but keep its other settings.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/env`

**Environment variables.** More environment variables for the program.

- **Values:** names with text values
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/servers/initialization_options`

**Startup options.** Options that AFT sends to the server when it starts. With text that isn't valid JSON, the server doesn't start.

- **Values:** JSON, written as text
- **Default:** not set
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/disabled`

**Disabled built-in servers.** List the built-in language servers that AFT must not start.

- **Values:** a list of server names, such as `typescript`, `python` (Pyright), `rust`, `go`, `bash`, `yaml`, `dockerfile`, `clangd` or `biome`
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/lsp/python`

**Python language server.** Choose the Python language server. Automatic uses Pyright while ty is experimental.

- **Values:** `pyright`, `ty`, `auto` (Automatic)
- **Default:** `auto`
- **Set in:** user or project settings
- **Applies:** at once

### `/lsp/diagnostics_on_edit`

**Wait for errors after edits.** After each edit, wait for language servers to report errors in the file.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** at once

### `/lsp/auto_install`

**Install servers automatically.** Install the language servers a project needs automatically; when off, you install them yourself.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** your user settings only
- **Applies:** at once

### `/lsp/grace_days`

**Minimum release age (days).** Install only language server versions that were released at least this many days ago. The wait protects you from a bad release that is withdrawn soon after it appears. Versions that you pin with `/lsp/versions` don't wait.

- **Values:** a whole number above 0
- **Default:** `7`
- **Set in:** your user settings only
- **Applies:** at once

### `/lsp/versions`

**Pinned versions.** Pin language servers to exact versions.

- **Values:** one entry for each npm package or GitHub project, such as `"typescript-language-server": "5.0.0"` or `"clangd/clangd": "21.1.0"`
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/revision_reads`

**Read past file versions.** Let agents read a file as it was at a past Git revision, such as a branch, tag or commit.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** at once

### `/url_fetch_allow_private`

**Fetch from private networks.** Let agents fetch web pages from private network, loopback and link-local addresses. Turn it on only if agents need pages from your own network. A web page could otherwise lead an agent to devices there.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** at once

### `/remote_exec`

**Remote runs.** Run commands on a remote build server when an agent asks for it. It needs the Remote Builds module.

### `/remote_exec/enabled`

**Allow remote runs.** Let agents run commands on a Linux, Windows or macOS build server. Remote Builds decides which of them you have.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings; a project can only turn it off
- **Applies:** at once

### `/remote_exec/default_demand`

**Default runner.** Choose the runner that a remote run uses when the agent names none. For Linux, add ,net to request internet access or ,offline to rule it out; otherwise Remote Builds settings decide.

- **Values:** `linux`, `windows` or `macos`, with Linux options such as `linux,4c`, `linux,net` or `linux,offline`
- **Default:** not set: `linux`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/shell`

**Shell environment.** Set up the environment that shell commands start with.

### `/shell/env_provider`

**Project environment loader.** Load each project's environment variables before shell commands run.

### `/shell/env_provider/kind`

**Loader type.** Choose the program that loads the environment: mise, direnv (not on Windows) or your own command.

- **Values:** `mise`, `direnv`, `custom` (Your own command)
- **Default:** none; needed when you use a loader
- **Set in:** your user settings only
- **Applies:** at once

### `/shell/env_provider/command`

**Loader command.** Set the command that prints the project's environment; a custom loader needs one. The command must print one JSON object with text values.

- **Values:** a list: the program, then its arguments
- **Default:** `mise env --json` for mise and `direnv export json` for direnv; your own loader needs one
- **Set in:** your user settings only
- **Applies:** at once

### `/shell/env_provider/timeout_ms`

**Loader time limit (milliseconds).** Stop the environment loader after this many milliseconds. If the loader fails or takes too long, the command still runs, without the project's environment, and says so.

- **Values:** a whole number from 100 to 10000
- **Default:** `2000`
- **Set in:** your user settings only
- **Applies:** at once

### `/shell/env_provider/watch`

**Reload trigger files.** List the files whose changes make a custom loader run again. Without any, your loader runs before every command.

- **Values:** a list of file names
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once

### `/index`

**Always-indexed folders.** Keep search indexes for folders that you choose, even when no session is open in them.

### `/index/roots`

**Folders.** List the folders to keep indexed and the indexes to build for each folder.

- **Values:** a list, with the settings below
- **Default:** empty
- **Set in:** your user settings only
- **Applies:** at once if no session is open in the folder, otherwise when a session next opens there

### `/index/roots/path`

**Folder.** The folder to keep indexed.

- **Values:** the full path of a folder; `~` means your home folder
- **Default:** none; each entry needs one
- **Set in:** your user settings only
- **Applies:** with `/index/roots`

### `/index/roots/indexes`

**Indexes.** The indexes to build for this folder. `semantic` also needs the text index, so AFT adds `search` for you.

- **Values:** a list with one or more of `search`, `semantic` and `callgraph`
- **Default:** none; each entry needs one
- **Set in:** your user settings only
- **Applies:** with `/index/roots`

### `/gh_shim`

**Managed gh program.** Choose which program runs AFT's managed gh command.

### `/gh_shim/binary_path`

**Program path.** Set the absolute path of the AFT program that runs the managed gh command; by default, the running one. You need this only to test another build of AFT.

- **Values:** the full path of a program
- **Default:** the AFT program that is running
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/storage`

**Storage.** Set where AFT keeps its data on this machine.

### `/storage/cache_dir`

**Cache folder.** Choose where AFT keeps its disk caches. The folder must already exist, on a different disk from AFT's storage. AFT makes its own `aft` folder in it. If the disk is missing, AFT works without its caches until it is back. AFT builds new caches after a change and doesn't move the old ones. To go back to the storage folder, choose `main_disk`; removing the setting keeps the caches off.

- **Values:** `{"kind": "default"}` (default location), `{"kind": "main_disk"}` (inside AFT's storage folder) or `{"kind": "dir", "path": "/your/folder"}` (a folder of your choice)
- **Default:** `{"kind": "default"}`
- **Set in:** your user settings only
- **Applies:** after AFT restarts

### `/durability`

**Disk write safety.** Set how AFT makes sure its own files reach the disk.

### `/durability/macos_full_sync`

**Full macOS disk flush.** Make AFT's file writes survive a power loss, at some cost in speed, when this machine's operating system supports it. Without it, a power loss can cost you the last few writes. A crash of AFT or macOS costs nothing extra.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** at once
- **Works on:** macOS only

### `/idle`

**Idle cleanup.** Set how long AFT keeps index data for folders and checkouts that no session is using.

### `/idle/root_ttl_minutes`

**Idle folder cleanup (minutes).** Free a folder's search indexes from memory after this many minutes without tool use. AFT loads the indexes again when a tool next needs them.

- **Values:** a whole number; AFT uses at least 5 and at most 30
- **Default:** `30`
- **Set in:** user or project settings
- **Applies:** at once

### `/idle/checkout_hours`

**Idle checkout cleanup (hours).** Delete a checkout's index after it goes unused for this many hours; the next use builds it again. The default is one week. AFT keeps the index of a project with an open session, and of the folders in `/index/roots`.

- **Values:** a whole number; AFT uses at least 1 and at most 8760
- **Default:** `168`
- **Set in:** user or project settings
- **Applies:** at once

### `/experimental`

**Experimental features.** Turn on features that are still experimental and may change between releases.

### `/experimental/lsp_ty`

**Run ty alongside Pyright.** Check Python types with the experimental ty checker as well as Pyright.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** user or project settings
- **Applies:** at once

### `/memory`

**Memory profile.** Choose lean to use less memory with slower builds, or balanced; by default, AFT picks from this machine's RAM.

- **Values:** `lean`, `balanced`
- **Default:** `lean` below 8 GiB of memory, otherwise `balanced`; also `balanced` when AFT can't read the memory size
- **Set in:** your user settings only
- **Applies:** at once

### `/$schema`

**Editor schema address.** Link to the schema that lets editors check and complete this file.

- **Values:** text
- **Default:** not set
- **Set in:** user or project settings
- **Applies:** in your editor only
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/configure_warnings_delivery`

**Missing tool warnings.** Choose how AFT tells you that a formatter, type checker or language server is missing.

- **Values:** `toast` (Pop-up notice), `log` (Log file only), `chat` (Message in the chat)
- **Default:** `toast`
- **Set in:** user or project settings
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/disabled_tools`

**Disabled tools.** List the AFT tools to turn off; by default, the move and delete tools are off. Your list replaces the default list, so an empty list turns every tool on. In CortexKit, this setting does nothing: the role of the Fonso or worker decides its tools.

- **Values:** a list of tool names
- **Default:** `aft_delete`, `aft_move`
- **Set in:** user or project settings; a project can only add tools, and can't turn off undo or a tool that replaces one of the coding app's own
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/pi`

**Pi and OMP.** Settings that apply only to the Pi and OMP agent apps. Used by only AFT's plugins for coding apps, not agents that run in CortexKit.

### `/pi/tool_presentation`

**OMP tool placement.** In Pi and OMP, choose whether AFT tools show at the top level or where the host puts them.

- **Values:** `top_level` or `host_default`
- **Default:** `top_level`
- **Set in:** user or project settings
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/pi/external_access_ask`

**Ask before outside access.** In Pi, ask before an AFT tool reaches a path outside the project. Pi can ask only in its terminal window. In its print, JSON and RPC modes it allows the access without a question. OMP uses its own approval mode instead.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** user or project settings; a project can only turn it on
- **Applies:** when the coding app next starts, at the latest
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/approvals`

An old setting. Use the "Verify it's you" switch in the settings of Approvals instead.

### `/approvals/card_check`

An old setting. Use the "Verify it's you" switch in the settings of Approvals instead.

### `/auto_update`

**Automatic updates.** In OpenCode, update the AFT plugin automatically when a newer version is published. It works only when your OpenCode settings name the plugin without a version. AFT's setup writes a version, so update with `npx @cortexkit/aft@latest doctor --fix`.

- **Values:** `true` or `false`
- **Default:** `true`
- **Set in:** your user settings only
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/bridge`

**Plugin connection.** Tune the connection between the agent plugin and AFT. Used by only AFT's plugins for coding apps, not agents that run in CortexKit.

### `/bridge/request_timeout_ms`

**Request time limit (milliseconds).** Fail a request from the plugin to AFT after this many milliseconds; raise it on slow file systems.

- **Values:** a whole number, 1000 or more
- **Default:** `30000`
- **Set in:** your user settings only
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/subc`

**Connection to CortexKit.** Choose how the agent plugin connects to AFT. Used by only AFT's plugins for coding apps, not agents that run in CortexKit.

### `/subc/connection_file`

**Connection file.** Set the connection file of the CortexKit service, so that the plugin uses the AFT that CortexKit runs instead of starting its own.

- **Values:** the full path of the file
- **Default:** not set: the plugin starts its own AFT
- **Set in:** your user settings only
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/subc/client_reaper`

**Forget deleted checkouts.** Disconnect from a checkout after its folder goes missing; off by default.

- **Values:** `true` or `false`
- **Default:** `false`
- **Set in:** your user settings only
- **Applies:** when the coding app next starts
- **Used by:** only AFT's plugins for coding apps, not agents that run in CortexKit

### `/restrict_to_project_root`

An old setting. Use `/file_access/outside_project` instead.

### `/dev`

Settings for AFT's own speed and quality tests.

### `/dev/text_overrides`

For AFT's own speed and quality tests. Leave it out.

### `/harnesses`

**Per-agent overrides.** Give a setting another value for one coding app only. Put the name of the app under `harnesses`, for example `{"harnesses": {"pi": {"format_on_edit": true}}}`. The names are `opencode` and `pi`; OMP uses `pi`. Used by the plugins only: agents that run in CortexKit don't have such values.

### `/harnesses/edit_mode`

As `/edit_mode`, for one coding app only.

### `/harnesses/format_on_edit`

As `/format_on_edit`, for one coding app only.

### `/harnesses/revision_reads`

As `/revision_reads`, for one coding app only.

### `/harnesses/formatter_timeout_secs`

As `/formatter_timeout_secs`, for one coding app only.

### `/harnesses/type_checker_timeout_secs`

As `/type_checker_timeout_secs`, for one coding app only.

### `/harnesses/validate_on_edit`

As `/validate_on_edit`, for one coding app only.

### `/harnesses/formatter`

As `/formatter`, for one coding app only.

### `/harnesses/checker`

As `/checker`, for one coding app only.

### `/harnesses/configure_warnings_delivery`

As `/configure_warnings_delivery`, for one coding app only.

### `/harnesses/disabled_tools`

As `/disabled_tools`, for one coding app only.

### `/harnesses/restrict_to_project_root`

As `/restrict_to_project_root`, for one coding app only.

### `/harnesses/inspect/enabled`

As `/inspect/enabled`, for one coding app only.

### `/harnesses/inspect/diagnostics_timeout_ms`

As `/inspect/diagnostics_timeout_ms`, for one coding app only.

### `/harnesses/inspect/tier2_pass_timeout_ms`

As `/inspect/tier2_pass_timeout_ms`, for one coding app only.

### `/harnesses/inspect/categories/diagnostics`

As `/inspect/categories/diagnostics`, for one coding app only.

### `/harnesses/inspect/categories/todos`

As `/inspect/categories/todos`, for one coding app only.

### `/harnesses/inspect/categories/dead_code`

As `/inspect/categories/dead_code`, for one coding app only.

### `/harnesses/inspect/categories/unused_exports`

As `/inspect/categories/unused_exports`, for one coding app only.

### `/harnesses/inspect/categories/duplicates`

As `/inspect/categories/duplicates`, for one coding app only.

### `/harnesses/inspect/categories/cycles`

As `/inspect/categories/cycles`, for one coding app only.

### `/harnesses/inspect/categories/complexity`

As `/inspect/categories/complexity`, for one coding app only.

### `/harnesses/inspect/duplicates/expected_mirrors`

As `/inspect/duplicates/expected_mirrors`, for one coding app only.

### `/harnesses/inspect/duplicates/expected_mirrors/source`

As `/inspect/duplicates/expected_mirrors/source`, for one coding app only.

### `/harnesses/inspect/duplicates/expected_mirrors/mirror`

As `/inspect/duplicates/expected_mirrors/mirror`, for one coding app only.

### `/harnesses/git/co_author`

As `/git/co_author`, for one coding app only.

### `/harnesses/pi/tool_presentation`

As `/pi/tool_presentation`, for one coding app only.

### `/harnesses/pi/external_access_ask`

As `/pi/external_access_ask`, for one coding app only.

### `/harnesses/bash/changed_files`

As `/bash/changed_files`, for one coding app only.

### `/harnesses/bash/enabled`

As `/bash/enabled`, for one coding app only.

### `/harnesses/bash/rewrite`

As `/bash/rewrite`, for one coding app only.

### `/harnesses/bash/compress`

As `/bash/compress`, for one coding app only.

### `/harnesses/bash/background`

As `/bash/background`, for one coding app only.

### `/harnesses/bash/host_fallback`

As `/bash/host_fallback`, for one coding app only.

### `/harnesses/bash/subagent_background`

As `/bash/subagent_background`, for one coding app only.

### `/harnesses/bash/detach_on_user_message`

As `/bash/detach_on_user_message`, for one coding app only.

### `/harnesses/bash/match_unreadable_text`

As `/bash/match_unreadable_text`, for one coding app only.

### `/harnesses/bash/db_schema_hints`

As `/bash/db_schema_hints`, for one coding app only.

### `/harnesses/bash/foreground_wait_window_ms`

As `/bash/foreground_wait_window_ms`, for one coding app only.

### `/harnesses/bash/watch_sync_max_ms`

As `/bash/watch_sync_max_ms`, for one coding app only.

### `/harnesses/bash/worker_wait_max_ms`

As `/bash/worker_wait_max_ms`, for one coding app only.

### `/harnesses/bash/priority`

As `/bash/priority`, for one coding app only.

### `/harnesses/bash/linux_scope`

As `/bash/linux_scope`, for one coding app only.

### `/harnesses/bash/linux_scope_max_runtime_secs`

As `/bash/linux_scope_max_runtime_secs`, for one coding app only.

### `/harnesses/bash/memory_limit_mib`

As `/bash/memory_limit_mib`, for one coding app only.

### `/harnesses/bash/disclaim_privacy`

As `/bash/disclaim_privacy`, for one coding app only.

### `/harnesses/bash/env`

As `/bash/env`, for one coding app only.

### `/harnesses/bash/filters`

As `/bash/filters`, for one coding app only.

### `/harnesses/bash/filters/filter/matches`

As `/bash/filters/filter/matches`, for one coding app only.

### `/harnesses/bash/filters/filter/description`

As `/bash/filters/filter/description`, for one coding app only.

### `/harnesses/bash/filters/strip/patterns`

As `/bash/filters/strip/patterns`, for one coding app only.

### `/harnesses/bash/filters/truncate/line_max`

As `/bash/filters/truncate/line_max`, for one coding app only.

### `/harnesses/bash/filters/cap/max_lines`

As `/bash/filters/cap/max_lines`, for one coding app only.

### `/harnesses/bash/filters/cap/keep`

As `/bash/filters/cap/keep`, for one coding app only.

### `/harnesses/bash/filters/class_cap/class`

As `/bash/filters/class_cap/class`, for one coding app only.

### `/harnesses/bash/filters/class_cap/max`

As `/bash/filters/class_cap/max`, for one coding app only.

### `/harnesses/bash/filters/class_cap/patterns`

As `/bash/filters/class_cap/patterns`, for one coding app only.

### `/harnesses/bash/filters/shortcircuit/when`

As `/bash/filters/shortcircuit/when`, for one coding app only.

### `/harnesses/bash/filters/shortcircuit/replacement`

As `/bash/filters/shortcircuit/replacement`, for one coding app only.

### `/harnesses/bash/filters/ansi/strip`

As `/bash/filters/ansi/strip`, for one coding app only.

### `/harnesses/bash/runon_env`

As `/bash/runon_env`, for one coding app only.

### `/harnesses/shell/env_provider/kind`

As `/shell/env_provider/kind`, for one coding app only.

### `/harnesses/shell/env_provider/command`

As `/shell/env_provider/command`, for one coding app only.

### `/harnesses/shell/env_provider/timeout_ms`

As `/shell/env_provider/timeout_ms`, for one coding app only.

### `/harnesses/shell/env_provider/watch`

As `/shell/env_provider/watch`, for one coding app only.

### `/harnesses/url_fetch_allow_private`

As `/url_fetch_allow_private`, for one coding app only.

### `/harnesses/search/rerank/backend`

As `/search/rerank/backend`, for one coding app only.

### `/harnesses/search/rerank/model`

As `/search/rerank/model`, for one coding app only.

### `/harnesses/search/rerank/endpoint`

As `/search/rerank/endpoint`, for one coding app only.

### `/harnesses/search/rerank/api_key`

As `/search/rerank/api_key`, for one coding app only.

### `/harnesses/search/rerank/top_n`

As `/search/rerank/top_n`, for one coding app only.

### `/harnesses/search/rerank/timeout_ms`

As `/search/rerank/timeout_ms`, for one coding app only.

### `/harnesses/file_access/outside_project`

As `/file_access/outside_project`, for one coding app only.

### `/harnesses/github/read`

As `/github/read`, for one coding app only.

### `/harnesses/github/write`

As `/github/write`, for one coding app only.

### `/harnesses/sandbox/write_allow`

As `/sandbox/write_allow`, for one coding app only.

### `/harnesses/sandbox/write_deny`

As `/sandbox/write_deny`, for one coding app only.

### `/harnesses/sandbox/read_deny`

As `/sandbox/read_deny`, for one coding app only.

### `/harnesses/lsp/diagnostics_on_edit`

As `/lsp/diagnostics_on_edit`, for one coding app only.

### `/harnesses/semantic/query_timeout_ms`

As `/semantic/query_timeout_ms`, for one coding app only.

### `/harnesses/semantic/query_instruction`

As `/semantic/query_instruction`, for one coding app only.

[//]: # (settings:end)

## Commands

AFT adds no `ck` commands of its own. These CortexKit commands work with it:

- `ck health aft` shows whether AFT is ready.
- `ck module logs aft` shows its log.
- `ck module restart aft` restarts it.
- `ck doctor` checks AFT with the rest of CortexKit.

AFT also has a command line tool of its own. You need Node.js for it. It is mainly for AFT without CortexKit, but the commands under "Clean up" and "Look closer" help in both cases. Add `--help` to a command to see all its options.

Set up and repair AFT as a plugin:

- `npx @cortexkit/aft@latest setup` adds AFT to your coding apps and lets you choose features. For one app only, add `--harness opencode`, `--harness pi` or `--harness omp`.
- `npx @cortexkit/aft@latest setup --plan` shows the features without changing anything. `--yes` accepts the suggested choices, and `--answers <file>` takes them from a file.
- `npx @cortexkit/aft@latest doctor` checks the plugin, the settings and the search model. It changes nothing.
- `npx @cortexkit/aft@latest doctor --fix` repairs what it can and asks before each step.
- `npx @cortexkit/aft@latest doctor --reconfigure` lets you choose the features again.

Look closer:

- `npx @cortexkit/aft@latest doctor lsp <file>` shows which language servers check a file, and why one didn't start.
- `npx @cortexkit/aft@latest doctor filters` lists the filters that shorten command output. Add `--show <name>` to read one.
- `npx @cortexkit/aft@latest doctor filters trust` trusts the current project. Its own filters and `/bash/env` values then count. `untrust` takes that back.
- `npx @cortexkit/aft@latest doctor --profile` shows what AFT spends time on. Add `--memory` for memory or `--writes` for disk writes.
- `npx @cortexkit/aft@latest doctor --issue` prepares a report about a problem. You read it first, and decide whether to send it.

Clean up:

- `npx @cortexkit/aft@latest backups purge --path <file or folder>` shows which copies would be deleted from this computer's undo history. Add `--yes` to delete them.
- `npx @cortexkit/aft@latest cache clean-old` deletes the old indexes after you moved the cache to another disk with `/storage/cache_dir`. Stop CortexKit first with `ck stack stop`, and start it again afterwards with `ck stack start`. The command lists the folders and asks.
- `npx @cortexkit/aft@latest doctor --clear` lets you choose which downloads to delete.

## Troubleshooting

### What `ck doctor` checks

| Finding | What to do |
| --- | --- |
| Free disk space is low. | Free some space. When the disk is full, AFT stops updating its indexes. |
| AFT couldn't check the free disk space. | Nothing, unless AFT has other problems. |
| AFT can't read its data format file, so it can't start. | Check that your account can open the file that doctor names. If it can, send a report with `ck doctor --issue`. |
| AFT's data needs a newer AFT. | Run `ck upgrade`. |
| AFT can't read its settings file. | Open the file at the line that doctor names, and correct it. |
| The settings file uses old setting names. | Run `ck doctor --fix`. It saves a copy of the file, changes old names to the new ones, and removes settings that no longer exist. |

The last finding is the only one that `ck doctor --fix` can repair.

### An agent doesn't have AFT's tools

Run `ck health aft`. If AFT isn't running, start it with `ck module start aft`, then start a new session. If you use AFT as a plugin, run `npx @cortexkit/aft@latest doctor`, and look at `/disabled_tools`.

### A command was refused because of the sandbox

- **It needs a folder outside the project:** add the folder to `/sandbox/write_allow`, or let the command run outside the sandbox once.
- **It needs `ps`, an app or a browser:** let it run outside the sandbox once.
- **On Linux:** at `strict`, the system needs Linux 6.2 or newer. For the other levels, install bubblewrap as shown under [The command sandbox](#the-command-sandbox).
- **On Windows:** the message names what is missing, such as a Windows update or PowerShell 7.

### An agent waits for an approval that you can't find

Open the Alfonso app on another device. A card can also be with the worker's Fonso. Cards for leaving the sandbox end after ten minutes; ask the agent to try again.

### An agent can't open a folder on the Mac

macOS blocks it. See [macOS privacy questions](#macos-privacy-questions).

### Git features are missing on the Mac

Apple's developer tools aren't installed. Run `xcode-select --install`, then restart AFT with `ck module restart aft`.

### Search finds too little

- **The index isn't ready.** For a new or large project, it takes some minutes. Text search works in the meantime.
- **Search by meaning is off or can't reach its model.** Run `ck health aft` and `ck health synapse`. For an online provider, check the credential's name in `/semantic/api_key`.
- **The file is left out.** Look in `.gitignore` and `.aftignore`. In a very large project, raise `/semantic/max_files`.

### No errors are shown for a file

The language server may be missing. Run `npx @cortexkit/aft@latest doctor lsp <file>`. An empty list doesn't prove that the file has no errors.

### A setting has no effect

- Run `ck config status`. If CortexKit refused the file, it names the setting.
- Look at the lines "Set in" and "Applies" of the setting. Some need a new session.
- CortexKit reads a project's settings only if you approved the folder. Run `ck projects trust <folder>` to see that.

### AFT's data takes up too much space

Delete copies for undo with `backups purge`, or move the indexes to another disk with `/storage/cache_dir`. AFT deletes the saved output of commands, old web pages and the indexes of unused checkouts on its own. For a shorter time than a week, change `/idle/checkout_hours`.
