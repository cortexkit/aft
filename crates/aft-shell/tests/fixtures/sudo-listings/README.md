# What `sudo` really answers

Recorded on 29 December 2026 on fresh systems with an invented account `reader`: the Linux files in the systems' official container images, the macOS files on GitHub's machines. The account is in the group `helpers`; `other` is a second account.

For every set of rules, each file holds

- the rules (`--- sudoers`),
- the answers to `sudo -k -n -ll <command>`, for `root` and with `-u other`, and to the plain `sudo -k -n -l`, each with its standard error and exit code,
- `--- truth`: what happened when the command then really ran with `-k -n`. Exit code 0 means that no password was needed.

What the files show, and code that reads a listing must expect:

- `sudo` 1.9.15 and later prints the rule that counts, also when several match. Up to 1.9.13, and in `sudo-rs` (Ubuntu 26.04), a listing for one command prints only the command and no rule at all.
- `Defaults:reader !authenticate` removes the password, but no listing for a command says so.
- Without any rule that works without a password, every listing itself needs one and ends with exit code 1.

Machine names are replaced by `box`; the build options of `sudo` are left out.
