# Notes for the next release

## New
- On macOS and Linux, AFT can ask when a local Fonso command starts a listed program by name. If approved, only that program runs outside the sandbox ([details](https://github.com/cortexkit/aft/blob/main/docs/module/aft.md#when-a-program-starts)).
- AFT can show a `sudo` approval or password card even in scripts. With the sandbox off (Open), confirmed passwordless calls run without a card ([details](https://github.com/cortexkit/aft/blob/main/docs/module/aft.md#when-a-command-starts-sudo)).
- Use `sandbox.programs` in user settings to add a program that asks or keep a listed program inside the sandbox without asking ([settings](https://github.com/cortexkit/aft/blob/main/docs/settings.md#sandboxprograms)).

## Security
- The macOS and Linux sandbox blocks more service sockets and saved logins for local commands that can ask to leave it ([Docker, Podman, Helm and Vercel examples](https://github.com/cortexkit/aft/blob/main/docs/module/aft.md#service-sockets-and-other-login-files)).
- File tools also refuse the newly protected login files and folders, regardless of sandbox level.
