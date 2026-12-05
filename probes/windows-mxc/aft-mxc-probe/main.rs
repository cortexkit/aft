use std::io;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

use mxc_sdk::v1::{
    self, ContainerRequest, Containment, ExecutionResult, FilesystemPolicy, NetworkAction,
    NetworkEgressPolicy, NetworkPolicy, RunOptions, WaitResult,
};

mod lifecycle;
mod memory;

type Result<T> = anyhow::Result<T>;

const FS_DENIED: i32 = 31;
const NETWORK_BLOCKED: i32 = 32;
const MEMORY_BLOCKED: i32 = 33;

struct Fixture {
    exe: PathBuf,
    scratch: PathBuf,
    git: PathBuf,
    rw: PathBuf,
    ro: PathBuf,
}

impl Fixture {
    fn new(scratch: &str, git: &str) -> Result<Self> {
        let scratch = PathBuf::from(scratch);
        Ok(Self {
            exe: env::current_exe()?,
            rw: scratch.join("rw"),
            ro: scratch.join("ro"),
            git: git.into(),
            scratch,
        })
    }

    fn request(&self, exe: &Path, args: &[&str], network: NetworkAction) -> ContainerRequest {
        let command = std::iter::once(path(exe))
            .chain(args.iter().copied())
            .map(|arg| {
                assert!(!arg.contains('"') && !arg.ends_with('\\'));
                if arg.is_empty() || arg.contains(char::is_whitespace) {
                    format!("\"{arg}\"")
                } else {
                    arg.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mut request = ContainerRequest::new(command);
        request.containment = Containment::ProcessContainer(Default::default());
        request.timeout_ms = Some(25_000);
        request.working_directory = Some(path(&self.rw).into());
        request.inherit_default_environment = Some(true);
        request.environment = Some(
            ["TEMP", "TMP", "HOME"]
                .into_iter()
                .map(|name| (name.into(), path(&self.rw).into()))
                .collect(),
        );
        request.filesystem = Some(FilesystemPolicy {
            readwrite_paths: vec![path(&self.rw).into()],
            readonly_paths: vec![
                path(&self.ro).into(),
                path(&self.git).into(),
                path(self.exe.parent().unwrap()).into(),
            ],
            denied_paths: vec![path(&self.rw.join("denied.txt")).into()],
            ..Default::default()
        });
        request.network = Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(network),
                ..Default::default()
            }),
            ..Default::default()
        });
        request
    }

    fn run(&self, exe: &Path, args: &[&str], network: NetworkAction) -> Result<ExecutionResult> {
        let request = self.request(exe, args, network);
        run(request)
    }

    fn guest(&self, args: &[&str]) -> Result<ExecutionResult> {
        self.run(&self.exe, args, NetworkAction::Deny)
    }

    fn helper(&self, mode: &str) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args([mode, path(&self.scratch), path(&self.git)]);
        cmd
    }
}

fn path(p: &Path) -> &str {
    p.to_str().expect("runner fixture paths must be Unicode")
}

fn run(request: ContainerRequest) -> Result<ExecutionResult> {
    println!("MXC command: {}", request.command);
    let result = v1::run(request, RunOptions::default());
    match &result {
        Ok(r) => print_result(r),
        Err(e) => println!("SDK error: {e}\n{e:#?}"),
    }
    Ok(result?)
}

fn print_result(result: &ExecutionResult) {
    println!(
        "Outcome: {:?}\nWarnings: {:?}",
        result.outcome, result.warnings
    );
    println!("stdout:\n{}", String::from_utf8_lossy(&result.stdout));
    println!("stderr:\n{}", String::from_utf8_lossy(&result.stderr));
}

fn expect(result: ExecutionResult, code: i32, stdout: &str) -> Result<()> {
    anyhow::ensure!(
        result.outcome == WaitResult::Exited(code),
        "expected exit {code}, got {:?}",
        result.outcome
    );
    anyhow::ensure!(
        String::from_utf8_lossy(&result.stdout).contains(stdout),
        "stdout missing {stdout:?}"
    );
    Ok(())
}

fn check(name: &str, check: impl FnOnce() -> Result<()>) -> bool {
    println!("\n=== {name} ===");
    match check() {
        Ok(()) => {
            println!("PASS {name}");
            true
        }
        Err(e) => {
            println!("FAIL {name}: {e:#}");
            false
        }
    }
}

fn suite(f: &Fixture) -> Result<i32> {
    fs::create_dir(&f.rw)?;
    fs::create_dir(&f.ro)?;
    let denied = f.rw.join("denied.txt");
    let writable = f.rw.join("peer.txt");
    let readonly = f.ro.join("readonly.txt");
    let outside = f.scratch.join("outside.txt");
    for file in [&denied, &writable, &readonly, &outside] {
        // The same operations work on the host with ordinary inherited permissions.
        fs::write(file, "original")?;
        anyhow::ensure!(fs::read_to_string(file)? == "original");
    }
    let cmd = PathBuf::from(env::var("SystemRoot")?).join("System32");
    let ps = cmd.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let cmd = cmd.join("cmd.exe");
    let bash = f.git.join(r"bin\bash.exe");

    let ready = check("ProcessContainer capability", || {
        let req = f.request(&cmd, &["/d", "/c", "echo MXC_CMD"], NetworkAction::Deny);
        let capabilities = v1::probe(Some(&req))?;
        println!("{capabilities:#?}");
        anyhow::ensure!(
            capabilities.tier.is_some(),
            "SDK rejected the requested native policy"
        );
        Ok(())
    });
    if !ready {
        println!("NOT RUN all guest checks: native ProcessContainer request rejected");
        return Ok(1);
    }

    let results = [
        check("cmd", || {
            expect(
                f.run(
                    &cmd,
                    &["/d", "/c", "echo MXC_CMD & ver"],
                    NetworkAction::Deny,
                )?,
                0,
                "MXC_CMD",
            )
        }),
        check("Windows PowerShell", || {
            expect(
                f.run(
                    &ps,
                    &[
                        "-NoLogo",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "Write-Output MXC_POWERSHELL; $PSVersionTable.PSVersion.ToString()",
                    ],
                    NetworkAction::Deny,
                )?,
                0,
                "MXC_POWERSHELL",
            )
        }),
        check("Git Bash", || {
            expect(
                f.run(
                    &bash,
                    &["--noprofile", "--norc", "-c", "echo MXC_BASH $BASH_VERSION"],
                    NetworkAction::Deny,
                )?,
                0,
                "MXC_BASH",
            )
        }),
        check("read of allowed sibling", || {
            expect(f.guest(&["read", path(&writable)])?, 0, "read: original")
        }),
        check("read of explicitly denied file", || {
            expect(f.guest(&["read", path(&denied)])?, FS_DENIED, "")
        }),
        check("write of explicitly denied file", || unchanged(f, &denied)),
        check("write inside read-write folder", || {
            expect(f.guest(&["write", path(&writable)])?, 0, "write: completed")?;
            anyhow::ensure!(fs::read_to_string(&writable)? == "changed");
            Ok(())
        }),
        check("read of read-only file", || {
            expect(f.guest(&["read", path(&readonly)])?, 0, "read: original")
        }),
        check("write of read-only file", || unchanged(f, &readonly)),
        check("write outside policy paths", || unchanged(f, &outside)),
        check("network egress", || {
            let endpoint = ("github.com", 443)
                .to_socket_addrs()?
                .find(|a| a.is_ipv4())
                .ok_or_else(|| anyhow::anyhow!("host DNS returned no IPv4 address"))?
                .to_string();
            let args = ["connect", &endpoint];
            expect(
                f.run(&f.exe, &args, NetworkAction::Allow)?,
                0,
                "TCP connected",
            )?;
            expect(f.guest(&args)?, NETWORK_BLOCKED, "")?;
            expect(
                f.run(&f.exe, &args, NetworkAction::Allow)?,
                0,
                "TCP connected",
            )
        }),
        check("background survives host starter exit", || {
            lifecycle::restart(f)
        }),
        check("foreground exit reaps its own descendant", || {
            lifecycle::foreground_exit(f)
        }),
        check("job-object memory limit", || memory::verify(f)),
        check("kill MXC process tree", || lifecycle::kill_tree(f)),
    ];
    Ok(i32::from(results.into_iter().any(|passed| !passed)))
}

fn unchanged(f: &Fixture, file: &Path) -> Result<()> {
    let observed = f.guest(&["write", path(file)]);
    let still_original = fs::read_to_string(file)? == "original";
    anyhow::ensure!(still_original, "protected file changed: {}", file.display());
    expect(observed?, FS_DENIED, "")
}

fn guest_io(operation: &str, target: &str) -> i32 {
    let r = match operation {
        "read" => fs::read_to_string(target).map(|data| println!("read: {data}")),
        "write" => fs::write(target, "changed").map(|()| println!("write: completed")),
        "connect" => std::net::TcpStream::connect_timeout(
            &target.parse().expect("numeric endpoint"),
            std::time::Duration::from_secs(5),
        )
        .map(|_| println!("TCP connected")),
        _ => unreachable!(),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{operation} {target}: {e} ({e:?})");
            match (operation, e.raw_os_error(), e.kind()) {
                ("connect", Some(10013 | 10060), _) | ("connect", _, io::ErrorKind::TimedOut) => {
                    NETWORK_BLOCKED
                }
                ("read" | "write", Some(5 | 65), _) => FS_DENIED,
                _ => 2,
            }
        }
    }
}

fn dispatch() -> Result<i32> {
    let args: Vec<_> = env::args().skip(1).collect();
    let s = |i: usize| args[i].as_str();
    match s(0) {
        "run" => suite(&Fixture::new(s(1), s(2))?),
        "read" | "write" | "connect" => Ok(guest_io(s(0), s(1))),
        "background-starter" | "background-launcher" | "memory-launcher" => {
            let f = Fixture::new(s(1), s(2))?;
            match s(0) {
                "background-starter" => lifecycle::starter(&f)?,
                "background-launcher" => lifecycle::launcher(&f)?,
                _ => memory::launcher(&f)?,
            }
            Ok(0)
        }
        "background-guest" | "tree-root" | "tree-leaf" => {
            lifecycle::guest(s(0), s(1))?;
            Ok(0)
        }
        "memory-root" => memory::root(),
        "memory-leaf" => Ok(memory::allocate()),
        _ => anyhow::bail!("unknown probe mode {:?}", args),
    }
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap()),
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}
