use super::{probe_live, read, Ledger, ProcessIdentity, Unconfirmed};
use crate::process::{start_new_session, terminate_pgid, terminate_pgid_with};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WORKLOADS: &[(&str, &str)] = &[
    (
        "short_children",
        "printf 'ready\n'; while :; do /usr/bin/true; /bin/sleep .002; done",
    ),
    ("sleep_loop", "/bin/sleep 15 & printf 'ready\n'; wait; while :; do /bin/sleep 15; done"),
    (
        "parallel_tree",
        "for i in 1 2 3 4 5 6; do (while :; do /bin/sleep .005; done) & done; printf 'ready\n'; wait",
    ),
    ("pipeline", "{ printf 'ready\n'; /bin/sleep 15; } | /bin/cat"),
    (
        "pty",
        "printf 'ready\n'; while :; do /usr/bin/true; /bin/sleep .002; done",
    ),
    ("root_exits", "printf 'ready\n'; /bin/sleep .003"),
];

enum Running {
    Piped(Child),
    Pty {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        _master: Box<dyn MasterPty + Send>,
    },
}

impl Running {
    fn spawn(script: &str, pty: bool) -> (Self, ProcessIdentity) {
        if pty {
            let pair = native_pty_system().openpty(PtySize::default()).unwrap();
            let mut command = CommandBuilder::new("/bin/sh");
            command.args(["-c", script]);
            let child = pair.slave.spawn_command(command).unwrap();
            let launch = ProcessIdentity::of(child.process_id().unwrap()).unwrap();
            expect_ready(BufReader::new(pair.master.try_clone_reader().unwrap()));
            (
                Self::Pty {
                    child,
                    _master: pair.master,
                },
                launch,
            )
        } else {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]).stdout(Stdio::piped());
            start_new_session(&mut command);
            let mut child = command.spawn().unwrap();
            let launch = ProcessIdentity::of(child.id()).unwrap();
            expect_ready(BufReader::new(child.stdout.take().unwrap()));
            (Self::Piped(child), launch)
        }
    }

    fn stop(self, pid: u32, ledger: &Ledger) -> BTreeSet<Unconfirmed> {
        let group = pid as i32;
        match self {
            Self::Piped(mut child) => {
                terminate_pgid(group, Some(&mut child));
                child.wait().unwrap();
            }
            Self::Pty { mut child, _master } => {
                terminate_pgid_with(group, || matches!(child.try_wait(), Ok(Some(_))));
                child.wait().unwrap();
            }
        }
        let sent = ledger.stop_escaped(group);
        let (cleanup, reasons) = ledger.observe_with(sent, read, probe_live);
        assert_eq!(cleanup.observed_survivors, 0);
        reasons
    }
}

fn expect_ready(mut output: impl BufRead) {
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
}

fn load() -> [f64; 3] {
    let mut values = [0.0; 3];
    // SAFETY: the array has space for all three requested load averages.
    assert_eq!(unsafe { libc::getloadavg(values.as_mut_ptr(), 3) }, 3);
    values
}

// On the macOS build server only:
// cargo test -p aft-base --lib -- macos_timeout_ancestry_stress --ignored --nocapture
#[test]
#[ignore = "spawns and stops hundreds of commands on the macOS build server"]
fn macos_timeout_ancestry_stress() {
    println!(
        "available CPUs: {}",
        std::thread::available_parallelism().unwrap()
    );
    for (pause_ms, repetitions) in [(0, 60), (80, 20), (95, 20), (100, 20), (120, 20)] {
        println!("before arm: load={:?} injected_delay_ms={pause_ms}", load());
        for &(name, script) in WORKLOADS {
            let mut counts = BTreeMap::<Unconfirmed, usize>::new();
            let mut incomplete = 0;
            let mut times = Vec::new();
            for attempt in 0..repetitions {
                let (running, launch) = Running::spawn(script, name == "pty");
                let pid = launch.pid;
                std::thread::sleep(Duration::from_millis(attempt % 8));
                let before = Instant::now();
                let ledger = Ledger::capture_with(Some(launch), Some(pid), || {
                    if pause_ms > 0 {
                        std::thread::sleep(Duration::from_millis(pause_ms));
                    }
                });
                times.push(before.elapsed().as_micros());
                let reasons = running.stop(pid, &ledger);
                incomplete += usize::from(!reasons.is_empty());
                for reason in reasons {
                    *counts.entry(reason).or_default() += 1;
                }
            }
            times.sort_unstable();
            println!(
                "{name}: {incomplete}/{repetitions} incomplete; reasons={counts:?}; capture_us p50={} p95={} max={}",
                times[times.len() / 2], times[(times.len() * 95).div_ceil(100) - 1], times[times.len() - 1]
            );
        }
        println!("after arm: load={:?} injected_delay_ms={pause_ms}", load());
    }
}
