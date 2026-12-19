use aft_tokenizer::count_tokens;
use std::time::{Duration, Instant};

const SMALL_BYTES: usize = 16 * 1024;
const INPUT_BYTES: usize = 128 * 1024;

/// Timed runs per input size. The fastest run is kept: load on a shared
/// runner only ever adds time, so the minimum is the closest to the real cost.
const RUNS: usize = 3;

/// The largest allowed ratio between counting 128 KiB and counting 16 KiB.
/// The large input is 8x the small one, so linear counting takes about 8x as
/// long and quadratic counting about 64x. A runner that is slow overall slows
/// both sizes alike and leaves the ratio near 8x; 20x leaves room for timing
/// noise while still failing when a superlinear term costs more than about a
/// quarter of the linear work at 16 KiB.
const MAX_SCALING: u32 = 20;

/// Fixed allowance added to the scaled small timing, so that an input counted
/// in a few milliseconds cannot fail on scheduler jitter alone.
const SCALING_SLACK: Duration = Duration::from_millis(50);

/// Backstop for a slowdown the ratio cannot see, such as a large fixed cost
/// per call. Far above any runner seen so far (2.8 s on a slow hosted Windows
/// runner in a debug build), so machine speed alone never reaches it.
const CEILING: Duration = Duration::from_secs(20);

fn repeat_to_size(seed: &str) -> String {
    seed.repeat(INPUT_BYTES.div_ceil(seed.len()))[..INPUT_BYTES].to_owned()
}

fn fixtures() -> Vec<(&'static str, String)> {
    // Windows checkouts may convert this fixture to CRLF; normalize so the
    // pinned token count below is the same on every platform.
    let normal = repeat_to_size(
        &include_str!(
            "../../../benchmarks/compression-tokens/fixtures/deploy-container/journalctl.txt"
        )
        .replace("\r\n", "\n"),
    );
    let unbroken = repeat_to_size("abcdefghijklmnopqrstuvwxyz0123456789");
    // Deterministic, varied base64 characters without line wrapping.
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut state = 0x1234_5678_u32;
    let base64 = (0..INPUT_BYTES)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            alphabet[(state >> 26) as usize] as char
        })
        .collect();
    let progress = repeat_to_size("\r[========================================]42%1234567890");
    vec![
        ("normal", normal),
        ("unbroken", unbroken),
        ("base64", base64),
        ("progress", progress),
        ("repeated", "a".repeat(INPUT_BYTES)),
    ]
}

/// Count `text` once and time it.
fn timed_count(text: &str) -> (usize, Duration) {
    let start = Instant::now();
    let count = count_tokens(std::hint::black_box(text)).unwrap();
    (count, start.elapsed())
}

/// The fastest of [`RUNS`] timings for the small and the large input. The two
/// sizes alternate, so a burst of load on the runner falls on both of them
/// rather than on one size only.
fn fastest_small_and_large(text: &str) -> ((usize, Duration), (usize, Duration)) {
    let mut small = (0, Duration::MAX);
    let mut large = (0, Duration::MAX);
    for _ in 0..RUNS {
        for (input, best) in [(&text[..SMALL_BYTES], &mut small), (text, &mut large)] {
            let (count, elapsed) = timed_count(input);
            assert!(
                best.0 == 0 || best.0 == count,
                "token count changed between runs"
            );
            *best = (count, best.1.min(elapsed));
        }
    }
    (small, large)
}

/// A description of the problem when counting the large input took more than
/// [`MAX_SCALING`] times as long as counting the small one.
fn scaling_problem(small: Duration, large: Duration) -> Option<String> {
    let allowed = small * MAX_SCALING + SCALING_SLACK;
    (large > allowed).then(|| {
        format!(
            "{INPUT_BYTES} bytes took {large:?}, more than {MAX_SCALING}x the {small:?} \
             for {SMALL_BYTES} bytes (allowed {allowed:?}); counting is superlinear"
        )
    })
}

#[test]
fn long_run_count_timings() {
    // Initialize the shared vocabulary before measuring per-input work.
    count_tokens("warm up").unwrap();
    for (name, text) in fixtures() {
        let ((small_count, small), (count, large)) = fastest_small_and_large(&text);
        eprintln!("{name}: {SMALL_BYTES} bytes, {small_count} tokens, {small:?}");
        eprintln!("{name}: {INPUT_BYTES} bytes, {count} tokens, {large:?}");
        assert!(small_count > 0 && count > 0);
        if let Some(problem) = scaling_problem(small, large) {
            panic!("{name}: {problem}");
        }
        assert!(
            large < CEILING,
            "{name}: counting {INPUT_BYTES} bytes took {large:?}"
        );
        if name == "normal" {
            // Fixed normal-log baseline, not computed from another
            // invocation of the tokenizer under test.
            assert_eq!(count, 40_280);
        }
    }
}

/// The scaling check depends on the ratio between sizes, not on how fast the
/// machine is: these timings are fixed, so the outcome cannot vary by runner.
#[test]
fn scaling_check_tells_a_slow_runner_from_superlinear_counting() {
    let ms = Duration::from_millis;
    // Linear counting on a slow hosted Windows runner (the base64 fixture),
    // which failed the former fixed 2 s ceiling.
    assert_eq!(scaling_problem(ms(311), ms(2_814)), None);
    // The same linear counting on a runner ten times slower still.
    assert_eq!(scaling_problem(ms(3_110), ms(28_140)), None);
    // Tiny timings: jitter of a few milliseconds is absorbed by the slack.
    assert_eq!(scaling_problem(ms(1), ms(40)), None);
    // Quadratic counting: 8x the bytes takes 64x the time.
    assert!(scaling_problem(ms(200), ms(12_800)).is_some());
    // Linear work of 100 ms at 16 KiB plus a quadratic term of half that:
    // 150 ms at 16 KiB, and 800 ms + 64 x 50 ms = 4 s at 128 KiB.
    assert!(scaling_problem(ms(150), ms(4_000)).is_some());
}
