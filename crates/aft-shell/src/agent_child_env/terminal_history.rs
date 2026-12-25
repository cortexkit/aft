//! An empty shell history in terminal tasks.
//!
//! Text that an agent sends to a terminal can need the person's permission,
//! but keys don't. With the person's own history in the shell, keys alone
//! (up, then enter) could run an old command.

use std::collections::HashMap;

use portable_pty::CommandBuilder;

#[cfg(unix)]
use crate::sandbox_spawn::SpawnPlan;
#[cfg(unix)]
use std::path::{Path, PathBuf};

/// Marks the environment of a terminal task. On Unix the value is the folder
/// with AFT's zsh startup files. It never reaches the command.
const STARTUP_ENV: &str = "AFT_TERMINAL_HISTORY";

/// Bash, ksh and similar shells read `HISTFILE`. fish keeps no history when
/// `fish_history` is empty.
const VARIABLES: [(&str, &str); 2] = [("HISTFILE", "/dev/null"), ("fish_history", "")];

/// The person's `ZDOTDIR`, for AFT's zsh startup files. Unset when there is none.
#[cfg(unix)]
const USER_ZDOTDIR_ENV: &str = "AFT_USER_ZDOTDIR";

/// First line of each startup file, to recognize AFT's folder of any version.
#[cfg(unix)]
const HEADER: &str = "# Written by AFT: an empty history for zsh in a terminal task.\n";

/// zsh takes no history file from the environment: `/etc/zshrc` on macOS and
/// most personal files set `HISTFILE`, and zsh reads that file after them. So
/// AFT starts zsh with these files. Each runs the person's own file, with the
/// person's `ZDOTDIR`, and `.zshrc` then turns the history file off.
#[cfg(unix)]
const ZSH_FILES: [(&str, &str); 5] = [
    // The person's `.zshenv` can choose the folder of the files that follow.
    (
        ".zshenv",
        r#"_aft_zdotdir=$ZDOTDIR
if (( ${+AFT_USER_ZDOTDIR} )); then export ZDOTDIR=$AFT_USER_ZDOTDIR; else unset ZDOTDIR; fi
if [[ -f ${ZDOTDIR:-$HOME}/.zshenv ]]; then source "${ZDOTDIR:-$HOME}/.zshenv"; fi
if (( ${+ZDOTDIR} )); then export AFT_USER_ZDOTDIR=$ZDOTDIR; else unset AFT_USER_ZDOTDIR; fi
export ZDOTDIR=$_aft_zdotdir
unset _aft_zdotdir
"#,
    ),
    // An interactive shell uses the person's `ZDOTDIR` from here on.
    (
        ".zshrc",
        r#"if (( ${+AFT_USER_ZDOTDIR} )); then export ZDOTDIR=$AFT_USER_ZDOTDIR; else unset ZDOTDIR; fi
unset AFT_USER_ZDOTDIR
if [[ -f ${ZDOTDIR:-$HOME}/.zshrc ]]; then source "${ZDOTDIR:-$HOME}/.zshrc"; fi
export HISTFILE=/dev/null
SAVEHIST=0
"#,
    ),
    (".zprofile", ""),
    (".zlogin", ""),
    (".zlogout", ""),
];

#[cfg(unix)]
fn zsh_file(name: &str, body: &str) -> String {
    if !body.is_empty() {
        return format!("{HEADER}{body}");
    }
    format!(
        r#"{HEADER}_aft_zdotdir=$ZDOTDIR
if (( ${{+AFT_USER_ZDOTDIR}} )); then export ZDOTDIR=$AFT_USER_ZDOTDIR; else unset ZDOTDIR; fi
if [[ -f ${{ZDOTDIR:-$HOME}}/{name} ]]; then source "${{ZDOTDIR:-$HOME}}/{name}"; fi
export ZDOTDIR=$_aft_zdotdir
unset _aft_zdotdir
"#
    )
}

/// The folder with AFT's zsh startup files.
#[cfg(unix)]
pub(crate) struct ZshStartup(PathBuf);

#[cfg(unix)]
impl ZshStartup {
    pub(crate) fn install(storage_root: &Path) -> Result<Self, String> {
        let dir = storage_root.join(super::SHIMS_DIR_NAME).join("zsh");
        for (name, body) in ZSH_FILES {
            let path = dir.join(name);
            let text = zsh_file(name, body);
            if !std::fs::read(&path).is_ok_and(|existing| existing == text.as_bytes()) {
                super::install_managed_file(&path, text.as_bytes(), false)?;
            }
        }
        dir.canonicalize()
            .map(Self)
            .map_err(|error| format!("failed to resolve {}: {error}", dir.display()))
    }

    /// Lets a sandboxed terminal read the files, and not change them.
    pub(crate) fn grant_read(&self, plan: &mut SpawnPlan) -> Result<(), String> {
        let files = ZSH_FILES.map(|(name, _)| self.0.join(name));
        super::worker_shell::grant_files(&self.0, &files, plan)
    }

    pub(crate) fn mark(&self, environment: &mut HashMap<String, String>) {
        environment.insert(STARTUP_ENV.into(), self.0.to_string_lossy().into_owned());
    }
}

#[cfg(windows)]
pub(crate) fn mark(environment: &mut HashMap<String, String>) {
    environment.insert(STARTUP_ENV.into(), String::new());
}

/// Gives a marked terminal task the empty history. `environment` is the
/// task's request: a `HISTFILE` or `fish_history` in it wins.
pub(crate) fn apply(command: &mut CommandBuilder, environment: &HashMap<String, String>) {
    command.env_remove(STARTUP_ENV);
    let Some(startup) = environment.get(STARTUP_ENV) else {
        return;
    };
    #[cfg(windows)]
    let _ = startup;
    for (name, value) in VARIABLES {
        if !environment.contains_key(name) {
            command.env(name, value);
        }
    }
    #[cfg(unix)]
    if !environment.contains_key("HISTFILE") {
        let current = command.get_env("ZDOTDIR").map(PathBuf::from);
        match current {
            // AFT itself runs in such a terminal, and inherited its folder.
            // The person's folder is then still in `USER_ZDOTDIR_ENV`.
            Some(dir) if is_startup_folder(&dir) => {
                match std::env::var_os(USER_ZDOTDIR_ENV)
                    .filter(|dir| !dir.is_empty() && !is_startup_folder(Path::new(dir)))
                {
                    Some(dir) => command.env(USER_ZDOTDIR_ENV, dir),
                    None => command.env_remove(USER_ZDOTDIR_ENV),
                }
            }
            Some(dir) if !dir.as_os_str().is_empty() => command.env(USER_ZDOTDIR_ENV, dir),
            _ => command.env_remove(USER_ZDOTDIR_ENV),
        }
        command.env("ZDOTDIR", startup);
    }
}

#[cfg(unix)]
fn is_startup_folder(dir: &Path) -> bool {
    std::fs::read(dir.join(".zshenv")).is_ok_and(|text| text.starts_with(HEADER.as_bytes()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn marked(startup: &ZshStartup, extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut environment: HashMap<_, _> = extra
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        startup.mark(&mut environment);
        environment
    }

    fn text(command: &CommandBuilder, name: &str) -> Option<String> {
        command
            .get_env(name)
            .map(|value| value.to_string_lossy().into_owned())
    }

    #[test]
    fn a_terminal_task_starts_with_an_empty_history() {
        let storage = tempfile::tempdir().unwrap();
        let startup = ZshStartup::install(storage.path()).unwrap();
        let folder = startup.0.to_string_lossy().into_owned();
        let mut command = CommandBuilder::new("sh");
        command.env("HISTFILE", "/inherited");
        command.env("ZDOTDIR", "/person");
        apply(&mut command, &marked(&startup, &[]));
        assert_eq!(text(&command, "HISTFILE").as_deref(), Some("/dev/null"));
        assert_eq!(text(&command, "fish_history").as_deref(), Some(""));
        assert_eq!(text(&command, "ZDOTDIR"), Some(folder.clone()));
        assert_eq!(
            text(&command, "AFT_USER_ZDOTDIR").as_deref(),
            Some("/person")
        );
        assert_eq!(text(&command, STARTUP_ENV), None);

        // AFT's own folder is never taken for the person's: its files would
        // run themselves again and again.
        apply(&mut command, &marked(&startup, &[]));
        assert_eq!(text(&command, "ZDOTDIR"), Some(folder));
        assert_eq!(text(&command, "AFT_USER_ZDOTDIR"), None);
    }

    #[test]
    fn a_variable_of_the_request_wins_and_other_tasks_stay_as_they_are() {
        let storage = tempfile::tempdir().unwrap();
        let startup = ZshStartup::install(storage.path()).unwrap();
        let request = marked(&startup, &[("HISTFILE", "mine"), ("fish_history", "x")]);
        let mut command = CommandBuilder::new("sh");
        command.env("HISTFILE", "mine");
        command.env("fish_history", "x");
        command.env("ZDOTDIR", "/person");
        apply(&mut command, &request);
        assert_eq!(text(&command, "HISTFILE").as_deref(), Some("mine"));
        assert_eq!(text(&command, "fish_history").as_deref(), Some("x"));
        assert_eq!(text(&command, "ZDOTDIR").as_deref(), Some("/person"));

        let mut command = CommandBuilder::new("sh");
        command.env("HISTFILE", "/inherited");
        apply(&mut command, &HashMap::new());
        assert_eq!(text(&command, "HISTFILE").as_deref(), Some("/inherited"));
    }

    /// Runs the files with a real zsh: the person's files still run, in the
    /// person's folder, and can move that folder, but not set a history file.
    #[test]
    fn zsh_runs_the_persons_files_without_their_history() {
        let Some(zsh) = ["/bin/zsh", "/usr/bin/zsh"]
            .into_iter()
            .find(|path| Path::new(path).exists())
        else {
            eprintln!("skipped: no zsh on this computer");
            return;
        };
        let storage = tempfile::tempdir().unwrap();
        let startup = ZshStartup::install(storage.path()).unwrap();
        let home = tempfile::tempdir().unwrap();
        let moved = home.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        std::fs::write(
            home.path().join(".zshenv"),
            "export ZDOTDIR=$HOME/moved\nseen=env\n",
        )
        .unwrap();
        std::fs::write(moved.join(".zprofile"), "seen+=\" profile\"\n").unwrap();
        std::fs::write(
            moved.join(".zshrc"),
            "seen+=\" rc:$ZDOTDIR\"\nHISTFILE=$ZDOTDIR/history\nHISTSIZE=100\nSAVEHIST=100\n",
        )
        .unwrap();
        std::fs::write(moved.join(".zlogin"), "seen+=\" login\"\n").unwrap();
        std::fs::write(moved.join("history"), "echo from-history\n").unwrap();
        let output = std::process::Command::new(zsh)
            .args([
                "-lic",
                "print -r -- \"[$seen] [$HISTFILE] [$ZDOTDIR] [${AFT_USER_ZDOTDIR-unset}] [$SAVEHIST]\"; fc -l 1",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("ZDOTDIR", &startup.0)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let moved = moved.display();
        assert!(
            stdout.contains(&format!(
                "[env profile rc:{moved} login] [/dev/null] [{moved}] [unset] [0]"
            )),
            "{output:?}"
        );
        assert!(!stdout.contains("from-history"), "{output:?}");
    }
}
