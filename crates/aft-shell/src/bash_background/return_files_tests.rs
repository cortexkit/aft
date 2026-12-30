use super::*;

#[test]
fn requested_paths_are_relative_files_listed_once_and_at_most_64() {
    use std::path::Path;

    let root = Path::new("checkout");
    let paths = |list: &[&str]| list.iter().map(|path| path.to_string()).collect::<Vec<_>>();
    let check = |list: &[&str]| check_requested_paths(&paths(list), root, root);
    assert_eq!(
        check(&["out.json", "dist/app.bin"]),
        Ok(paths(&["out.json", "dist/app.bin"]))
    );
    let too_many: Vec<String> = (0..=MAX_RETURN_PATHS).map(|n| format!("f{n}")).collect();
    assert_eq!(
        check_requested_paths(&too_many, root, root),
        Err("return_paths lists 65 paths; at most 64 are allowed".into())
    );
    assert_eq!(
        check(&["/etc/passwd"]),
        Err("return_paths path /etc/passwd must be relative to workdir".into())
    );
    let refused = [
        ("../outside.txt", "must not use .."),
        ("dist/../../outside.txt", "must not use .."),
        ("dist/", "names a directory"),
        (".", "names a directory"),
        ("", "empty path"),
    ];
    for (path, reason) in refused {
        let error = check(&[path]).unwrap_err();
        assert!(error.contains(reason), "{path:?}: {error}");
    }
    assert_eq!(
        check(&["a.txt", "a.txt"]),
        Err("return_paths lists a.txt twice".into())
    );
}

#[test]
fn requested_paths_normalize_parent_steps_without_reading_the_filesystem() {
    use std::path::Path;

    let root = Path::new(std::path::MAIN_SEPARATOR_STR).join("checkout");
    let workdir = root.join("rune");
    let check = |paths: &[&str]| {
        let paths = paths
            .iter()
            .map(|path| path.to_string())
            .collect::<Vec<_>>();
        check_requested_paths(&paths, &workdir, &root)
    };
    let checked = check(&["../capture.png", "nonexistent/../out.txt"]).unwrap();
    assert_eq!(Path::new(&checked[0]), Path::new("../capture.png"));
    assert_eq!(checked[1], "out.txt");
    assert_eq!(
        check(&["../../outside.txt"]),
        Err("return_paths path ../../outside.txt must not use ..".into())
    );
    assert_eq!(
        check(&["../../../checkout/out.txt"]),
        Err("return_paths path ../../../checkout/out.txt must not use ..".into())
    );
    assert_eq!(
        check(&["unused/../out.txt", "out.txt"]),
        Err("return_paths lists out.txt twice".into())
    );
}

#[test]
fn report_lists_each_path_once_with_its_size_or_reason() {
    let report = render_report(&[
        ReturnedPath {
            checkout_path: None,
            beside: None,
            path: "dist/app.bin".into(),
            outcome: ReturnOutcome::returned(430_112),
        },
        ReturnedPath {
            checkout_path: None,
            beside: None,
            path: "dist/one.txt".into(),
            outcome: ReturnOutcome::returned(1),
        },
        ReturnedPath {
            checkout_path: None,
            beside: None,
            path: "dist/absent.txt".into(),
            outcome: ReturnOutcome::NotReturned {
                reason: NotReturned::Runner {
                    cause: "missing".into(),
                },
            },
        },
        ReturnedPath {
            checkout_path: None,
            beside: None,
            path: "dist/large.bin".into(),
            outcome: ReturnOutcome::NotReturned {
                reason: NotReturned::Runner {
                    cause: "over_cap".into(),
                },
            },
        },
    ]);
    assert_eq!(
        report,
        "Files requested back from the server (return_paths):\n  \
         dist/app.bin: returned (430112 bytes)\n  \
         dist/one.txt: returned (1 byte)\n  \
         dist/absent.txt: not returned (no such file on the server)\n  \
         dist/large.bin: not returned (it would take the total past the 10 MiB limit)"
    );
}

#[test]
fn a_local_non_regular_path_is_reported_in_the_approved_words() {
    let report = render_report(&[ReturnedPath {
        checkout_path: None,
        beside: None,
        path: "dist/app.bin".into(),
        outcome: ReturnOutcome::NotReturned {
            reason: NotReturned::NotRegular,
        },
    }]);
    assert_eq!(
        report,
        "Files requested back from the server (return_paths):\n  \
         dist/app.bin: not returned (a symlink or other non-regular file is already at this path; AFT left it unchanged)"
    );
}

mod receiving {
    use super::super::*;
    use crate::bash_background::persistence::PinnedDir;
    use crate::exec_remote::return_vectors::{
        return_vector, return_vector_paths, return_vector_records, RETURN_VECTORS,
    };
    use crate::exec_remote::types::StreamRecord;
    use aft_base::test_links::{link_dir, link_file};
    use base64::Engine;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::sync::Arc;

    /// A private staging folder outside the project, like a task's control
    /// folder.
    fn private_folder() -> (tempfile::TempDir, Arc<PinnedDir>) {
        let dir = tempfile::tempdir().unwrap();
        let pinned = Arc::new(PinnedDir::open(&fs::canonicalize(dir.path()).unwrap()).unwrap());
        (dir, pinned)
    }

    fn receiver(name: &str, root: &Path, private: &Arc<PinnedDir>) -> ReturnReceiver {
        let cap = return_vector(name)["cap_bytes"].as_u64().unwrap();
        ReturnReceiver::new(
            return_vector_paths(name),
            cap,
            root,
            root,
            None,
            private.clone(),
            "task-1",
        )
        .unwrap()
    }

    /// Feed a vector's returned-file records to a receiver rooted at `root`.
    fn receive(name: &str, root: &Path) -> Vec<ReturnedPath> {
        let (_dir, private) = private_folder();
        let mut receiver = receiver(name, root, &private);
        // The stream names an expired replay's last output record; so does
        // this, for vectors whose manifest has an expired entry.
        let mut last_output = None;
        for record in return_vector_records(name) {
            match record {
                StreamRecord::Output(output) => last_output = Some(output.seq),
                StreamRecord::Started(started) => last_output = Some(started.seq),
                StreamRecord::ReturnChunk(chunk) => receiver.chunk(&chunk, &mut |_| Ok(())),
                StreamRecord::ReturnManifest(manifest) => {
                    let expired = manifest.files.iter().any(|entry| {
                        entry.cause()
                            == Some(&crate::exec_remote::types::ReturnPathsFailureCause::Expired)
                    });
                    return receiver.manifest(
                        &manifest,
                        last_output.filter(|_| expired),
                        &mut |_| Ok(()),
                    );
                }
                _ => {}
            }
        }
        panic!("{name} has no manifest")
    }

    /// Set a file's Unix permissions. Windows has none.
    fn set_mode(path: &Path, mode: u32) {
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        #[cfg(windows)]
        let _ = (path, mode);
    }

    /// Check a file's Unix permissions. Windows has none.
    fn assert_mode(path: &Path, expected: u32) {
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777,
            expected,
            "{path:?}"
        );
        #[cfg(windows)]
        let _ = (path, expected);
    }

    /// Every file under `root`, relative to it with `/` separators, sorted.
    fn files_under(root: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            for entry in fs::read_dir(directory).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    found.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        found.sort();
        found
    }

    #[test]
    fn published_vectors_place_exactly_the_verified_files() {
        for (name, _, _) in RETURN_VECTORS {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let report = receive(name, &root);
            let vector = return_vector(name);
            let expect = &vector["expect"];
            let mut expected_files = Vec::new();
            if let Some(code) = expect["error"]["code"].as_str() {
                for entry in &report {
                    assert_eq!(
                        entry.outcome,
                        ReturnOutcome::NotReturned {
                            reason: NotReturned::Unverified { code: code.into() }
                        },
                        "{name}"
                    );
                }
            } else {
                for (entry, expected) in report.iter().zip(expect["files"].as_array().unwrap()) {
                    assert_eq!(entry.path, expected["path"].as_str().unwrap(), "{name}");
                    if let Some(cause) = expected["cause"].as_str() {
                        assert_eq!(
                            entry.outcome,
                            ReturnOutcome::NotReturned {
                                reason: NotReturned::Runner {
                                    cause: cause.into()
                                }
                            },
                            "{name}"
                        );
                        continue;
                    }
                    let data = base64::engine::general_purpose::STANDARD
                        .decode(expected["data"].as_str().unwrap())
                        .unwrap();
                    assert_eq!(
                        entry.outcome,
                        ReturnOutcome::returned(data.len() as u64),
                        "{name}"
                    );
                    assert_eq!(fs::read(root.join(&entry.path)).unwrap(), data, "{name}");
                    expected_files.push(entry.path.clone());
                }
                assert_eq!(report.len(), expect["files"].as_array().unwrap().len());
            }
            expected_files.sort();
            // Nothing else is left behind: no failed path and no staging file.
            assert_eq!(files_under(&root), expected_files, "{name}");
        }
    }

    use crate::bash_background::registry::local_edits::{FileStamp, LocalEdits};
    use crate::bash_background::registry::runon_capture::capture_notes;

    /// `dist/hello.txt` comes back as `hello`, and `dist/absent.txt` doesn't.
    const ONE_FILE: &str = "failed-missing";
    /// Its job's number ends with `00000001`.
    const BESIDE: &str = "dist/hello.txt.returned-00000001";
    const RETURNED: &str = "  dist/hello.txt: returned (5 bytes)";
    const RETURNED_BESIDE: &str = "  dist/hello.txt: returned (5 bytes) as dist/hello.txt.returned-00000001; the local file changed after the job's copy was taken, so it was kept";

    /// Receive the file of [`ONE_FILE`] and return its line of the report.
    fn receive_one(root: &Path, local_edits: LocalEdits) -> (String, Vec<ReturnedPath>) {
        let (_dir, private) = private_folder();
        let mut receiver = receiver(ONE_FILE, root, &private).keep_local_edits(local_edits);
        let (report, _) = feed(&mut receiver, ONE_FILE);
        let line = render_report(&report).lines().nth(1).unwrap().to_owned();
        (line, report)
    }

    fn submitted(root: &Path) -> LocalEdits {
        LocalEdits {
            submitted: capture_notes(root, &return_vector_paths(ONE_FILE)).return_files_submitted,
            started_at_ms: 0,
        }
    }

    /// The returned file was built from the files as they were submitted. A
    /// local file written since then can hold work that is nowhere else.
    #[test]
    fn a_local_file_changed_while_the_job_ran_stays_and_the_returned_one_goes_beside_it() {
        for (before, now, expected) in [
            (
                Some("as submitted"),
                Some("edited while it ran"),
                RETURNED_BESIDE,
            ),
            (None, Some("created while it ran"), RETURNED_BESIDE),
            // Nothing is lost in these: the submitted file, no file, and the
            // very bytes the job returned.
            (Some("as submitted"), Some("as submitted"), RETURNED),
            (Some("as submitted"), None, RETURNED),
            (Some("as submitted"), Some("hello"), RETURNED),
        ] {
            let label = format!("{before:?} {now:?}");
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let local = root.join("dist/hello.txt");
            fs::create_dir(root.join("dist")).unwrap();
            if let Some(text) = before {
                fs::write(&local, text).unwrap();
            }
            let mut edits = submitted(&root);
            // A restarted AFT reads them back from the task record.
            let stamps: Vec<Option<FileStamp>> =
                serde_json::from_str(&serde_json::to_string(&edits.submitted).unwrap()).unwrap();
            edits.submitted = stamps;
            match now {
                None => fs::remove_file(&local).unwrap(),
                Some(text) if now != before => fs::write(&local, text).unwrap(),
                Some(_) => {}
            }
            let (line, _) = receive_one(&root, edits);
            assert_eq!(line, expected, "{label}");
            if expected == RETURNED {
                assert_eq!(fs::read(&local).unwrap(), b"hello", "{label}");
                assert_eq!(files_under(&root), ["dist/hello.txt"], "{label}");
            } else {
                assert_eq!(fs::read_to_string(&local).unwrap(), now.unwrap(), "{label}");
                assert_eq!(fs::read(root.join(BESIDE)).unwrap(), b"hello", "{label}");
                assert_eq!(files_under(&root), ["dist/hello.txt", BESIDE], "{label}");
            }
        }
    }

    /// A branch switch and back writes a file anew. Compare the bytes where
    /// possible, but keep the local copy if no checksum was saved.
    #[test]
    fn a_checksummed_local_file_written_again_with_the_same_bytes_is_replaced() {
        const MIB: usize = 1024 * 1024;
        for (size, last_byte, legacy, expected) in [
            (4, b'a', false, RETURNED),
            (4, b'b', false, RETURNED_BESIDE),
            (4, b'a', true, RETURNED_BESIDE),
            (MIB + 1, b'b', false, RETURNED_BESIDE),
            (64 * MIB, b'a', false, RETURNED),
        ] {
            let label = format!("{size} {last_byte}");
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let local = root.join("dist/hello.txt");
            fs::create_dir(root.join("dist")).unwrap();
            let mut bytes = vec![b'a'; size];
            fs::write(&local, &bytes).unwrap();
            let started = std::time::Instant::now();
            let edits = submitted(&root);
            if size == 64 * MIB {
                eprintln!(
                    "64 MiB return-path submission snapshot: {:?}",
                    started.elapsed()
                );
            }
            // A restarted AFT reads them back from the task record.
            let mut record = serde_json::to_value(&edits.submitted).unwrap();
            if legacy {
                record[0].as_object_mut().unwrap().remove("checksum");
            }
            let edits = LocalEdits {
                submitted: serde_json::from_value(record).unwrap(),
                ..edits
            };
            bytes[size - 1] = last_byte;
            let anew = root.join("dist/anew");
            fs::write(&anew, &bytes).unwrap();
            let file = fs::File::options().write(true).open(&anew).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
                .unwrap();
            drop(file);
            fs::rename(&anew, &local).unwrap();
            let (line, _) = receive_one(&root, edits);
            assert_eq!(line, expected, "{label}");
            let kept: &[u8] = if expected == RETURNED {
                b"hello"
            } else {
                &bytes
            };
            assert!(fs::read(&local).unwrap() == kept, "{label}");
        }
    }

    /// AFT 0.75.0 doesn't know that the file is beside the local one. It must
    /// still read the saved report, and must not call the local file returned.
    #[test]
    fn a_report_of_a_file_beside_a_newer_local_one_is_readable_by_0_75_0() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let edits = submitted(&root);
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello.txt"), "created while it ran").unwrap();
        let (_, report) = receive_one(&root, edits);
        assert_eq!(
            release_0_75::read(&report)[0].outcome,
            release_0_75::ReturnOutcome::NotReturned {
                reason: release_0_75::NotReturned::LocalWrite {
                    error: format!("the local file changed after the job's copy was taken, so it was kept; the returned file is {BESIDE}"),
                }
            }
        );
        // The current AFT reads its own report back unchanged.
        let saved = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<ReturnedPath>>(&saved).unwrap(),
            report
        );
    }

    /// A restart can receive the files of a job again, after the person edited
    /// the first copy.
    #[test]
    fn a_job_received_again_never_replaces_an_edited_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let before = submitted(&root);
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello.txt"), "created while it ran").unwrap();
        fs::write(root.join(BESIDE), "edited by the person").unwrap();
        let second = format!("{BESIDE}-2");
        let expected = RETURNED_BESIDE.replace(BESIDE, &second);
        // The third delivery finds the second one's copy and uses it again.
        for submitted in [before.submitted.clone(), before.submitted] {
            let (line, _) = receive_one(
                &root,
                LocalEdits {
                    submitted,
                    started_at_ms: 0,
                },
            );
            assert_eq!(line, expected);
            assert_eq!(
                fs::read_to_string(root.join(BESIDE)).unwrap(),
                "edited by the person"
            );
            assert_eq!(fs::read(root.join(&second)).unwrap(), b"hello");
            assert_eq!(
                files_under(&root),
                ["dist/hello.txt", BESIDE, second.as_str()]
            );
        }
    }

    /// A job that an older AFT started has no record of the submitted files.
    /// Only the time of the last change tells there whether a file is newer.
    #[test]
    fn without_a_record_of_the_submitted_files_the_time_of_the_change_decides() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        const HOUR_MS: u64 = 3_600_000;
        for (started_at_ms, expected, content) in [
            (now - HOUR_MS, RETURNED_BESIDE, "local"),
            (now + HOUR_MS, RETURNED, "hello"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let local = root.join("dist/hello.txt");
            fs::create_dir(root.join("dist")).unwrap();
            fs::write(&local, "local").unwrap();
            let edits = LocalEdits {
                submitted: Vec::new(),
                started_at_ms,
            };
            let (line, _) = receive_one(&root, edits);
            assert_eq!(line, expected);
            assert_eq!(fs::read_to_string(&local).unwrap(), content);
        }
    }

    /// Copying a large file to another disk takes time, in which an editor can
    /// save the local one.
    #[test]
    fn a_local_file_saved_while_the_returned_one_is_copied_stays() {
        for before in [None, Some("as submitted")] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            let local = root.join("dist/hello.txt");
            fs::create_dir(root.join("dist")).unwrap();
            if let Some(text) = before {
                fs::write(&local, text).unwrap();
            }
            let edits = submitted(&root);
            let saved = local.clone();
            let (line, _) = with_copy_for_test(|| {
                with_before_publish_for_test(
                    move |_| fs::write(&saved, "saved during the copy"),
                    || receive_one(&root, edits),
                )
            });
            assert_eq!(line, RETURNED_BESIDE, "{before:?}");
            assert_eq!(fs::read(&local).unwrap(), b"saved during the copy");
            assert_eq!(fs::read(root.join(BESIDE)).unwrap(), b"hello");
            assert_eq!(files_under(&root), ["dist/hello.txt", BESIDE]);
        }
    }

    #[test]
    fn disk_full_returns_publish_exclusively_at_both_names() {
        for race_at_side in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = fs::canonicalize(dir.path()).unwrap();
            fs::create_dir(root.join("dist")).unwrap();
            let local = root.join("dist/hello.txt");
            let beside = root.join(BESIDE);
            let collision = if race_at_side {
                fs::write(&local, "mine").unwrap();
                beside.clone()
            } else {
                local.clone()
            };
            let (_dir, private) = private_folder();
            let mut receiver = receiver(ONE_FILE, &root, &private);
            receiver.return_after_disk_full();
            let (report, _) = with_copy_for_test(|| {
                with_before_publish_for_test(
                    move |_| {
                        if !collision.exists() {
                            fs::write(&collision, "saved during delivery")?;
                        }
                        Ok(())
                    },
                    || feed(&mut receiver, ONE_FILE),
                )
            });
            let copy = report[0].beside.as_ref().unwrap();
            if race_at_side {
                assert_eq!(copy.path, format!("{BESIDE}-2"));
                assert_eq!(fs::read(beside).unwrap(), b"saved during delivery");
                assert_eq!(fs::read(local).unwrap(), b"mine");
            } else {
                assert_eq!(copy.path, BESIDE);
                assert_eq!(fs::read(local).unwrap(), b"saved during delivery");
            }
            assert_eq!(fs::read(root.join(&copy.path)).unwrap(), b"hello");
        }
    }

    #[cfg(unix)]
    #[test]
    fn disk_full_returns_reuse_an_exact_match_without_changing_permissions() {
        use std::os::unix::fs::MetadataExt;

        let vector = "two-files-executable-and-non-executable";
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        receive(vector, &root);
        let tool = root.join("dist/tool");
        let original = fs::metadata(&tool).unwrap();
        let deliver = || {
            let (_dir, private) = private_folder();
            let mut receiver = receiver(vector, &root, &private);
            receiver.return_after_disk_full();
            feed(&mut receiver, vector).0
        };

        let returned = deliver();
        assert!(returned[0].beside.is_none());
        assert!(render_report_with_cap(&returned, 0, true).contains(
            &format!("dist/tool: returned ({} bytes), but the build server's disk was full, so it may be incomplete", original.len())
        ));
        assert_eq!(fs::metadata(&tool).unwrap().ino(), original.ino());

        set_mode(&tool, original.mode() & 0o666);
        let returned = deliver();
        let copy = root.join(&returned[0].beside.as_ref().unwrap().path);
        assert_eq!(fs::read(&tool).unwrap(), fs::read(&copy).unwrap());
        assert_eq!(fs::metadata(&tool).unwrap().mode() & 0o111, 0);
        assert_eq!(fs::metadata(copy).unwrap().mode(), original.mode());
    }

    #[cfg(unix)]
    #[test]
    fn a_newer_local_file_with_the_returned_bytes_only_becomes_executable() {
        let vector = "two-files-executable-and-non-executable";
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        // The same job already placed both files, so their bytes are equal.
        receive(vector, &root);
        let (tool, other) = (root.join("dist/tool"), root.join("dist/empty.txt"));
        set_mode(&tool, 0o644);
        set_mode(&other, 0o755);
        let version = |path: &Path| {
            let metadata = fs::metadata(path).unwrap();
            (metadata.ino(), metadata.mtime(), metadata.mtime_nsec())
        };
        let before = (version(&tool), version(&other));
        let (_dir, private) = private_folder();
        let mut receiver = receiver(vector, &root, &private).keep_local_edits(LocalEdits {
            submitted: vec![None, None],
            started_at_ms: 0,
        });
        let (report, _) = feed(&mut receiver, vector);
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        assert_eq!((version(&tool), version(&other)), before, "not written");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(
            mode(&tool) & 0o700,
            0o700,
            "the server's file is executable"
        );
        assert_eq!(mode(&other) & 0o777, 0o755, "nobody asked to change it");
        assert_eq!(files_under(&root), ["dist/empty.txt", "dist/tool"]);
    }

    #[test]
    fn digest_mismatch_writes_nothing_and_keeps_the_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/app.bin"), b"older build").unwrap();
        let report = receive("refuse-digest-mismatch", &root);
        assert_eq!(
            report[0].outcome,
            ReturnOutcome::NotReturned {
                reason: NotReturned::Unverified {
                    code: "digest_mismatch".into()
                }
            }
        );
        assert_eq!(fs::read(root.join("dist/app.bin")).unwrap(), b"older build");
        assert_eq!(files_under(&root), ["dist/app.bin"]);
    }

    #[test]
    fn over_cap_path_writes_nothing_beside_a_returned_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/large.bin"), b"kept").unwrap();
        let report = receive("failed-over-cap", &root);
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(
            report[1].outcome,
            ReturnOutcome::NotReturned {
                reason: NotReturned::Runner {
                    cause: "over_cap".into()
                }
            }
        );
        assert_eq!(fs::read(root.join("dist/hello.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(root.join("dist/large.bin")).unwrap(), b"kept");
    }

    #[test]
    fn read_error_after_chunks_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let report = receive("read-error-after-chunks", &root);
        assert_eq!(
            report[0].outcome,
            ReturnOutcome::NotReturned {
                reason: NotReturned::Runner {
                    cause: "read_error".into()
                }
            }
        );
        assert_eq!(files_under(&root), ["dist/ok.txt"]);
    }

    #[test]
    fn symlinked_parent_leading_out_of_the_project_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        link_dir(&outside, root.join("dist")).unwrap();
        // The runner reports both files as returned and verified.
        let report = receive("two-files-one-empty", &root);
        for entry in &report {
            assert_eq!(
                entry.outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::OutsideProject
                },
                "{}",
                entry.path
            );
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(files_under(&root), Vec::<String>::new());
    }

    #[test]
    fn a_destination_symlink_is_refused_and_never_followed() {
        // A symlink at the destination is not replaced or followed, whether
        // it points outside the project or at another file inside it.
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let outside = base.join("outside.txt");
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(&outside, b"not ours").unwrap();
        fs::write(root.join("kept.txt"), b"inside").unwrap();
        link_file(&outside, root.join("dist/hello.txt")).unwrap();
        link_file(root.join("kept.txt"), root.join("dist/empty.txt")).unwrap();
        let report = receive("two-files-one-empty", &root);
        for entry in &report {
            assert_eq!(
                entry.outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::NotRegular
                },
                "{}",
                entry.path
            );
        }
        assert_eq!(fs::read(&outside).unwrap(), b"not ours");
        assert_eq!(fs::read(root.join("kept.txt")).unwrap(), b"inside");
        for link in ["dist/hello.txt", "dist/empty.txt"] {
            assert!(fs::symlink_metadata(root.join(link))
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }

    #[test]
    fn a_staging_entry_swapped_for_a_symlink_never_touches_the_outside_file() {
        // Even if the staging entry were replaced by a symlink to an outside
        // file before the manifest, placement works on the handle it wrote:
        // the outside file keeps its content and mode, and nothing is placed.
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        let outside = base.join("id_ed25519");
        fs::write(&outside, b"secret").unwrap();
        set_mode(&outside, 0o600);
        let (_private_dir, private) = private_folder();
        let name = "three-chunks-short-last";
        let mut receiver = receiver(name, &root, &private);
        let mut manifest = None;
        for record in return_vector_records(name) {
            match record {
                StreamRecord::ReturnChunk(chunk) => receiver.chunk(&chunk, &mut |_| Ok(())),
                StreamRecord::ReturnManifest(found) => manifest = Some(found),
                _ => {}
            }
        }
        let staging = private.path().join(staging_name("task-1", 0));
        fs::remove_file(&staging).unwrap();
        link_file(&outside, &staging).unwrap();
        let report = receiver.manifest(&manifest.unwrap(), None, &mut |_| Ok(()));
        assert!(
            matches!(
                &report[0].outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::LocalWrite { .. }
                }
            ),
            "{report:?}"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"secret");
        assert_mode(&outside, 0o600);
        assert!(!root.join("dist/app.bin").exists());
        assert!(fs::symlink_metadata(root.join("dist/app.bin")).is_err());
    }

    // The next tests are about Unix permissions, which Windows doesn't have.
    #[cfg(unix)]
    #[test]
    fn mode_is_set_on_the_placed_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        // An existing file keeps its mode; a new file gets 0644.
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello.txt"), b"old").unwrap();
        fs::set_permissions(
            root.join("dist/hello.txt"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let (_private_dir, private) = private_folder();
        fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let name = "two-files-one-empty";
        let mut receiver = receiver(name, &root, &private);
        let mut report = None;
        for record in return_vector_records(name) {
            match record {
                StreamRecord::ReturnChunk(chunk) => receiver.chunk(&chunk, &mut |_| Ok(())),
                StreamRecord::ReturnManifest(found) => {
                    report = Some(receiver.manifest(&found, None, &mut |_| Ok(())))
                }
                _ => {}
            }
        }
        let report = report.unwrap();
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        let mode =
            |path: &str| fs::metadata(root.join(path)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(fs::read(root.join("dist/hello.txt")).unwrap(), b"hello");
        assert_eq!(mode("dist/hello.txt"), 0o600);
        assert_eq!(mode("dist/empty.txt"), 0o644);
        // The private folder is untouched apart from its staged files leaving.
        assert_eq!(
            fs::metadata(private.path()).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(fs::read_dir(private.path()).unwrap().count(), 0);
    }

    /// Feed a vector to `receiver`, saving what it records.
    fn feed(receiver: &mut ReturnReceiver, name: &str) -> (Vec<ReturnedPath>, StagingRecord) {
        let recorded = std::cell::RefCell::new(StagingRecord::default());
        let mut record = |staging: &StagingRecord| {
            let mut all = recorded.borrow_mut();
            all.files.extend(staging.files.iter().cloned());
            all.dirs.extend(staging.dirs.iter().cloned());
            Ok(())
        };
        let mut report = None;
        for stream_record in return_vector_records(name) {
            match stream_record {
                StreamRecord::ReturnChunk(chunk) => receiver.chunk(&chunk, &mut record),
                StreamRecord::ReturnManifest(found) => {
                    report = Some(receiver.manifest(&found, None, &mut record))
                }
                _ => {}
            }
        }
        (report.unwrap(), recorded.into_inner())
    }

    #[cfg(unix)]
    #[test]
    fn returned_file_modes_follow_manifest_and_umask() {
        const CHILD: &str = "AFT_TEST_RETURN_FILES_UMASK";
        if std::env::var_os(CHILD).is_none() {
            let module = module_path!().split_once("::").unwrap().1;
            let test = format!("{module}::returned_file_modes_follow_manifest_and_umask");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "umask child failed: stdout={stdout} stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // Only the isolated child changes umask, not the parallel test harness.
        unsafe { libc::umask(0o027) };
        check_returned_file_modes();
        with_copy_for_test(check_returned_file_modes);
    }

    #[cfg(unix)]
    fn check_returned_file_modes() {
        use crate::exec_remote::types::{ReturnManifest, ReturnManifestEntry, Uuid};

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (_private_dir, private) = private_folder();
        fs::create_dir(root.join("dist")).unwrap();
        let mode = |path| fs::metadata(root.join(path)).unwrap().permissions().mode() & 0o7777;

        let legacy = "two-files-one-empty";
        let existing = root.join("dist/hello.txt");
        fs::write(&existing, b"old").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o711)).unwrap();
        let (_, recorded) = feed(&mut receiver(legacy, &root, &private), legacy);
        let probe = private.path().join(staging_name("task-1", 2));
        assert!(!recorded.files.contains(&probe));
        assert_eq!(mode("dist/hello.txt"), 0o711);
        assert_eq!(mode("dist/empty.txt"), 0o644);

        let flagged = "two-files-executable-and-non-executable";
        fs::set_permissions(
            root.join("dist/empty.txt"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let (report, recorded) = feed(&mut receiver(flagged, &root, &private), flagged);
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        assert_eq!(mode("dist/tool"), 0o750);
        assert_eq!(mode("dist/empty.txt"), 0o640);
        assert_eq!(
            recorded.files.iter().filter(|path| **path == probe).count(),
            1
        );
        assert_eq!(fs::read_dir(private.path()).unwrap().count(), 0);

        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(".git/hooks", root.join("hooks-alias")).unwrap();
        let paths = [".git/hooks/x", "hooks-alias/y"];
        let mut receiver = ReturnReceiver::new(
            paths.map(str::to_owned).into(),
            1,
            &root,
            &root,
            None,
            private.clone(),
            "task-git",
        )
        .unwrap();
        let empty_sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let manifest = ReturnManifest::new(
            Uuid::parse_str("0192a64a-1234-7000-8000-000000000001").unwrap(),
            1,
            paths
                .map(|path| ReturnManifestEntry::returned(path, 0, empty_sha).with_executable(true))
                .into(),
            0,
            1,
        );
        let report = receiver.manifest(&manifest, None, &mut |_| Ok(()));
        assert!(report
            .iter()
            .all(|entry| entry.outcome == ReturnOutcome::returned(0)));
        assert_eq!(mode(".git/hooks/x"), 0o640);
        assert_eq!(mode(".git/hooks/y"), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_mode_probe_keeps_legacy_permissions_and_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (_private_dir, private) = private_folder();
        let probe = private.path().join(staging_name("task-1", 2));
        fs::write(&probe, b"already exists").unwrap();
        let name = "two-files-executable-and-non-executable";
        let (report, recorded) = feed(&mut receiver(name, &root, &private), name);
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        for path in ["dist/tool", "dist/empty.txt"] {
            let mode = fs::metadata(root.join(path)).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o644, "{path}");
        }
        assert_eq!(
            recorded.files.iter().filter(|path| **path == probe).count(),
            1
        );
        assert_eq!(fs::read(&probe).unwrap(), b"already exists");
    }

    #[test]
    fn a_stop_before_publishing_leaves_the_destination_alone_and_replay_places_it() {
        // AFT stops after writing the temp files and before renaming them.
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello.txt"), b"old").unwrap();
        let (_private_dir, private) = private_folder();
        let name = "two-files-one-empty";
        let mut first = receiver(name, &root, &private);
        let (report, recorded) = with_copy_for_test(|| {
            with_before_publish_for_test(
                |_| Err(std::io::Error::other(STOPPED_FOR_TEST)),
                || feed(&mut first, name),
            )
        });
        assert!(report
            .iter()
            .all(|entry| matches!(entry.outcome, ReturnOutcome::NotReturned { .. })));
        // A crash runs no cleanup.
        std::mem::forget(first);
        assert_eq!(fs::read(root.join("dist/hello.txt")).unwrap(), b"old");
        assert!(!root.join("dist/empty.txt").exists());
        let temps = [
            root.join("dist").join(staging_name("task-1", 0)),
            root.join("dist").join(staging_name("task-1", 1)),
        ];
        for temp in &temps {
            assert!(temp.exists(), "{temp:?}");
            assert!(recorded.files.contains(temp), "{temp:?} was not recorded");
        }
        // The restart removes everything recorded, then the replay places.
        remove_recorded_staging(&recorded, "task-1");
        for temp in &temps {
            assert!(!temp.exists(), "{temp:?}");
        }
        let mut replay = receiver(name, &root, &private);
        let (report, _) = with_copy_for_test(|| feed(&mut replay, name));
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        assert_eq!(fs::read(root.join("dist/hello.txt")).unwrap(), b"hello");
        assert_eq!(files_under(&root), ["dist/empty.txt", "dist/hello.txt"]);
    }

    #[test]
    fn a_temp_swapped_for_a_symlink_before_publishing_is_not_returned() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        let outside = base.join("id_ed25519");
        fs::write(&outside, b"secret").unwrap();
        set_mode(&outside, 0o600);
        let (_private_dir, private) = private_folder();
        let name = "three-chunks-short-last";
        let mut receiver = receiver(name, &root, &private);
        let target = outside.clone();
        let (report, _) = with_copy_for_test(|| {
            with_before_publish_for_test(
                move |temp| {
                    fs::remove_file(temp)?;
                    link_file(&target, temp)
                },
                || feed(&mut receiver, name),
            )
        });
        assert!(
            matches!(
                &report[0].outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::LocalWrite { .. }
                }
            ),
            "{report:?}"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"secret");
        assert_mode(&outside, 0o600);
    }

    #[test]
    fn another_filesystem_replaces_an_existing_file_and_creates_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello.txt"), b"old").unwrap();
        set_mode(&root.join("dist/hello.txt"), 0o640);
        let report = with_copy_for_test(|| receive("two-files-one-empty", &root));
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        assert_eq!(fs::read(root.join("dist/hello.txt")).unwrap(), b"hello");
        // An existing file keeps its mode.
        assert_mode(&root.join("dist/hello.txt"), 0o640);
        assert_mode(&root.join("dist/empty.txt"), 0o644);
        assert_eq!(
            files_under(&root),
            ["dist/empty.txt", "dist/hello.txt"],
            "no temp left"
        );
    }

    #[test]
    fn rename_exdev_on_the_same_device_copies_and_atomically_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let dist = root.join("dist");
        fs::create_dir(&dist).unwrap();
        let target = dist.join("hello.txt");
        fs::write(&target, b"old").unwrap();
        let (_private_dir, private) = private_folder();
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(private.path()).unwrap().dev(),
            fs::metadata(&dist).unwrap().dev()
        );

        let temp_for_hello = dist.join(staging_name("task-1", 0));
        let name = "two-files-one-empty";
        let mut receiver = receiver(name, &root, &private);
        let checked_before_publish = std::rc::Rc::new(std::cell::Cell::new(false));
        let checked = checked_before_publish.clone();
        let (report, recorded) = with_copy_for_test(|| {
            with_before_publish_for_test(
                move |temp| {
                    if temp == temp_for_hello {
                        assert_eq!(fs::read(temp)?, b"hello");
                        assert_eq!(fs::read(&target)?, b"old");
                        checked.set(true);
                    }
                    Ok(())
                },
                || feed(&mut receiver, name),
            )
        });
        assert_eq!(report[0].outcome, ReturnOutcome::returned(5));
        assert_eq!(report[1].outcome, ReturnOutcome::returned(0));
        assert!(checked_before_publish.get());
        assert!(recorded
            .files
            .contains(&dist.join(staging_name("task-1", 0))));
        assert_eq!(fs::read(dist.join("hello.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dist.join("empty.txt")).unwrap(), b"");
        assert_eq!(files_under(&root), ["dist/empty.txt", "dist/hello.txt"]);
        assert_eq!(fs::read_dir(private.path()).unwrap().count(), 0);
    }

    #[test]
    fn another_filesystem_streams_a_large_verified_file() {
        use crate::exec_remote::types::{
            BytePayload, ReturnChunk, ReturnManifest, ReturnManifestEntry, Uuid,
            RETURN_LARGE_MAX_BYTES_CAP,
        };
        use sha2::{Digest, Sha256};
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (_private_dir, private) = private_folder();
        let mut receiver = ReturnReceiver::new(
            vec!["dist/large.bin".into()],
            RETURN_LARGE_MAX_BYTES_CAP,
            &root,
            &root,
            None,
            private,
            "large-copy",
        )
        .unwrap();
        let job: Uuid = "0192a64a-1234-7000-8000-000000000001".parse().unwrap();
        let bytes = vec![42; 64 * 1024];
        let size = 20 * 1024 * 1024;
        let mut expected = Sha256::new();
        for (seq, offset) in (0..size).step_by(bytes.len()).enumerate() {
            expected.update(&bytes);
            receiver.chunk(
                &ReturnChunk::new(
                    job,
                    seq as u64,
                    0,
                    offset as u64,
                    BytePayload(bytes.clone()),
                ),
                &mut |_| Ok(()),
            );
        }
        let expected = format!("{:x}", expected.finalize());
        let manifest = ReturnManifest::new(
            job,
            (size / bytes.len()) as u64,
            vec![ReturnManifestEntry::returned(
                "dist/large.bin",
                size as u64,
                &expected,
            )],
            size as u64,
            RETURN_LARGE_MAX_BYTES_CAP,
        );
        let report = with_copy_for_test(|| receiver.manifest(&manifest, None, &mut |_| Ok(())));
        assert_eq!(report[0].outcome, ReturnOutcome::returned(size as u64));
        assert_eq!(
            super::receiver::COPY_READS_FOR_TEST.with(|reads| reads.get()),
            size / bytes.len()
        );
        let mut installed = fs::File::open(root.join("dist/large.bin")).unwrap();
        let mut digest = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let n = installed.read(&mut buffer).unwrap();
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        assert_eq!(format!("{:x}", digest.finalize()), expected);
        assert_eq!(files_under(&root), ["dist/large.bin"]);
    }

    /// Feed a vector, delivering the chunk at `repeat` twice, the second time
    /// with its bytes changed by `change`.
    fn feed_with_repeat(
        root: &Path,
        name: &str,
        repeat: usize,
        change: impl Fn(&mut Vec<u8>),
    ) -> Vec<ReturnedPath> {
        let (_private_dir, private) = private_folder();
        let mut receiver = receiver(name, root, &private);
        let mut chunks = 0;
        for record in return_vector_records(name) {
            match record {
                StreamRecord::ReturnChunk(chunk) => {
                    receiver.chunk(&chunk, &mut |_| Ok(()));
                    if chunks == repeat {
                        let mut again = chunk.clone();
                        change(&mut again.data.0);
                        receiver.chunk(&again, &mut |_| Ok(()));
                    }
                    chunks += 1;
                }
                StreamRecord::ReturnManifest(manifest) => {
                    return receiver.manifest(&manifest, None, &mut |_| Ok(()))
                }
                _ => {}
            }
        }
        panic!("{name} has no manifest")
    }

    #[test]
    fn an_exact_replay_of_the_last_chunk_is_accepted_once() {
        // A save that fails after a chunk was taken makes the stream deliver
        // that chunk again; the same offset and bytes are not new data.
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for repeat in 0..3 {
            let report = feed_with_repeat(&root, "three-chunks-short-last", repeat, |_| {});
            assert_eq!(
                report[0].outcome,
                ReturnOutcome::returned(10),
                "chunk {repeat} replayed"
            );
            assert_eq!(fs::read(root.join("dist/app.bin")).unwrap(), b"0123456789");
        }
    }

    #[test]
    fn a_replay_with_different_bytes_discards_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let report = feed_with_repeat(&root, "three-chunks-short-last", 1, |bytes| {
            bytes[0] ^= 0xff;
        });
        assert!(
            matches!(
                &report[0].outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::Unverified { .. }
                }
            ),
            "{report:?}"
        );
        assert!(!root.join("dist/app.bin").exists());
    }

    /// A project with `link` a symlink to a folder outside it, and that
    /// outside folder. Both are resolved paths.
    fn project_with_outside_link() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        link_dir(&outside, root.join("link")).unwrap();
        (dir, root, outside)
    }

    /// Return one verified file at `path` through a receiver rooted at
    /// `root`: one chunk and a manifest that reports it returned.
    fn return_one_file(root: &Path, path: &str) -> ReturnedPath {
        use crate::exec_remote::types::*;
        use sha2::Digest;
        let job_id: Uuid = "0192a64a-1234-7000-8000-000000000001".parse().unwrap();
        let data = b"from the server".to_vec();
        let sha = format!("{:x}", sha2::Sha256::digest(&data));
        let (_private_dir, private) = private_folder();
        let mut receiver = ReturnReceiver::new(
            vec![path.to_string()],
            1 << 20,
            root,
            root,
            None,
            private.clone(),
            "task-1",
        )
        .unwrap();
        let chunk = ReturnChunk::new(job_id, 1, 0, 0, BytePayload(data.clone()));
        receiver.chunk(&chunk, &mut |_| Ok(()));
        let manifest = ReturnManifest::new(
            job_id,
            2,
            vec![ReturnManifestEntry::returned(path, data.len() as u64, sha)],
            data.len() as u64,
            RETURN_CHUNKED_MAX_BYTES_CAP,
        );
        let mut report = receiver.manifest(&manifest, None, &mut |_| Ok(()));
        assert_eq!(report.len(), 1);
        report.remove(0)
    }

    fn assert_outside_refused(root: &Path, outside: &Path, path: &str) {
        // The check made before the job is submitted refuses the path.
        assert_eq!(
            resolve_destination(root, &root.join(path)),
            Err(NotReturned::OutsideProject),
            "request-time check for {path}"
        );
        // So does placing a verified file there.
        let entry = return_one_file(root, path);
        assert_eq!(
            entry.outcome,
            ReturnOutcome::NotReturned {
                reason: NotReturned::OutsideProject
            },
            "placement of {path}"
        );
        assert_eq!(
            fs::read_dir(outside).unwrap().count(),
            0,
            "nothing was written outside the project for {path}"
        );
    }

    #[test]
    fn a_symlinked_folder_pointing_outside_the_project_is_refused() {
        let (_dir, root, outside) = project_with_outside_link();
        assert_outside_refused(&root, &outside, "link/out.txt");
    }

    #[test]
    fn missing_folders_below_a_symlink_pointing_outside_are_refused() {
        let (_dir, root, outside) = project_with_outside_link();
        assert_outside_refused(&root, &outside, "link/new/deep.txt");
        assert!(
            !outside.join("new").exists(),
            "no folder was created outside"
        );
    }

    #[test]
    fn a_parent_swapped_for_a_symlink_before_placement_is_refused() {
        // The parent is a real folder in the project when it is resolved, and
        // becomes a symlink to a folder outside before the destination folder
        // is opened.
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::create_dir(&outside).unwrap();
        let (dist, target) = (root.join("dist"), outside.clone());
        let entry = with_before_destination_walk_for_test(
            move || {
                fs::remove_dir(&dist).unwrap();
                link_dir(&target, &dist).unwrap();
            },
            || return_one_file(&root, "dist/out.txt"),
        );
        assert_eq!(
            entry.outcome,
            ReturnOutcome::NotReturned {
                reason: NotReturned::OutsideProject
            }
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn a_job_without_a_manifest_returns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let name = "failed-missing";
        let (_private_dir, private) = private_folder();
        let mut receiver = receiver(name, &root, &private);
        for record in return_vector_records(name) {
            if let StreamRecord::ReturnChunk(chunk) = record {
                receiver.chunk(&chunk, &mut |_| Ok(()));
            }
        }
        let report = receiver.without_manifest();
        assert!(report.iter().all(|entry| entry.outcome
            == ReturnOutcome::NotReturned {
                reason: NotReturned::NoReport
            }));
        assert_eq!(files_under(&root), Vec::<String>::new());
    }

    #[test]
    fn staging_file_is_private_and_recorded_before_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let name = "three-chunks-short-last";
        let (_private_dir, private) = private_folder();
        let mut receiver = receiver(name, &root, &private);
        let recorded = std::cell::RefCell::new(Vec::new());
        let mut record = |staging: &StagingRecord| {
            for file in &staging.files {
                assert!(
                    !file.exists(),
                    "{file:?} was created before it was recorded"
                );
            }
            for dir in &staging.dirs {
                assert!(!dir.exists(), "{dir:?} was created before it was recorded");
            }
            recorded.borrow_mut().push(staging.clone());
            Ok(())
        };
        let mut manifest = None;
        for stream_record in return_vector_records(name) {
            match stream_record {
                StreamRecord::ReturnChunk(chunk) => receiver.chunk(&chunk, &mut record),
                StreamRecord::ReturnManifest(found) => manifest = Some(found),
                _ => {}
            }
        }
        let staging = private.path().join(staging_name("task-1", 0));
        assert_eq!(
            *recorded.borrow(),
            [StagingRecord {
                files: vec![staging.clone()],
                dirs: Vec::new(),
            }],
            "one staging file, in the private folder"
        );
        assert_eq!(fs::read(&staging).unwrap(), b"0123456789");
        assert_eq!(
            files_under(&root),
            Vec::<String>::new(),
            "nothing in the project yet"
        );
        let report = receiver.manifest(&manifest.unwrap(), None, &mut record);
        assert_eq!(report[0].outcome, ReturnOutcome::returned(10));
        let recorded = recorded.borrow();
        let dirs: Vec<_> = recorded.iter().flat_map(|entry| &entry.dirs).collect();
        assert_eq!(dirs, [&root.join("dist")]);
        assert_eq!(files_under(&root), ["dist/app.bin"]);
        assert!(!staging.exists());
    }

    #[test]
    fn a_failed_path_leaves_no_directory_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let report = receive("refuse-digest-mismatch", &root);
        assert!(matches!(
            report[0].outcome,
            ReturnOutcome::NotReturned { .. }
        ));
        assert!(
            !root.join("dist").exists(),
            "the staging directory is removed"
        );
    }

    #[test]
    fn recorded_staging_is_removed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let created = root.join("out/deep");
        fs::create_dir_all(&created).unwrap();
        let staged = created.join(".aft-return-task-1-0.part");
        fs::write(&staged, b"partial").unwrap();
        let kept_dir = root.join("kept");
        fs::create_dir(&kept_dir).unwrap();
        let not_ours = kept_dir.join("notes.txt");
        fs::write(&not_ours, b"user file").unwrap();
        let record = StagingRecord {
            files: vec![staged.clone(), not_ours.clone()],
            dirs: vec![root.join("out"), created.clone(), kept_dir.clone()],
        };
        remove_recorded_staging(&record, "task-1");
        assert!(!staged.exists());
        assert!(
            !root.join("out").exists(),
            "emptied directories are removed"
        );
        assert_eq!(fs::read(&not_ours).unwrap(), b"user file");
        assert!(kept_dir.exists(), "a directory with other files stays");
    }
}

/// A returned-file receiver driven by the real stream consumer, the way the
/// remote task feeds it, so tests see which manifest version reaches it.
mod through_the_stream {
    use super::super::*;
    use crate::bash_background::persistence::PinnedDir;
    use crate::exec_remote::types::*;
    use crate::exec_remote::{OutputSink, StreamConsumer, Verdict};
    use sha2::Digest;
    use std::fs;
    use std::sync::Arc;

    const DATA: &[u8] = b"0123456789";
    const PATH: &str = "dist/app.bin";

    fn job_id() -> Uuid {
        "0192a64a-1234-7000-8000-000000000001".parse().unwrap()
    }

    struct ReceiverSink {
        receiver: ReturnReceiver,
        reports: Vec<Vec<ReturnedPath>>,
        manifests_delivered: usize,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        lost: Vec<u64>,
        verdicts: Vec<Verdict>,
    }

    impl OutputSink for ReceiverSink {
        fn accepted(&mut self, _: &Accepted) -> std::io::Result<()> {
            Ok(())
        }
        fn output(&mut self, _: u64, stream: OutputStream, bytes: &[u8]) -> std::io::Result<()> {
            match stream {
                OutputStream::Stdout => self.stdout.extend_from_slice(bytes),
                OutputStream::Stderr => self.stderr.extend_from_slice(bytes),
                _ => panic!("unexpected output stream"),
            }
            Ok(())
        }
        fn truncated(&mut self, before_seq: u64) -> std::io::Result<()> {
            self.lost.push(before_seq);
            Ok(())
        }
        fn return_gap(&mut self, from_seq: u64, before_seq: u64) -> std::io::Result<()> {
            self.receiver.missing_records(from_seq, before_seq);
            Ok(())
        }
        fn unknown_output(&mut self, _: u64, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn return_chunk(&mut self, chunk: &ReturnChunk) -> std::io::Result<()> {
            self.receiver.chunk(chunk, &mut |_| Ok(()));
            Ok(())
        }
        fn return_manifest(
            &mut self,
            manifest: &ReturnManifest,
            expired_replay: Option<u64>,
        ) -> std::io::Result<()> {
            self.manifests_delivered += 1;
            let report = self
                .receiver
                .manifest(manifest, expired_replay, &mut |_| Ok(()));
            self.reports.push(report);
            Ok(())
        }
        fn terminal(&mut self, _: &TerminalRecord, verdict: &Verdict) -> std::io::Result<()> {
            self.verdicts.push(verdict.clone());
            Ok(())
        }
    }

    fn output(seq: u64) -> StreamRecord {
        StreamRecord::Output(Output::new(
            seq,
            OutputStream::Stdout,
            BytePayload(b"a".to_vec()),
        ))
    }

    /// Bytes `from..to` of the file, as the chunk at `seq`.
    fn chunk(seq: u64, from: usize, to: usize) -> StreamRecord {
        StreamRecord::ReturnChunk(ReturnChunk::new(
            job_id(),
            seq,
            0,
            from as u64,
            BytePayload(DATA[from..to].to_vec()),
        ))
    }

    /// The manifest at `seq`, reporting the file returned.
    fn retained(seq: u64) -> StreamRecord {
        let sha = format!("{:x}", sha2::Sha256::digest(DATA));
        StreamRecord::ReturnManifest(ReturnManifest::new(
            job_id(),
            seq,
            vec![ReturnManifestEntry::returned(PATH, DATA.len() as u64, sha)],
            DATA.len() as u64,
            RETURN_CHUNKED_MAX_BYTES_CAP,
        ))
    }

    /// The same manifest after the runner stopped keeping the file.
    fn expired(seq: u64) -> StreamRecord {
        let mut entry = ReturnManifestEntry::failed(PATH, ReturnPathsFailureCause::Expired)
            .with_size(DATA.len() as u64);
        entry.chunks = Some(1);
        StreamRecord::ReturnManifest(ReturnManifest::new(
            job_id(),
            seq,
            vec![entry],
            0,
            RETURN_CHUNKED_MAX_BYTES_CAP,
        ))
    }

    fn terminal() -> StreamRecord {
        StreamRecord::Terminal(TerminalRecord::new(
            job_id(),
            Outcome::Exit { code: 0 },
            1,
            0,
            0,
        ))
    }

    /// Captured replay shape: 816 output records, a nine-chunk hole, 47
    /// surviving chunks, a counted manifest at 873 and exit 1. Payloads and
    /// paths are synthetic; sizes, chunk boundaries and sequence numbers are
    /// retained so the return exceeds the consumer's pending-byte budget.
    fn runon_gap_shape() -> (Vec<serde_json::Value>, String, String) {
        use base64::Engine;
        use serde_json::json;
        let mut records =
            vec![json!({"type":"started", "seq":0, "queue_wait_ms":0, "started_at_ms":0})];
        let mut stdout = Vec::new();
        for seq in 1..=816 {
            let bytes = format!("output {seq}\n").into_bytes();
            stdout.extend_from_slice(&bytes);
            records.push(
                serde_json::to_value(StreamRecord::Output(Output::new(
                    seq,
                    OutputStream::Stdout,
                    BytePayload(bytes),
                )))
                .unwrap(),
            );
        }
        let sizes = [
            8155, 19236, 2636, 6426, 5731178, 6355274, 439049, 39, 5738391, 6355274, 440452, 39,
        ];
        let names = [
            "summary.json",
            "added-edges.jsonl.gz",
            "changed-records.jsonl.gz",
            "field-changes.jsonl.gz",
            "reference-edges.jsonl.gz",
            "reference-sites.jsonl.gz",
            "reference-records.jsonl.gz",
            "reference-probe.log",
            "candidate-edges.jsonl.gz",
            "candidate-sites.jsonl.gz",
            "candidate-records.jsonl.gz",
            "candidate-probe.log",
        ];
        let mut files = vec![json!({"path":"result.json", "cause":"missing", "chunks":0})];
        let mut seq = 817;
        for (index, (size, name)) in sizes.into_iter().zip(names).enumerate() {
            let data = vec![index as u8; size];
            let chunks = data.chunks(RETURN_CHUNK_MAX_BYTES);
            let count = chunks.len();
            for (number, chunk) in chunks.enumerate() {
                if seq >= 826 {
                    records.push(json!({"type":"return_chunk", "job_id":job_id(), "seq":seq, "path_index":index + 1, "offset":number * RETURN_CHUNK_MAX_BYTES, "data":base64::engine::general_purpose::STANDARD.encode(chunk)}));
                }
                seq += 1;
            }
            files.push(json!({"path":format!("aft-{name}"), "size":size, "chunks":count, "sha256":format!("{:x}", sha2::Sha256::digest(&data))}));
        }
        for prefix in ["thalamus", "ripgrep"] {
            files.push(
                json!({"path":format!("{prefix}-summary.json"), "cause":"missing", "chunks":0}),
            );
            for name in &names[1..] {
                files.push(
                    json!({"path":format!("{prefix}-{name}"), "cause":"missing", "chunks":0}),
                );
            }
        }
        assert_eq!(seq, 873);
        records.push(json!({"type":"return_manifest", "job_id":job_id(), "seq":873, "files":files, "total_bytes":25096149, "cap_bytes":134217728}));
        records.push(json!({"type":"terminal", "job_id":job_id(), "outcome":{"type":"exit", "code":1}, "wall_ms":1747003, "queue_wait_ms":1, "bundle_bytes":229075974}));
        (
            records,
            format!("{:x}", sha2::Sha256::digest(&stdout)),
            format!("{:x}", sha2::Sha256::digest([])),
        )
    }

    #[test]
    fn runon_replay_missing_return_chunks_preserves_exit_and_output() {
        // AFT_TEST_RUNON_GAP_REPLAY supplies captured records and independent
        // output hashes in place of the synthetic fixture, without committing
        // the large private payloads.
        let (records, stdout_sha, stderr_sha) =
            if let Some(path) = std::env::var_os("AFT_TEST_RUNON_GAP_REPLAY") {
                let input: serde_json::Value =
                    serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                (
                    input["records"].as_array().unwrap().clone(),
                    input["stdout_sha256"].as_str().unwrap().to_string(),
                    input["stderr_sha256"].as_str().unwrap().to_string(),
                )
            } else {
                runon_gap_shape()
            };
        let manifest = records
            .iter()
            .find(|r| r["type"] == "return_manifest")
            .unwrap();
        let paths: Vec<String> = manifest["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap().to_string())
            .collect();
        let job_id: Uuid = serde_json::from_value(manifest["job_id"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let private = base.join("private");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&private).unwrap();
        let mut sink = ReceiverSink {
            receiver: ReturnReceiver::new(
                paths.clone(),
                134217728,
                &root,
                &root,
                None,
                Arc::new(PinnedDir::open(&private).unwrap()),
                "replay-gap",
            )
            .unwrap(),
            reports: Vec::new(),
            manifests_delivered: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            lost: Vec::new(),
            verdicts: Vec::new(),
        };
        let mut consumer = StreamConsumer::new();
        consumer
            .consume(StreamRecord::Accepted(Accepted::new(job_id, 1)), &mut sink)
            .unwrap();
        for attempt in 0..=3 {
            let from_seq = consumer
                .resume_point()
                .unwrap()
                .attach_request()
                .unwrap()
                .from_seq;
            assert_eq!(from_seq, if attempt == 0 { 0 } else { 817 });
            for record in &records {
                if record["seq"].as_u64().is_some_and(|seq| seq < from_seq) {
                    continue;
                }
                let result =
                    consumer.consume_bytes(&serde_json::to_vec(record).unwrap(), &mut sink);
                if record["type"] == "terminal" && attempt < 3 {
                    assert!(
                        matches!(
                            result,
                            Err(crate::exec_remote::Error::RecoveryRequired { .. })
                        ),
                        "{result:?}"
                    );
                } else {
                    result.expect("a return-chunk hole must not disconnect before terminal proof");
                }
            }
            if attempt < 3 {
                let point = consumer.resume_point().unwrap();
                assert_eq!(point.gap_recovery.as_ref().unwrap().reattaches, attempt);
                assert!(sink.reports.is_empty());
                consumer = StreamConsumer::resume(point);
            }
        }
        assert_eq!(consumer.finish().unwrap(), Verdict::Exited { code: 1 });
        assert_eq!(sink.verdicts, [Verdict::Exited { code: 1 }]);
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&sink.stdout)),
            stdout_sha
        );
        assert_eq!(
            format!("{:x}", sha2::Sha256::digest(&sink.stderr)),
            stderr_sha
        );
        assert!(
            sink.lost.is_empty(),
            "the manifest counts prove all missing seqs were chunks"
        );
        assert_eq!(sink.manifests_delivered, 1);
        assert_eq!(sink.reports[0].len(), paths.len());
        for (report, path) in sink.reports[0].iter().zip(&paths) {
            assert_eq!(&report.path, path);
            assert_eq!(
                report.outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::ReplayGap {
                        from_seq: 817,
                        before_seq: 826
                    }
                }
            );
        }
        let report = render_report(&sink.reports[0]);
        assert_eq!(
            report
                .matches("the build server's replay was missing returned-file records seq 817-825")
                .count(),
            paths.len()
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
    }

    /// Deliver `first` on a new stream, which must stop for gap recovery,
    /// then `replay` on the resumed stream, which must complete.
    fn first_then_replay(
        first: Vec<StreamRecord>,
        replay: Vec<StreamRecord>,
    ) -> (ReceiverSink, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let root = base.join("project");
        let private = base.join("private");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&private).unwrap();
        let receiver = ReturnReceiver::new(
            vec![PATH.to_string()],
            1 << 20,
            &root,
            &root,
            None,
            Arc::new(PinnedDir::open(&private).unwrap()),
            "task-1",
        )
        .unwrap();
        let mut sink = ReceiverSink {
            receiver,
            reports: Vec::new(),
            manifests_delivered: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            lost: Vec::new(),
            verdicts: Vec::new(),
        };
        let mut consumer = StreamConsumer::new();
        let accepted = StreamRecord::Accepted(Accepted::new(job_id(), 1));
        let mut stopped = None;
        for record in std::iter::once(accepted).chain(first) {
            let bytes = serde_json::to_vec(&record).unwrap();
            if let Err(error) = consumer.consume_bytes(&bytes, &mut sink) {
                stopped = Some(error);
                break;
            }
        }
        let Some(crate::exec_remote::Error::RecoveryRequired { resume, .. }) = stopped else {
            panic!("the first stream must stop for gap recovery: {stopped:?}");
        };
        let mut consumer = StreamConsumer::resume(resume.unwrap());
        for record in replay {
            let bytes = serde_json::to_vec(&record).unwrap();
            consumer.consume_bytes(&bytes, &mut sink).unwrap();
        }
        consumer.finish().unwrap();
        (sink, dir, root)
    }

    const EXPIRED_TEXT: &str =
        "dist/app.bin: not returned (the server no longer keeps this job's files)";

    #[test]
    fn expired_replay_accepts_only_exact_counts_and_keeps_expired_reasons() {
        for count in [Some(1), Some(2), None] {
            let dir = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(dir.path()).unwrap();
            let root = base.join("project");
            let private = base.join("private");
            fs::create_dir(&root).unwrap();
            fs::create_dir(&private).unwrap();
            let mut sink = ReceiverSink {
                receiver: ReturnReceiver::new(
                    vec![PATH.to_string()],
                    1 << 20,
                    &root,
                    &root,
                    None,
                    Arc::new(PinnedDir::open(&private).unwrap()),
                    "expired-replay",
                )
                .unwrap(),
                reports: Vec::new(),
                manifests_delivered: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
                lost: Vec::new(),
                verdicts: Vec::new(),
            };
            let mut consumer = StreamConsumer::new();
            consumer
                .consume(
                    StreamRecord::Accepted(Accepted::new(job_id(), 1)),
                    &mut sink,
                )
                .unwrap();
            consumer.consume(output(0), &mut sink).unwrap();
            let StreamRecord::ReturnManifest(mut manifest) = expired(2) else {
                unreachable!()
            };
            manifest.files[0].chunks = count;
            let terminal = StreamRecord::Terminal(TerminalRecord::new(
                job_id(),
                Outcome::Exit { code: 1 },
                1,
                0,
                0,
            ));
            let attempts = if count == Some(1) { 0 } else { 3 };
            for attempt in 0..=attempts {
                consumer
                    .consume(StreamRecord::ReturnManifest(manifest.clone()), &mut sink)
                    .unwrap();
                let result = consumer.consume(terminal.clone(), &mut sink);
                if attempt < attempts {
                    assert!(matches!(
                        result,
                        Err(crate::exec_remote::Error::RecoveryRequired { .. })
                    ));
                    assert!(sink.reports.is_empty());
                    let point = consumer.resume_point().unwrap();
                    assert_eq!(point.attach_request().unwrap().from_seq, 1);
                    consumer = StreamConsumer::resume(point);
                } else {
                    result.unwrap();
                }
            }
            assert_eq!(consumer.finish().unwrap(), Verdict::Exited { code: 1 });
            assert_eq!(sink.stdout, b"a");
            assert_eq!(sink.lost, if attempts == 0 { Vec::new() } else { vec![2] });
            assert_eq!(sink.manifests_delivered, 1);
            assert_eq!(
                sink.reports[0][0].outcome,
                ReturnOutcome::NotReturned {
                    reason: NotReturned::Runner {
                        cause: "expired".into()
                    }
                }
            );
            assert!(render_report(&sink.reports[0]).contains(EXPIRED_TEXT));
            assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
            assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
        }
    }

    #[test]
    fn an_expired_replay_replaces_a_buffered_retained_manifest_at_the_same_seq() {
        // The file's one chunk at seq 1 was lost, so the retained manifest at
        // seq 2 is buffered for gap recovery. By the reconnect the runner no
        // longer keeps the file and replays that manifest as expired.
        let (sink, _dir, root) = first_then_replay(
            vec![output(0), retained(2), terminal()],
            vec![output(0), expired(2), terminal()],
        );
        assert_eq!(sink.manifests_delivered, 1);
        let report = render_report(&sink.reports[0]);
        assert!(report.contains(EXPIRED_TEXT), "{report}");
        assert!(!report.contains("failed verification"), "{report}");
        assert!(!root.join(PATH).exists());
    }

    #[test]
    fn a_retained_replay_never_overwrites_a_buffered_expired_manifest() {
        // An expired manifest at seq 3 after a two-seq gap, which its one
        // advertised chunk cannot account for, is buffered for gap recovery.
        // The replay sends a retained manifest at seq 3 while that expired
        // one is still buffered, then fills seqs 1 and 2; the retained one
        // must not replace it.
        let (sink, _dir, root) = first_then_replay(
            vec![output(0), expired(3), terminal()],
            vec![
                output(0),
                retained(3),
                chunk(1, 0, 5),
                chunk(2, 5, 10),
                terminal(),
            ],
        );
        assert_eq!(sink.manifests_delivered, 1);
        let report = render_report(&sink.reports[0]);
        assert!(report.contains(EXPIRED_TEXT), "{report}");
        assert!(!root.join(PATH).exists());
    }

    #[test]
    fn an_identical_retained_manifest_replay_is_delivered_once() {
        // Buffered retained manifest, then the same manifest again with the
        // lost chunk: delivered once, and the file placed.
        let (sink, _dir, root) = first_then_replay(
            vec![output(0), retained(2), terminal()],
            vec![output(0), chunk(1, 0, 10), retained(2), terminal()],
        );
        assert_eq!(sink.manifests_delivered, 1);
        assert_eq!(sink.reports[0][0].outcome, ReturnOutcome::returned(10));
        assert_eq!(fs::read(root.join(PATH)).unwrap(), DATA);
    }

    #[test]
    fn an_identical_expired_manifest_replay_is_delivered_once() {
        // Buffered expired manifest behind a gap it cannot account for, then
        // the same expired manifest again once the gap is filled with output.
        let (sink, _dir, _root) = first_then_replay(
            vec![output(0), expired(3), terminal()],
            vec![output(0), output(1), output(2), expired(3), terminal()],
        );
        assert_eq!(sink.manifests_delivered, 1);
        let report = render_report(&sink.reports[0]);
        assert!(report.contains(EXPIRED_TEXT), "{report}");
    }
}
