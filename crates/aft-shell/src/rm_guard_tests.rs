use super::*;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::symlink;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output, Stdio};
use std::time::Instant;

const SUFFIX: &str = "AFT checks every rm, because a path with an empty variable starts at /.";
const BACKEND: &str = "#!/bin/sh\nfor arg do printf '%s\\000' \"$arg\"; done\n";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    guard: PathBuf,
    backend: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("account's home\n");
        fs::create_dir(&home).unwrap();
        let guard = Guard::new(&home, &home).install(&root).unwrap();
        let backend = root.join("backend");
        fs::create_dir(&backend).unwrap();
        executable(&backend.join("rm"), BACKEND.as_bytes());
        Self {
            _temp: temp,
            root,
            home,
            guard,
            backend,
        }
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                std::env::join_paths([&self.guard, &self.backend]).unwrap(),
            )
            .current_dir(&self.root);
        command
    }

    fn rm(&self) -> Command {
        self.command(self.guard.join("rm"))
    }
}

fn executable(path: &Path, script: &[u8]) {
    // Replace instead of opening the old read-only executable for writing.
    if path.exists() {
        fs::remove_file(path).unwrap();
    }
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
}

fn refused(output: Output, reason: &str) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "stand-in rm ran: {output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(reason) && stderr.ends_with(&format!("{SUFFIX}\n")),
        "{stderr:?}"
    );
    stderr
}

#[test]
fn rm_guard_refuses_the_four_shapes_without_invoking_rm() {
    let fixture = Fixture::new();
    // Redirect only the top-level directory probe into a made-up root. This
    // exercises both directory and ordinary-file cases without needing chroot.
    fs::create_dir(fixture.root.join("home")).unwrap();
    fs::create_dir(fixture.root.join("Users")).unwrap();
    fs::write(fixture.root.join("file"), "not a directory").unwrap();
    symlink("missing", fixture.root.join("dangling")).unwrap();
    fs::write(fixture.home.join("visible\n"), "keep").unwrap();
    symlink("missing", fixture.home.join("* [dangling] ")).unwrap();
    fs::write(fixture.home.join(".hidden"), "keep").unwrap();
    let pure = String::from_utf8(render(&fixture.home, &fixture.home)).unwrap();
    let virtual_root = pure.replace("-d \"$path\"", "-d \"${PWD_FOR_TEST}$path\"");
    assert_ne!(pure, virtual_root);
    let guard = fixture.guard.join("rm");
    executable(&guard, virtual_root.as_bytes());

    for (cwd, operands, reason) in [
        ("/", ["/", ".", "usr/..", "//"], "the whole computer"),
        (
            "/",
            ["/home", "home", "tmp/../home", "//home//"],
            "a top folder",
        ),
        (
            "/",
            ["/Users", "Users", "tmp/../Users", "//Users//"],
            "a top folder",
        ),
    ] {
        for operand in operands {
            refused(
                fixture
                    .rm()
                    .current_dir(cwd)
                    .env("PWD_FOR_TEST", &fixture.root)
                    .args([operand, "-rf"])
                    .output()
                    .unwrap(),
                reason,
            );
        }
    }
    for operand in [
        fixture.home.clone(),
        fixture.home.file_name().unwrap().into(),
        fixture
            .root
            .join("no-such-dir/../")
            .join(fixture.home.file_name().unwrap()),
        PathBuf::from(format!(
            "{}//{}//",
            fixture.root.display(),
            fixture.home.file_name().unwrap().to_string_lossy()
        )),
        fixture.root.clone(),
    ] {
        let stderr = refused(
            fixture.rm().arg("-rf").arg(operand).output().unwrap(),
            "the home folder or lies above it",
        );
        assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    }
    for prefix in [
        fixture.home.join("."),
        PathBuf::from("."),
        PathBuf::from("./nowhere/.."),
        PathBuf::from(".//"),
    ] {
        refused(
            fixture
                .rm()
                .current_dir(&fixture.home)
                .args(["-rf", "--"])
                .arg(prefix.join("visible\n"))
                .arg(prefix.join("* [dangling] "))
                .output()
                .unwrap(),
            "everything in the home folder",
        );
    }
    for file in ["/file", "/dangling"] {
        let output = fixture
            .rm()
            .env("PWD_FOR_TEST", &fixture.root)
            .args(["-f", file])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("-f\0{file}\0").as_bytes());
    }
    let partial = fixture
        .rm()
        .arg(fixture.home.join("visible\n"))
        .output()
        .unwrap();
    assert!(partial.status.success(), "{partial:?}");
}

#[test]
fn rm_guard_uses_the_account_home_even_if_a_script_changes_home() {
    let fixture = Fixture::new();
    let passwd_home = crate::production_storage::account_home().unwrap();
    let real_guard = Guard::new(&passwd_home, &passwd_home)
        .install(&fixture.root)
        .unwrap();
    let output = fixture
        .command("/bin/sh")
        .env(
            "PATH",
            std::env::join_paths([&real_guard, &fixture.backend]).unwrap(),
        )
        .arg("-c")
        .arg("HOME=/unrelated; export HOME; rm -rf -- \"$1\"")
        .arg("sh")
        .arg(&passwd_home)
        .output()
        .unwrap();
    let reason = if passwd_home == Path::new("/") {
        "the whole computer"
    } else if passwd_home.parent() == Some(Path::new("/")) && passwd_home.is_dir() {
        "a top folder"
    } else {
        "the home folder or lies above it"
    };
    refused(output, reason);

    // A test that made a home folder of its own may delete it again.
    let own = fixture.root.join("other home");
    let output = fixture
        .command("/bin/sh")
        .args(["-c", "HOME=$1; export HOME; rm -rf -- \"$HOME\"", "sh"])
        .arg(&own)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!output.stdout.is_empty(), "the stand-in rm didn't run");

    // The one that AFT itself runs with is protected beside the account's.
    let guard = Guard::new(&passwd_home, &own)
        .install(&fixture.root)
        .unwrap();
    let output = fixture
        .command(guard.join("rm"))
        .arg("-rf")
        .arg(&own)
        .output()
        .unwrap();
    refused(output, "the home folder or lies above it");
}

#[test]
fn rm_guard_hands_over_ordinary_names_and_looks_closely_at_the_others() {
    let fixture = Fixture::new();
    let home = fixture.home.to_str().unwrap();
    for (cwd, operand, allowed) in [
        (&fixture.backend, "build".to_owned(), true),
        (&fixture.backend, "-odd-name".to_owned(), true),
        (&fixture.backend, format!("{home}/project/target"), true),
        (&fixture.backend, format!("{home}/project/"), true),
        (
            &fixture.backend,
            format!("{home}/project/target/../.."),
            false,
        ),
        (&fixture.backend, format!("{home}/project/./.."), false),
        (
            &fixture.backend,
            format!("../{}", fixture.home.file_name().unwrap().to_str().unwrap()),
            false,
        ),
        (&fixture.home, "project".to_owned(), true),
        (&fixture.home, "project/..".to_owned(), false),
    ] {
        let output = fixture
            .rm()
            .current_dir(cwd)
            .args(["-rf", "--", &operand])
            .output()
            .unwrap();
        if allowed {
            assert_eq!(
                output.stdout,
                format!("-rf\0--\0{operand}\0").as_bytes(),
                "{output:?}"
            );
        } else {
            refused(output, "the home folder or lies above it");
        }
    }
}

#[test]
fn rm_guard_of_another_version_further_down_the_path_is_skipped() {
    let fixture = Fixture::new();
    let other = Guard::new(&fixture.home, Path::new("/elsewhere"))
        .install(&fixture.root)
        .unwrap();
    assert_ne!(other, fixture.guard);
    let output = fixture
        .rm()
        .env(
            "PATH",
            std::env::join_paths([&other, &fixture.guard, &fixture.backend]).unwrap(),
        )
        .arg("file")
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"file\0", "{output:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn rm_guard_reduces_the_macos_data_volume_prefix() {
    let fixture = Fixture::new();
    let hidden_spelling = format!("//System/Volumes//Data{}", fixture.home.display());
    refused(
        fixture.rm().arg(hidden_spelling).output().unwrap(),
        "the home folder or lies above it",
    );
}

#[test]
fn rm_guard_catches_rm_in_bash_sh_make_xargs_and_env() {
    let fixture = Fixture::new();
    let script = "D=; rm -rf \"$D/home\"";
    fs::write(fixture.root.join("s.sh"), script).unwrap();
    fs::write(
        fixture.root.join("Makefile"),
        "all:\n\t@D=; rm -rf \"$$D/home\"\n",
    )
    .unwrap();
    // The made-up root also covers hosts where /home does not exist.
    fs::create_dir(fixture.root.join("home")).unwrap();
    let xargs_input = fixture.root.join("xargs-input");
    fs::write(&xargs_input, "/home\n").unwrap();
    let script_file = String::from_utf8(render(&fixture.home, &fixture.home))
        .unwrap()
        .replace("-d \"$path\"", "-d \"${PWD_FOR_TEST}$path\"");
    executable(&fixture.guard.join("rm"), script_file.as_bytes());

    for (program, args) in [
        ("/bin/bash", vec!["s.sh"]),
        ("/bin/sh", vec!["-c", script]),
        ("/usr/bin/xargs", vec!["rm", "-rf"]),
        ("/usr/bin/env", vec!["rm", "-rf", "/home"]),
        ("/usr/bin/make", vec!["all"]),
    ] {
        if program.ends_with("/make") && !Path::new(program).is_file() {
            println!("make unavailable; skipping Makefile case");
            continue;
        }
        let input = if program.ends_with("/xargs") {
            Stdio::from(fs::File::open(&xargs_input).unwrap())
        } else {
            Stdio::null()
        };
        let output = fixture
            .command(program)
            .args(args)
            .stdin(input)
            .env("PWD_FOR_TEST", &fixture.root)
            .output()
            .unwrap();
        if program.ends_with("/xargs") || program.ends_with("/make") {
            // xargs and make report their own failure codes.
            assert!(
                !output.status.success() && output.stdout.is_empty(),
                "{output:?}"
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains(SUFFIX), "{stderr:?}");
        } else {
            refused(output, "\"/home\" is a top folder");
        }
    }
}

#[test]
fn rm_guard_preserves_args_stdin_exit_and_signals() {
    let fixture = Fixture::new();
    let sh = fixture.root.join("sh");
    symlink("/bin/bash", &sh).unwrap();
    executable(&fixture.backend.join("rm"), format!("{BACKEND}\nif [ \"$1\" = signal ]; then kill -TERM \"$$\"; fi\nif read -r line; then printf '%s' \"$line\"; fi\nexit 42\n").as_bytes());
    let mut shells = vec![PathBuf::from("/bin/sh"), sh];
    if let Some(busybox) = ["/bin/busybox", "/usr/bin/busybox"]
        .iter()
        .find(|p| Path::new(p).is_file())
    {
        shells.push(PathBuf::from(busybox));
    } else {
        println!("busybox unavailable; skipping its sh case");
    }
    let names = [
        "space name".into(),
        "line\n".into(),
        OsString::from_vec(b"byte\xff".to_vec()),
        "-rf".into(),
        "--".into(),
        "-operand".into(),
        "--".into(),
        "".into(),
    ];
    let expected = [
        b"space name\0line\n\0byte\xff\0-rf\0--\0-operand\0--\0\0".as_slice(),
        b"input",
    ]
    .concat();
    for shell in shells {
        let run = || {
            let mut command = fixture.command(&shell);
            if shell.ends_with("busybox") {
                command.arg("sh");
            }
            command.arg(fixture.guard.join("rm"));
            command
        };
        let mut child = run()
            .args(&names)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"input\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(42), "{shell:?}: {output:?}");
        assert_eq!(output.stdout, expected, "{shell:?}");
        assert_eq!(
            run().stdin(Stdio::null()).output().unwrap().status.code(),
            Some(42)
        );
        assert_eq!(
            run().arg("signal").output().unwrap().status.signal(),
            Some(libc::SIGTERM)
        );
        refused(
            run().args(["visible", "-rf", "/"]).output().unwrap(),
            "the whole computer",
        );
    }
}

#[test]
fn rm_guard_skips_its_alias_and_handles_empty_entries_and_missing_rm() {
    let fixture = Fixture::new();
    let alias = fixture.root.join("alias");
    symlink(&fixture.guard, &alias).unwrap();
    for path in [
        format!("{}:", alias.display()),
        format!(":{}", alias.display()),
        format!("{}::{}", alias.display(), alias.display()),
    ] {
        let output = fixture
            .rm()
            .env("PATH", path)
            .current_dir(&fixture.backend)
            .arg("test")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"test\0");
    }
    let output = fixture.rm().env("PATH", &alias).output().unwrap();
    assert_eq!(output.status.code(), Some(127), "{output:?}");
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("could not find another rm in PATH"));
}

#[test]
fn rm_guard_replaces_a_nested_entry_and_repairs_its_script() {
    let fixture = Fixture::new();
    let nested = Guard::new(Path::new("/another-home"), Path::new("/another-home"))
        .install(&fixture.root.join("outside"))
        .unwrap();
    let mut environment = HashMap::from([("PATH".into(), format!(":{}::/bin:", nested.display()))]);
    apply_path(&mut environment, Some(&fixture.guard));
    let expected = format!("{}:::/bin:", fixture.guard.display());
    assert_eq!(environment["PATH"], expected);
    apply_path(&mut environment, Some(&fixture.guard));
    assert_eq!(environment["PATH"], expected);
    let mut outgoing = [("PATH".into(), expected.into())].into_iter().collect();
    remove_from_snapshot(&mut outgoing);
    assert_eq!(outgoing[OsStr::new("PATH")], "::/bin:");
    assert_eq!(
        with_extra_shim(OsStr::new(&environment["PATH"]), Path::new("/shim")).unwrap(),
        OsString::from(format!("{}:/shim:::/bin:", fixture.guard.display()))
    );

    let installed = fixture.guard.join("rm");
    executable(&installed, b"changed");
    Guard::new(&fixture.home, &fixture.home)
        .install(&fixture.root)
        .unwrap();
    assert_eq!(
        fs::read(&installed).unwrap(),
        render(&fixture.home, &fixture.home)
    );
    fs::remove_file(&installed).unwrap();
    Guard::new(&fixture.home, &fixture.home)
        .install(&fixture.root)
        .unwrap();
    assert_eq!(
        fs::read(&installed).unwrap(),
        render(&fixture.home, &fixture.home)
    );
    assert_eq!(
        fs::metadata(installed).unwrap().permissions().mode() & 0o777,
        0o500
    );
}

#[test]
fn rm_guard_host_path_does_not_trust_extra_files_or_changed_scripts() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().canonicalize().unwrap();
    let mut config = crate::config::Config::default();
    config.github.shim = false;
    config.git.co_author = "off".into();
    let mut environment = HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]);
    let entries = crate::agent_child_env::HostPathEntries::inject(
        &config,
        &storage,
        false,
        &mut environment,
        true,
    )
    .unwrap();
    assert!(!entries.needs_protected_image());
    let dir = std::env::split_paths(&environment["PATH"]).next().unwrap();
    let snapshot = environment
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect();
    let trusted = || {
        entries
            .retained(&storage, &storage, &snapshot, false, true)
            .unwrap()
    };
    assert_eq!(trusted()[0].path, dir);
    assert!(entries
        .retained(&storage, &storage, &snapshot, false, false)
        .unwrap()
        .is_empty());
    let extra = dir.join("unexpected");
    executable(&extra, b"unexpected");
    assert!(trusted().is_empty());
    fs::remove_file(extra).unwrap();
    let rm = dir.join("rm");
    let mut bytes = fs::read(&rm).unwrap();
    // Keep ownership, mode and length unchanged so only the exact byte check
    // can detect the changed script.
    bytes[0] = b'!';
    executable(&rm, &bytes);
    assert!(trusted().is_empty());
}

#[test]
fn rm_guard_passes_ordinary_deletes_to_rm_and_measures_cost() {
    let fixture = Fixture::new();
    // Real rm can only receive the one known local filename, even if the guard
    // corrupts its argv. Both measured paths use the same safe forwarding shim.
    let backend = fixture.backend.join("rm");
    executable(&backend, b"#!/bin/sh\n[ \"$#\" = 3 ] && [ \"$1\" = -f ] && [ \"$2\" = -- ] && [ \"$3\" = 'planted file' ] || exit 99\nexec /bin/rm -f -- \"${BACKEND_ROOT:?}/planted file\"\n");
    let file = fixture.root.join("planted file");
    fs::write(&file, "delete me").unwrap();
    let run = |program: &Path| {
        fixture
            .command(program)
            .env("BACKEND_ROOT", &fixture.root)
            .args(["-f", "--", "planted file"])
            .status()
            .unwrap()
    };
    let guarded = fixture.guard.join("rm");
    assert!(run(&guarded).success());
    assert!(!file.exists());
    assert!(run(&backend).success());

    let micros = |program: &Path| {
        let start = Instant::now();
        let calls = 100;
        for _ in 0..calls {
            assert!(run(program).success());
        }
        start.elapsed().as_secs_f64() * 1_000_000.0 / f64::from(calls)
    };
    let bare = micros(&backend);
    let checked = micros(&guarded);
    println!(
        "rm guard mean: {checked:.0} µs guarded, {bare:.0} µs baseline; +{:.0} µs per call",
        checked - bare
    );
}
