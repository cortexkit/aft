use super::super::{native_commands, rename_guard};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command},
};

// Documented global settings from https://cli.github.com/manual/gh_config.
// Keep host configuration in hosts.yml, not in the settings or alias map.
const SETTINGS: &[&str] = &[
    "git_protocol",
    "editor",
    "prompt",
    "prefer_editor_prompt",
    "pager",
    "http_unix_socket",
    "browser",
    "color_labels",
    "accessible_colors",
    "accessible_prompter",
    "spinner",
];

pub(in crate::gh_shim) struct Snapshot {
    // Drop the temporary configuration before acting on a pending signal.
    dir: tempfile::TempDir,
    #[cfg(unix)]
    signals: Signals,
}

impl Snapshot {
    pub(in crate::gh_shim) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        let signals = Signals::register()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("aft-gh-config-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        // Never feed gh the caller's config.yml. It would parse aliases again
        // after we checked argv, and the original file can change in between.
        let source = native_commands::config_dir();
        copy_settings(&source, dir.path())?;
        copy_hosts(&source, dir.path())?;
        Ok(Self {
            dir,
            #[cfg(unix)]
            signals,
        })
    }

    pub(in crate::gh_shim) fn configure(&self, command: &mut Command) {
        command.env("GH_CONFIG_DIR", self.dir.path());
    }

    /// Copies the snapshot into `count` directories, one for each gh process
    /// that runs at the same time.
    pub(in crate::gh_shim) fn slots(&self, count: usize) -> io::Result<Vec<PathBuf>> {
        (0..count)
            .map(|slot| {
                let dir = self.dir.path().join(format!("slot-{slot}"));
                fs::create_dir(&dir)?;
                fs::copy(self.dir.path().join("config.yml"), dir.join("config.yml"))?;
                copy_hosts(self.dir.path(), &dir)?;
                Ok(dir)
            })
            .collect()
    }

    pub(in crate::gh_shim) fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        #[cfg(unix)]
        if SIGNAL_STATE.load(Ordering::SeqCst) != SNAPSHOT_ACTIVE {
            return Err(io::ErrorKind::Interrupted.into());
        }
        use crate::process_spawn::CommandExt as _;
        command.spawn_locked()
    }

    pub(in crate::gh_shim) fn forward_signals(&self, child: &Child, group: bool) {
        self.forward_signals_to(std::iter::once(child), group);
    }

    pub(in crate::gh_shim) fn forward_signals_to<'a>(
        &self,
        children: impl Iterator<Item = &'a Child> + Clone,
        group: bool,
    ) {
        #[cfg(unix)]
        self.signals.forward(children, group);
        #[cfg(not(unix))]
        let _ = (children, group);
    }
}

fn copy_settings(source: &Path, dest: &Path) -> io::Result<()> {
    let mut snapshot = String::from("aliases: {}\n");
    if let Some(mut file) = open_config(source, "config.yml")? {
        let mut yaml = String::new();
        file.read_to_string(&mut yaml)?;
        let _ = preserve_settings(&yaml, &mut snapshot);
    }
    fs::write(dest.join("config.yml"), snapshot)
}

fn preserve_settings(yaml: &str, snapshot: &mut String) -> Option<()> {
    use std::fmt::Write;

    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_yaml::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(yaml, None)?;
    let root = tree.root_node();
    let mut cursor = root.walk();
    let mut documents = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() != "comment");
    let document = documents.next()?;
    if root.has_error() || document.kind() != "document" || documents.next().is_some() {
        return None;
    }
    for (key, node) in rename_guard::yaml_pairs(document, yaml).ok()? {
        if SETTINGS.contains(&key.as_str()) {
            if let Some(value) = node.and_then(|node| rename_guard::yaml_scalar(node, yaml).ok()) {
                // Quote the parsed value instead of copying source YAML that
                // could introduce other settings when gh reparses the snapshot.
                writeln!(snapshot, "{key}: {}", serde_json::Value::String(value)).unwrap();
            }
        }
    }
    Some(())
}

fn copy_hosts(source: &Path, dest: &Path) -> io::Result<()> {
    // Keep host usernames and file-stored credentials. Tokens in environment
    // variables and in the OS credential store still work in the child.
    let Some(mut hosts) = open_config(source, "hosts.yml")? else {
        return Ok(());
    };
    let mut write = fs::OpenOptions::new();
    write.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        write.mode(0o600);
    }
    io::copy(&mut hosts, &mut write.open(dest.join("hosts.yml"))?)?;
    Ok(())
}

fn open_config(dir: &Path, name: &str) -> io::Result<Option<fs::File>> {
    let mut read = fs::OpenOptions::new();
    read.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        read.custom_flags(libc::O_NONBLOCK);
    }
    match read.open(dir.join(name)) {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(io::Error::other(format!("gh {name} is not a regular file"))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
use std::{
    cell::Cell,
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex, MutexGuard, OnceLock,
    },
};

#[cfg(unix)]
const SNAPSHOT_ACTIVE: u8 = 1;
#[cfg(unix)]
const SIGNAL_BITS: [(i32, u8); 3] = [(libc::SIGINT, 2), (libc::SIGTERM, 4), (libc::SIGHUP, 8)];
#[cfg(unix)]
static SIGNAL_STATE: AtomicU8 = AtomicU8::new(0);

#[cfg(unix)]
struct Signals {
    _snapshot: MutexGuard<'static, ()>,
    forwarded: Cell<Option<i32>>,
}

#[cfg(unix)]
impl Signals {
    fn register() -> io::Result<Self> {
        static REGISTRATION: OnceLock<Result<(), i32>> = OnceLock::new();
        static SNAPSHOT: Mutex<()> = Mutex::new(());
        // Unregistering the last action leaves signal-hook's handler installed
        // with no action. Keep one handler per signal for the life of the shim.
        (*REGISTRATION.get_or_init(|| {
            for (signal, bit) in SIGNAL_BITS {
                // Only an atomic operation and _exit may run in the handler.
                unsafe {
                    signal_hook::low_level::register(signal, move || {
                        if SIGNAL_STATE.fetch_or(bit, Ordering::SeqCst) & SNAPSHOT_ACTIVE == 0 {
                            signal_hook::low_level::exit(128 + signal);
                        }
                    })
                }
                .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
            }
            Ok(())
        }))
        .map_err(io::Error::from_raw_os_error)?;

        let snapshot = SNAPSHOT.lock().unwrap_or_else(|error| error.into_inner());
        // A signal caught while idle marks the state before exiting, so a
        // concurrent launch cannot start building a snapshot in that window.
        if let Err(pending) =
            SIGNAL_STATE.compare_exchange(0, SNAPSHOT_ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
        {
            let signal = pending_signal(pending).expect("an idle signal set a pending bit");
            signal_hook::low_level::exit(128 + signal);
        }
        Ok(Self {
            _snapshot: snapshot,
            forwarded: Cell::new(None),
        })
    }

    fn forward<'a>(&self, children: impl Iterator<Item = &'a Child> + Clone, group: bool) {
        let pending = SIGNAL_STATE.fetch_and(SNAPSHOT_ACTIVE, Ordering::SeqCst);
        for (signal, bit) in SIGNAL_BITS {
            if pending & bit != 0 {
                self.forwarded.set(self.forwarded.get().or(Some(signal)));
                for child in children.clone() {
                    let pid = child.id() as i32;
                    // The caller still owns the unreaped child, so its PID cannot
                    // be reused. Preflight children have a separate process group.
                    unsafe { libc::kill(if group { -pid } else { pid }, signal) };
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Signals {
    fn drop(&mut self) {
        let pending = SIGNAL_STATE.swap(0, Ordering::SeqCst);
        // A preflight child can catch a signal and still exit successfully.
        // Cancellation must not let the shim continue to the next request.
        if let Some(signal) = self.forwarded.get().or_else(|| pending_signal(pending)) {
            signal_hook::low_level::exit(128 + signal);
        }
    }
}

#[cfg(unix)]
fn pending_signal(pending: u8) -> Option<i32> {
    SIGNAL_BITS
        .into_iter()
        .find_map(|(signal, bit)| (pending & bit != 0).then_some(signal))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt, time::Duration};

    #[test]
    fn snapshot_preserves_only_supported_scalar_settings() {
        let _guard = crate::test_env::gh_shim_state_guard();
        let source = tempfile::tempdir().unwrap();
        let _config =
            crate::gh_shim::tests::ScopedTestEnvVar::set("GH_CONFIG_DIR", source.path().to_str());
        fs::write(
            source.path().join("config.yml"),
            "git_protocol: ssh\neditor: 'vim -f'\nprompt: [enabled]\npager: {value: less}\nunknown: keep-out\naliases: {greeting: status}\n",
        )
        .unwrap();

        let snapshot = Snapshot::new().unwrap();
        let config = fs::read_to_string(snapshot.dir.path().join("config.yml")).unwrap();
        assert!(
            config.contains("git_protocol:") && config.contains("ssh"),
            "{config}"
        );
        assert!(
            config.contains("editor:") && config.contains("vim -f"),
            "{config}"
        );
        for absent in ["prompt:", "pager:", "unknown:", "greeting:"] {
            assert!(!config.contains(absent), "{config}");
        }
    }

    #[test]
    fn snapshot_sigint_cancels_between_snapshots_and_reaches_child() {
        const MODE: &str = "AFT_TEST_GH_SNAPSHOT_SIGINT";
        let exe = std::env::current_exe().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::snapshot_sigint_cancels_between_snapshots_and_reaches_child");
        let command = |mode: &str| {
            let mut command = Command::new(&exe);
            command
                .args(["--exact", &name, "--nocapture"])
                .env(MODE, mode);
            command
        };

        // Run in subprocesses so the test harness does not receive SIGINT.
        match std::env::var(MODE).as_deref() {
            Ok("child") => {
                assert_eq!(unsafe { libc::kill(libc::getppid(), libc::SIGINT) }, 0);
                std::thread::sleep(Duration::from_secs(3));
                panic!("the shim did not forward SIGINT");
            }
            Ok(mode) => {
                drop(Snapshot::new().unwrap());
                if mode == "between" {
                    assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                    eprintln!("SIGINT returned between snapshots");
                }
                let snapshot = Snapshot::new().unwrap();
                match mode {
                    "forward" => {
                        let mut command = command("child");
                        snapshot.configure(&mut command);
                        let status =
                            super::super::wait_with_snapshot(&mut command, &snapshot).unwrap();
                        assert_eq!(status.signal(), Some(libc::SIGINT));
                        eprintln!("child received SIGINT");
                    }
                    "before-spawn" => {
                        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
                        let mut command =
                            Command::new(snapshot.dir.path().join("not-an-executable"));
                        let error = snapshot.spawn(&mut command).unwrap_err();
                        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
                        eprintln!("cancelled before spawn");
                    }
                    _ => panic!("unexpected snapshot test mode: {mode}"),
                }
                drop(snapshot);
                panic!("SIGINT did not terminate the shim");
            }
            Err(_) => {
                let tmp = tempfile::tempdir().unwrap();
                for mode in ["forward", "between", "before-spawn"] {
                    let output = command(mode)
                        .env("TMPDIR", tmp.path())
                        .env("GH_CONFIG_DIR", tmp.path())
                        .output()
                        .unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(128 + libc::SIGINT),
                        "{mode}: {output:?}"
                    );
                    assert!(fs::read_dir(tmp.path()).unwrap().next().is_none(), "{mode}");
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    match mode {
                        "forward" => {
                            assert!(stderr.contains("child received SIGINT"), "{output:?}")
                        }
                        "before-spawn" => {
                            assert!(stderr.contains("cancelled before spawn"), "{output:?}")
                        }
                        _ => assert!(
                            !stderr.contains("SIGINT returned between snapshots"),
                            "{output:?}"
                        ),
                    }
                }
            }
        }
    }
}
