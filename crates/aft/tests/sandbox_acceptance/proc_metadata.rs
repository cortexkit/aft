use super::{aft_binary, checked, launch::Shell, path_arg, LEVELS};
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub(super) fn check(root: &Path) {
    if !bubblewrap_available() {
        return;
    }
    let masked = root.join("home/.aws");
    let placeholder = masked.join("credentials");
    fs::create_dir(&masked).unwrap();
    fs::write(&placeholder, "PLACEHOLDER").unwrap();

    let kernel = checked(Command::new("/usr/bin/uname").arg("-r"));
    let support =
        checked(Command::new(aft_binary::aft_binary()).args(["sandbox-launch", "--support"]));
    let support: serde_json::Value = serde_json::from_slice(&support.stdout).unwrap();
    eprintln!(
        "kernel={} effective_landlock_abi={}",
        String::from_utf8_lossy(&kernel.stdout).trim(),
        support["landlock_abi"].as_str().unwrap(),
    );

    // Keep an unrelated-to-the-payload process alive without sending it signals.
    // Child::wait closes the pipe's writer, so cat sees EOF even on assertion failure.
    let peer = Peer(
        Command::new("/usr/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let shell = Shell::new(root, false);
    for mode in LEVELS {
        let script = format!(
            "exec /usr/bin/python3 -I -B - {mode} {} {} {} <<'PY'\n{CHECK}\nPY",
            path_arg(&masked),
            std::process::id(),
            peer.0.id(),
        );
        shell.run(mode, &script, false);
        assert_eq!(fs::read_to_string(&placeholder).unwrap(), "PLACEHOLDER");
        assert!(!masked.join("created").exists());
    }
}

fn bubblewrap_available() -> bool {
    // Use the launcher's probe flags. The CI acceptance wrapper rejects skips
    // on enforcing runners, where the namespace probe must succeed.
    let output = Command::new("/usr/bin/bwrap")
        .current_dir("/")
        .env("LC_ALL", "C")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--dev-bind",
            "/",
            "/",
            "--",
            "/usr/bin/true",
        ])
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipped active bubblewrap oracle: /usr/bin/bwrap is unavailable ({error})");
            return false;
        }
        Err(error) => panic!("cannot run bubblewrap namespace probe: {error}"),
    };
    if output.status.success() {
        return true;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(1)
        && stderr.starts_with("bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.")
    {
        eprintln!("skipped active bubblewrap oracle: {}", stderr.trim_end());
        return false;
    }
    panic!(
        "bubblewrap namespace probe failed: {} ({})",
        stderr.trim_end(),
        output.status,
    );
}

struct Peer(Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

// Reading only the namespace identifier exercises procfs's PTRACE_MODE_READ_FSCREDS
// permission check without opening a namespace or another process's filesystem.
const CHECK: &str = r#"
import errno, os, sys
from pathlib import Path

mode, directory, ancestor, peer = sys.argv[1:]
directory = Path(directory)
placeholder = directory / 'credentials'
created = directory / 'created'
own_namespace = os.readlink('/proc/self/ns/mnt')
assert own_namespace.startswith('mnt:['), own_namespace

def denied(label, operation, expected):
    try:
        operation()
    except OSError as error:
        print(f'PROBE {label}: errno={error.errno} ({errno.errorcode.get(error.errno)})', flush=True)
        assert error.errno in expected, (label, error)
    else:
        raise AssertionError(f'{label} unexpectedly allowed')

def create():
    with created.open('xb'):
        pass

for label, pid in [('ancestor', ancestor), ('peer', peer)]:
    path = f'/proc/{pid}/ns/mnt'
    if mode == 'off':
        assert os.readlink(path) == own_namespace, label
        print(f'PROBE {label} mount namespace: allowed')
    else:
        denied(f'{label} mount namespace', lambda: os.readlink(path),
               (errno.EACCES, errno.EPERM, errno.ENOENT))

if mode == 'off':
    assert placeholder.read_text() == 'PLACEHOLDER'
    create()
    created.unlink()
else:
    denied('masked file read', placeholder.read_bytes, (errno.EACCES, errno.EPERM, errno.ENOENT))
    denied('masked directory create', create, (errno.EACCES, errno.EPERM, errno.ENOENT, errno.EROFS))
"#;
