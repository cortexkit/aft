use super::*;

const MARKER: &str = "[AFT MXC start unique]";

fn run_attempts(
    code: i32,
    output: Option<(Output, Output)>,
    marked_bash: bool,
    cancelled: bool,
    second_code: i32,
) -> (i32, u32, u32) {
    let mut attempts = 0;
    let mut logs = 0;
    let mut output = output;
    let result = once(
        marked_bash,
        || -> io::Result<_> {
            attempts += 1;
            Ok(if attempts == 1 {
                Attempt {
                    code,
                    output: output.take(),
                }
            } else {
                Attempt {
                    code: second_code,
                    output: Some((Output::Empty, Output::Empty)),
                }
            })
        },
        || cancelled,
        || logs += 1,
    );
    (result.unwrap(), attempts, logs)
}

#[test]
fn retries_one_silent_bash_access_violation() {
    assert_eq!(
        run_attempts(
            ACCESS_VIOLATION,
            Some((Output::Empty, Output::Empty)),
            true,
            false,
            0,
        ),
        (0, 2, 1)
    );
}

#[test]
fn reports_the_second_crash_without_retrying_it() {
    assert_eq!(
        run_attempts(
            ACCESS_VIOLATION,
            Some((Output::Empty, Output::Empty)),
            true,
            false,
            ACCESS_VIOLATION,
        ),
        (ACCESS_VIOLATION, 2, 1)
    );
}

#[test]
fn does_not_retry_without_all_the_startup_crash_evidence() {
    use Output::{Bytes, Empty, Started, Unobserved};
    for (code, output, marked_bash, cancelled) in [
        (0, Some((Empty, Empty)), true, false),
        (1, Some((Empty, Empty)), true, false),
        (ACCESS_VIOLATION, Some((Started, Empty)), true, false),
        (ACCESS_VIOLATION, Some((Bytes, Empty)), true, false),
        (ACCESS_VIOLATION, Some((Empty, Bytes)), true, false),
        (ACCESS_VIOLATION, Some((Unobserved, Empty)), true, false),
        (ACCESS_VIOLATION, Some((Empty, Unobserved)), true, false),
        (ACCESS_VIOLATION, None, true, false),
        (ACCESS_VIOLATION, Some((Empty, Empty)), false, false),
        (ACCESS_VIOLATION, Some((Empty, Empty)), true, true),
    ] {
        assert_eq!(
            run_attempts(code, output, marked_bash, cancelled, 0),
            (code, 1, 0)
        );
    }
}

#[test]
fn strips_only_the_first_complete_frame_across_reads() {
    struct OneByteAtATime<'a>(&'a [u8]);
    impl Read for OneByteAtATime<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(&mut buffer[..1])
        }
    }
    let before = b"startup output [AFT MXC start similar\xff\n";
    let partial = &MARKER.as_bytes()[..MARKER.len() - 1];
    let input = [
        before.as_slice(),
        MARKER.as_bytes(),
        b"user output: ",
        MARKER.as_bytes(),
        partial,
    ]
    .concat();
    let mut forwarded = Vec::new();
    assert_eq!(
        copy_output(Some(OneByteAtATime(&input)), &mut forwarded, Some(MARKER)).unwrap(),
        Output::Started
    );
    assert_eq!(
        forwarded,
        [
            before.as_slice(),
            b"user output: ",
            MARKER.as_bytes(),
            partial
        ]
        .concat()
    );
}

#[test]
fn forwards_nonmatching_and_incomplete_frames_as_output() {
    for input in [
        b"[AFT MXC start different]".as_slice(),
        &MARKER.as_bytes()[..MARKER.len() - 1],
    ] {
        let mut forwarded = Vec::new();
        assert_eq!(
            copy_output(Some(input), &mut forwarded, Some(MARKER)).unwrap(),
            Output::Bytes
        );
        assert_eq!(forwarded, input);
    }
}

#[cfg(windows)]
#[test]
fn windows_mxc_retries_a_fake_launcher_that_exits_with_an_access_violation() {
    use std::process::{Command, Stdio};

    let mut launches = 0;
    let mut logs = 0;
    let result = once(
        true,
        || -> io::Result<_> {
            launches += 1;
            let args = if launches == 1 {
                "exit /b -1073741819".to_owned()
            } else {
                format!("echo {MARKER}")
            };
            let result = Command::new("cmd.exe")
                .args(["/d", "/c", &args])
                .stdin(Stdio::null())
                .output()?;
            if launches == 1 {
                assert_eq!(result.status.code(), Some(ACCESS_VIOLATION));
            }
            let mut stdout = Vec::new();
            let stdout_state =
                copy_output(Some(result.stdout.as_slice()), &mut stdout, Some(MARKER))?;
            let stderr_state = copy_output(Some(result.stderr.as_slice()), io::sink(), None)?;
            if launches == 2 {
                assert_eq!(stdout_state, Output::Started);
                assert_eq!(stdout, b"\r\n");
            }
            Ok(Attempt {
                code: result.status.code().unwrap(),
                output: Some((stdout_state, stderr_state)),
            })
        },
        || false,
        || logs += 1,
    );
    assert_eq!((result.unwrap(), launches, logs), (0, 2, 1));
}
