use super::*;
use crate::scans::order;

#[test]
fn fixture() {
    let Some(parent) = std::env::var_os("AFT_TEST_SCAN_PARENT") else {
        return;
    };
    #[cfg(target_os = "macos")]
    let priority = std::env::var_os("AFT_TEST_SCAN_PRIORITY").unwrap();
    println!("aft document fixture");
    #[cfg(target_os = "macos")]
    let result = run_entry(&[parent, priority]);
    #[cfg(any(target_os = "linux", windows))]
    let result = {
        let _ = parent;
        #[cfg(windows)]
        {
            let mut attached = [0];
            io::stdin().read_exact(&mut attached).unwrap();
            assert_eq!(attached, [1]);
        }
        if serve(|_| unreachable!("fixture does not call the model")).is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    };
    std::process::exit(i32::from(result != ExitCode::SUCCESS));
}

pub(super) fn respond(out: &mut impl Write, pixels: Raster) -> io::Result<()> {
    let fixture = || order::Line {
        left: 0.1,
        right: 0.7,
        bottom: 0.6,
        top: 0.7,
        confidence: 1.0,
        text: "Alder lanterns 7352".into(),
    };
    match pixels.gray[0] {
        1 => thread::sleep(Duration::from_secs(2)),
        2 => {
            out.write_all(&[1, 0, 0, 0, 0xff])?;
            return out.flush();
        }
        3 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: (0..4097).map(|_| fixture()).collect(),
                    covered: None,
                    unread: 0,
                }),
            )
        }
        4 => {
            out.write_all(&[50, 0, 0, 0, b'['])?;
            out.flush()?;
            std::process::exit(1)
        }
        5 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: vec![
                        fixture(),
                        order::Line {
                            confidence: 0.2,
                            text: "smudge".into(),
                            ..fixture()
                        },
                    ],
                    covered: Some(0.9),
                    unread: 0,
                }),
            )
        }
        6 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: vec![
                        fixture(),
                        order::Line {
                            confidence: 0.2,
                            ..fixture()
                        },
                        order::Line {
                            confidence: 0.4,
                            ..fixture()
                        },
                    ],
                    covered: Some(0.9),
                    unread: 0,
                }),
            )
        }
        7 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: vec![order::Line {
                        text: "Aлder lanterns 7352".into(),
                        ..fixture()
                    }],
                    covered: None,
                    unread: 0,
                }),
            )
        }
        8 => {
            // SIGTERM gives the real pipe an abnormal end and an exit status
            // without making the system write crash reports during unit tests.
            #[cfg(unix)]
            unsafe {
                libc::raise(libc::SIGTERM);
                libc::_exit(1)
            }
            #[cfg(windows)]
            std::process::exit(8);
        }
        9 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: vec![fixture()],
                    covered: Some(0.74),
                    unread: 0,
                }),
            )
        }
        10 => {
            return write_reply(
                out,
                Reply::Observation(quality::Observation {
                    lines: vec![order::Line {
                        text: "Μια πράσινη λάμπα".into(),
                        ..fixture()
                    }],
                    covered: None,
                    unread: 0,
                }),
            )
        }
        #[cfg(any(target_os = "linux", windows))]
        13 => return write_reply(out, Reply::Failed(ScanDiagnostic::Paddle(2))),
        #[cfg(target_os = "macos")]
        11 => {
            let mut attempts = quality::Rotations::default();
            attempts.record(
                0,
                quality::Observation {
                    lines: vec![order::Line {
                        confidence: 0.3,
                        ..fixture()
                    }],
                    covered: Some(0.63),
                    unread: 0,
                },
            );
            // Both rotations would pass the ordinary upright rule, but the
            // first is missing the shapes and the second lacks 90% certainty.
            let no_shapes = quality::Observation {
                lines: vec![fixture()],
                covered: None,
                unread: 0,
            };
            let uncertain = quality::Observation {
                lines: vec![
                    fixture(),
                    order::Line {
                        confidence: 0.3,
                        text: "smudge".into(),
                        ..fixture()
                    },
                ],
                covered: Some(0.8),
                unread: 0,
            };
            assert!(no_shapes.accepted() && uncertain.accepted());
            attempts.record(1, uncertain);
            attempts.record(2, no_shapes);
            return write_reply(out, selection_reply(attempts.finish()));
        }
        #[cfg(target_os = "macos")]
        12 => {
            let mut attempts = quality::Rotations::default();
            attempts.record(
                0,
                quality::Observation {
                    lines: vec![],
                    covered: None,
                    unread: 0,
                },
            );
            attempts.record(
                1,
                quality::Observation {
                    lines: vec![order::Line {
                        text: "Alder".into(),
                        ..fixture()
                    }],
                    covered: None,
                    unread: 0,
                },
            );
            attempts.record(
                2,
                quality::Observation {
                    lines: vec![fixture()],
                    covered: None,
                    unread: 0,
                },
            );
            return write_reply(out, selection_reply(attempts.finish()));
        }
        _ => {}
    }
    write_reply(
        out,
        Reply::Observation(quality::Observation {
            lines: vec![fixture()],
            covered: None,
            unread: 0,
        }),
    )
}

fn raster(case: u8) -> Raster {
    Raster {
        width: 1,
        height: 1,
        gray: vec![case],
    }
}

#[cfg(any(target_os = "linux", windows))]
fn unused_paths() -> PortablePaths {
    PortablePaths {
        runtime: PathBuf::new(),
        detection: PathBuf::new(),
        recognition: PathBuf::new(),
        dictionary: PathBuf::new(),
        orientation: PathBuf::new(),
    }
}

fn start_fixture(root: &Path) -> Recogniser {
    let deadline = Instant::now() + Duration::from_secs(5);
    #[cfg(target_os = "macos")]
    let reader = Recogniser::start(root, false, deadline, || true);
    #[cfg(any(target_os = "linux", windows))]
    let reader = Recogniser::start(root, false, &unused_paths(), deadline, || true);
    reader.unwrap()
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn scan_pending_runtime_leaves_the_page_for_the_next_read() {
    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-pending")
            .unwrap();
    let mut supervisor = Supervisor::default();
    let mut read = |ready| supervisor.read(dir.path(), false, || Ok(ready), raster(0), || true);
    assert!(matches!(read(None), Ok(None)));
    assert!(matches!(read(None), Ok(None)));
    assert!(matches!(
        read(Some(unused_paths())),
        Ok(Some(ScanPage::Text { .. }))
    ));
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn scan_inference_failure_leaves_the_page_unreadable_and_starts_fresh() {
    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-recovery")
            .unwrap();
    let mut supervisor = Supervisor::default();
    let mut starts = 0;
    let mut read = |case| {
        supervisor.read(
            dir.path(),
            false,
            || {
                starts += 1;
                Ok(Some(unused_paths()))
            },
            raster(case),
            || true,
        )
    };
    assert!(matches!(
        read(13),
        Ok(Some(ScanPage::Failed(ScanDiagnostic::Paddle(2))))
    ));
    assert!(matches!(read(0), Ok(Some(ScanPage::Text { .. }))));
    assert_eq!(starts, 2, "the second page must use a fresh recogniser");
}

#[test]
fn scan_recogniser_pipe_checks_proof_and_rejects_bad_or_late_replies() {
    let dir = aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-wire")
        .unwrap();
    for (case, expected) in [(0, true), (1, false), (2, false), (3, false), (4, false)] {
        let mut reader = start_fixture(dir.path());
        let delay = if case == 1 {
            Duration::from_millis(150)
        } else {
            Duration::from_secs(5)
        };
        let reply = reader.read(raster(case), Instant::now() + delay, || true);
        if expected {
            let Ok(Some(ScanPage::Text { text, .. })) = reply else {
                panic!("expected a recognised line")
            };
            assert_eq!(text, "Alder lanterns 7352");
        } else {
            assert!(reply.is_err(), "invalid fixture case {case} was accepted");
        }
    }
}

#[test]
fn scan_recogniser_keeps_good_lines_and_checks_page_wide_confidence_coverage_and_script() {
    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-quality")
            .unwrap();
    let mut reader = start_fixture(dir.path());
    let mut read = |case| {
        reader.read(
            raster(case),
            Instant::now() + Duration::from_secs(5),
            || true,
        )
    };
    let Ok(Some(ScanPage::Text {
        text,
        partial: true,
        metrics,
        geometry: Some(geometry),
    })) = read(5)
    else {
        panic!("a low-confidence smudge erased a readable scan")
    };
    assert_eq!(text, "Alder lanterns 7352");
    assert_eq!(metrics.lines, 2);
    assert_eq!(metrics.lowest, Some(0.2));
    assert_eq!(geometry.turns, 0);
    assert_eq!(geometry.boxes.len(), 1);
    assert!(
        matches!(read(6), Ok(Some(ScanPage::Rejected(_)))),
        "one third reliable did not reach 70%"
    );
    assert!(
        matches!(read(7), Ok(Some(ScanPage::Rejected(_)))),
        "mixed scripts did not form a reliable word"
    );
    assert!(
        matches!(read(9), Ok(Some(ScanPage::Rejected(_)))),
        "74% coverage did not reach 75%"
    );
    assert!(
        matches!(read(10), Ok(Some(ScanPage::Text { partial: false, .. }))),
        "unmixed Greek should not be refused by script alone"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn scan_recogniser_rejects_rotated_noise_and_chooses_the_more_confident_upside_down_page() {
    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-rotation")
            .unwrap();
    let mut reader = start_fixture(dir.path());
    let mut read = |case| {
        reader.read(
            raster(case),
            Instant::now() + Duration::from_secs(5),
            || true,
        )
    };
    let Ok(Some(ScanPage::Rejected(metrics))) = read(11) else {
        panic!("a rotated attempt overrode evidence of unreadable writing")
    };
    assert_eq!(metrics.lowest, Some(0.3));
    assert_eq!(metrics.covered, Some(0.63));
    let Ok(Some(ScanPage::Text {
        text,
        geometry: Some(geometry),
        ..
    })) = read(12)
    else {
        panic!("upside-down text should have been readable")
    };
    assert_eq!(text, "Alder lanterns 7352");
    assert_eq!(geometry.turns, 2);
}

#[test]
fn scan_recogniser_restarts_after_one_death_and_stops_after_two_consecutive_deaths() {
    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-deaths")
            .unwrap();
    let mut supervisor = Supervisor::default();
    #[cfg(target_os = "macos")]
    let mut read = |case| supervisor.read(dir.path(), false, raster(case), || true);
    #[cfg(any(target_os = "linux", windows))]
    let mut read = |case| {
        supervisor.read(
            dir.path(),
            false,
            || Ok(Some(unused_paths())),
            raster(case),
            || true,
        )
    };
    #[cfg(unix)]
    let exited = |result| matches!(result, Err(Ended::Signal(libc::SIGTERM)));
    #[cfg(windows)]
    let exited = |result| matches!(result, Err(Ended::Exit(8)));
    assert!(exited(read(8)));
    assert!(matches!(read(0), Ok(Some(ScanPage::Text { .. }))));
    assert!(exited(read(8)));
    assert!(exited(read(8)));
    assert!(matches!(read(0), Err(Ended::Disabled)));
}
