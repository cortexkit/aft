//! What one look of a waiting `bash_watch` costs. Ignored: it prints numbers
//! and asserts nothing about them. Run it from a release-like build:
//! `cargo test --profile ci-storm -p aft-tools --lib -- --ignored --nocapture watch_look_cost`

use super::scan_tests::Subject;
use super::*;
use crate::bash_background::HardKill;
use std::io::Write as _;
use std::sync::atomic::AtomicU64;

const OUTPUT_BYTES: usize = 10 * 1024 * 1024;

/// CPU time of the whole process: page reads run on helper threads.
fn process_cpu() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

/// A wait past its first two minutes, where a long one spends most of its
/// life, for a pattern that never appears.
fn cost_job(subject: &Subject, pattern: bool) -> WatchJob {
    let now = Instant::now();
    let started = now.checked_sub(Duration::from_secs(121)).unwrap_or(now);
    let mut job = subject.job(pattern.then_some("NEVER-SEEN"));
    job.budget = ReplyBudget::with_deadline(started, started + Duration::from_secs(1_800));
    job
}

fn cost(iterations: u32, mut work: impl FnMut()) -> f64 {
    let before = process_cpu();
    for _ in 0..iterations {
        work();
    }
    (process_cpu() - before).as_secs_f64() * 1e6 / f64::from(iterations)
}

fn parts(name: &str, subject: &Subject) {
    let job = cost_job(subject, true);
    let window = Duration::from_millis(MAX_WATCH_TIMEOUT_MS);
    let snapshot = job.observed_status(0).unwrap();
    let (mut stdout, mut stderr) = (StreamScan::default(), StreamScan::default());
    let pattern = job.pattern.as_ref().unwrap();
    loop {
        assert!(job
            .scan(pattern, &snapshot, &mut stdout, &mut stderr)
            .is_none());
        if !stdout.has_more && !stderr.has_more {
            break;
        }
    }
    let renew = cost(20_000, || {
        job.registry
            .renew_hard_kill(&job.task_id, &job.session, window);
    });
    let snapshot_cost = cost(20_000, || {
        job.observed_status(0).unwrap();
    });
    let remaining = cost(20_000, || {
        job.registry.hard_kill_remaining(&job.task_id, &job.session);
    });
    let deadline = Instant::now() + Duration::from_secs(1_800);
    let stat = cost(2_000, || {
        let stamp = job.registry.wait_capture_stamp_until(
            &job.task_id,
            &job.session,
            &snapshot.info.mode,
            deadline,
        );
        assert!(stamp.unwrap().is_some());
    });
    let scan = cost(2_000, || {
        assert!(job
            .scan(pattern, &snapshot, &mut stdout, &mut stderr)
            .is_none());
    });
    println!(
        "LOOK PARTS {:<12} renew_hard_kill {renew:>7.2} us  observed_status {snapshot_cost:>7.2} us  hard_kill_remaining {remaining:>6.2} us  size check {stat:>7.2} us  scan {scan:>8.2} us",
        name,
    );
}

/// Real waits on the real clock: the process CPU they use beyond an idle
/// registry, and that CPU divided by the looks they made.
fn waits(name: &str, subject: &Subject, count: usize, pattern: bool) {
    let sample = Duration::from_secs(10);
    let idle = {
        let before = process_cpu();
        std::thread::sleep(sample);
        process_cpu() - before
    };
    let looks = Arc::new(AtomicU64::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let token = crate::executor::JobCancellation::new();
    let threads: Vec<_> = (0..count)
        .map(|_| {
            let job = cost_job(subject, pattern);
            let (token, looks, reads) = (token.clone(), looks.clone(), reads.clone());
            std::thread::spawn(move || {
                let mut seen = poll_tests::scans();
                let _hook = poll_tests::on_park(move |_, _| {
                    looks.fetch_add(1, Ordering::Relaxed);
                    let scans = poll_tests::scans();
                    reads.fetch_add((scans - seen) as u64, Ordering::Relaxed);
                    seen = scans;
                    false
                });
                assert!(job.wait(&token).is_none());
            })
        })
        .collect();
    // The first looks page through output that is already there.
    std::thread::sleep(Duration::from_secs(if pattern { 10 } else { 2 }));
    let (cpu_before, looks_before) = (process_cpu(), looks.load(Ordering::Relaxed));
    let reads_before = reads.load(Ordering::Relaxed);
    std::thread::sleep(sample);
    let cpu = (process_cpu() - cpu_before).saturating_sub(idle);
    let looks = looks.load(Ordering::Relaxed) - looks_before;
    let reads = reads.load(Ordering::Relaxed) - reads_before;
    token.request_cancel();
    for thread in threads {
        thread.join().unwrap();
    }
    println!(
        "WAITS {:<12} {count:>3} waits pattern={pattern:<5} looks {looks:>6} reads {reads:>6}  cpu {:>9.2} ms in 10 s ({:>6.3} % of a core)  {:>8.2} us/look",
        name,
        cpu.as_secs_f64() * 1e3,
        cpu.as_secs_f64() * 100.0 / sample.as_secs_f64(),
        cpu.as_secs_f64() * 1e6 / looks.max(1) as f64
    );
}

/// The same sleeps without any look: what the waiting threads cost on their own.
fn bare_parks(count: usize, pause: Duration) {
    let sample = Duration::from_secs(10);
    let token = crate::executor::JobCancellation::new();
    let parks = Arc::new(AtomicU64::new(0));
    let threads: Vec<_> = (0..count)
        .map(|_| {
            let (token, parks) = (token.clone(), parks.clone());
            std::thread::spawn(move || {
                while !token.wait_for_cancellation_or(pause, || false) {
                    parks.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    let (cpu, before) = (process_cpu(), parks.load(Ordering::Relaxed));
    std::thread::sleep(sample);
    let cpu = process_cpu() - cpu;
    let parks = parks.load(Ordering::Relaxed) - before;
    token.request_cancel();
    for thread in threads {
        thread.join().unwrap();
    }
    println!(
        "PARKS {count:>3} threads pause {pause:?}  parks {parks:>6}  cpu {:>8.2} ms in 10 s  {:>6.2} us/park",
        cpu.as_secs_f64() * 1e3,
        cpu.as_secs_f64() * 1e6 / parks.max(1) as f64
    );
}

#[test]
#[ignore = "prints what one look costs; needs a release-like build and a quiet machine"]
fn watch_look_cost() {
    let subjects = [
        ("quiet", Subject::local("sleep 900", HardKill::Default)),
        ("10MB", Subject::local("sleep 900", HardKill::Default)),
        ("pty", Subject::pty("sleep 900")),
        ("remote", Subject::remote()),
    ];
    let output = subjects[1].1.paths().stdout;
    std::fs::OpenOptions::new()
        .append(true)
        .open(output)
        .unwrap()
        .write_all(&b"0123456789abcde\n".repeat(OUTPUT_BYTES / 16))
        .unwrap();
    bare_parks(100, Duration::from_secs(1));
    bare_parks(100, Duration::from_millis(100));
    for (name, subject) in &subjects {
        parts(name, subject);
    }
    for (name, subject) in &subjects {
        for pattern in [false, true] {
            for count in [1, 100] {
                waits(name, subject, count, pattern);
            }
        }
    }
}
