use super::{wire_tests::READ_DISPATCH_FAILURE_CASES, *};

fn args(raw: &[&str]) -> Vec<OsString> {
    raw.iter().map(OsString::from).collect()
}
fn manifest() -> Manifest {
    let manifest: Manifest =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-manifest.json")).unwrap();
    manifest.validate().unwrap();
    manifest
}
fn planned(raw: &[&str]) -> Plan {
    plan(&args(raw), "cortexkit/aft").unwrap()
}

struct TestJqPathGuard {
    original_path: Option<OsString>,
    #[cfg(windows)]
    original_pathext: Option<OsString>,
}

impl TestJqPathGuard {
    fn prepend(directory: &std::path::Path) -> Self {
        let original_path = std::env::var_os("PATH");
        let mut paths = vec![directory.to_path_buf()];
        if let Some(path) = &original_path {
            paths.extend(std::env::split_paths(path));
        }
        std::env::set_var("PATH", std::env::join_paths(paths).unwrap());

        #[cfg(windows)]
        let original_pathext = {
            let original = std::env::var_os("PATHEXT");
            std::env::set_var("PATHEXT", ".COM;.EXE;.BAT;.CMD");
            original
        };

        Self {
            original_path,
            #[cfg(windows)]
            original_pathext,
        }
    }
}

impl Drop for TestJqPathGuard {
    fn drop(&mut self) {
        match &self.original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        #[cfg(windows)]
        match &self.original_pathext {
            Some(pathext) => std::env::set_var("PATHEXT", pathext),
            None => std::env::remove_var("PATHEXT"),
        }
    }
}

fn write_jq_fixture(directory: &std::path::Path) {
    #[cfg(windows)]
    {
        // Model text-mode jq output and an older jq that lacks the binary flag.
        // The child has no PATH; locate the stdin drain through SystemRoot.
        std::fs::write(directory.join("output.bin"), b"A\r\r\nB\r\n").unwrap();
        std::fs::write(
            directory.join("jq.cmd"),
            "@echo off\r\nif \"%~1\"==\"--binary\" exit /b 2\r\n\"%SystemRoot%\\System32\\more.com\" >nul\r\ntype \"%~dp0\\output.bin\"\r\n",
        )
        .unwrap();
    }

    #[cfg(unix)]
    {
        let jq = directory.join("jq");
        crate::executable_cache::write_executable(
            &jq,
            b"#!/bin/sh\ncat >/dev/null\nprintf 'A\\r\\nB\\n'\n",
        )
        .unwrap();
    }
}

fn reply(value: Value) -> ReadReply {
    ReadReply::Get(GetReply {
        status: 200,
        body: value,
        next_page: None,
    })
}

#[cfg(unix)]
#[test]
fn v20_worker_diff_reader_closing_after_first_line_is_quiet() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    struct FirstLineWriter {
        stream: UnixStream,
        closed: std::sync::mpsc::Receiver<()>,
        writes: usize,
    }
    impl Write for FirstLineWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            if self.writes == 1 {
                let end = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
                self.stream.write_all(&bytes[..end])?;
                self.closed.recv_timeout(Duration::from_secs(30)).unwrap();
                Ok(end)
            } else {
                self.stream.write(bytes)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    let (writer, reader) = UnixStream::pair().unwrap();
    let (closed, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        drop(reader);
        closed.send(()).unwrap();
        line
    });
    let mut output = FirstLineWriter {
        stream: writer,
        closed: receive,
        writes: 0,
    };
    let result = render::run(
        &planned(&["pr", "diff", "285"]),
        &mut |_| {
            Ok(reply(json!(
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n"
            )))
        },
        &mut output,
    );
    assert_eq!(reader.join().unwrap(), "diff --git a/file b/file\n");
    assert_eq!(output.writes, 2, "stop at the first failed write");
    assert!(
        matches!(result, Ok(0)),
        "closed reader must be quiet: {result:?}"
    );
}

#[test]
fn v20_worker_diff_real_output_errors_are_reported() {
    struct FullDisk;
    impl Write for FullDisk {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let error = render::run(
        &planned(&["pr", "diff", "285"]),
        &mut |_| Ok(reply(json!("diff\n"))),
        &mut FullDisk,
    )
    .unwrap_err();
    assert_eq!(error.status(), 1);
    assert_eq!(error.message("bot"), "disk full");
}

#[test]
fn v20_worker_read_oversize_names_size_and_cap() {
    let wire = executor::wire_request(
        "cortexkit/aft",
        &ReadRequest::Get {
            path: "/repos/cortexkit/aft/pulls/434".into(),
            accept: Some("diff".into()),
        },
    )
    .unwrap();
    let error = executor::decode_reply(
        &wire,
        &json!({"isError":false,"result":{
            "status":200,"body":"x".repeat(3_145_728 + 1),"next_page":null
        }}),
    )
    .unwrap_err();
    assert_eq!(error.status(), 86);
    assert_eq!(
        error.message("bot"),
        "governed read response is 3145729 bytes; cap is 3145728 bytes (3 MiB); narrow the request"
    );
}
fn log_reply(body: &[u8], offset: u64, total_bytes: u64) -> ReadReply {
    ReadReply::JobLog(LogReply {
        body: String::from_utf8(body.to_vec()).unwrap(),
        offset,
        length: body.len() as u64,
        total_bytes,
    })
}
fn search_reply(items: Vec<Value>) -> ReadReply {
    ReadReply::Search(read_contract::SearchReply {
        total_count: items.len() as u64,
        incomplete_results: false,
        items,
        next_page: None,
    })
}

fn run_json(raw: &[&str], responses: Vec<Value>) -> (Value, Vec<ReadRequest>, i32) {
    let plan = planned(raw);
    let mut responses = responses.into_iter();
    let mut calls = Vec::new();
    let mut output = Vec::new();
    let status = render::run(
        &plan,
        &mut |request| {
            calls.push(request.clone());
            let value = responses.next().expect("unexpected request");
            let result = match request {
                ReadRequest::Search { .. } => json!({"total_count":value["items"].as_array().unwrap().len(),"incomplete_results":false,"items":value["items"],"next_page":null}),
                _ => json!({"status":200,"body":value,"next_page":null}),
            };
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(&wire, &json!({"result":result,"isError":false}))
        },
        &mut output,
    )
    .unwrap();
    assert!(responses.next().is_none());
    (serde_json::from_slice(&output).unwrap(), calls, status)
}

#[test]
fn v20_worker_reads_admit_the_reviewed_verbs() {
    let reviewed = [
        "api",
        "run list",
        "run view",
        "pr list",
        "pr view",
        "pr diff",
        "pr files",
        "pr checks",
        "issue list",
        "issue view",
        "issue comments",
        "workflow list",
        "workflow view",
        "release list",
        "release view",
        "repo view",
        "search code",
        "search issues",
    ];
    assert_eq!(TUPLES.len(), reviewed.len());
    assert_eq!(
        TUPLES
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        reviewed
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
    );
    for command in reviewed {
        let mut raw: Vec<_> = command.split_whitespace().collect();
        match command {
            "api" => raw.push("repos/cortexkit/aft/issues"),
            "run view" | "pr view" | "pr diff" | "pr files" | "pr checks" | "issue view"
            | "issue comments" => raw.push("42"),
            "workflow view" => raw.push("ci.yml"),
            "search code" | "search issues" => raw.push("needle"),
            _ => {}
        }
        assert!(plan(&args(&raw), "cortexkit/aft").is_ok(), "{raw:?}");
    }
}

#[test]
fn v20_get_only_guard_refuses_implicit_and_explicit_writes() {
    for suffix in [
        vec!["-f", "title=x"],
        vec!["-F", "title=x"],
        vec!["--field=title=x"],
        vec!["--raw-field", "title=x"],
        vec!["-X", "POST"],
        vec!["-XPUT"],
        vec!["--method=PATCH"],
        vec!["-X", "DELETE"],
        vec!["-X", "HEAD"],
    ] {
        let mut raw = vec!["api"];
        raw.extend(suffix);
        raw.push("repos/cortexkit/aft/issues");
        let error = plan(&args(&raw), "cortexkit/aft").unwrap_err();
        assert!(error.contains("GET only"), "{raw:?}: {error}");
    }
    let plan = planned(&[
        "api",
        "-X",
        "GET",
        "-f",
        "title=x",
        "repos/cortexkit/aft/issues",
    ]);
    assert_eq!(
        plan.api,
        Some(ReadRequest::Get {
            path: "/repos/cortexkit/aft/issues?title=x".into(),
            accept: None
        })
    );
}

#[test]
fn v20_bound_repo_guard_refuses_other_repositories_hosts_and_graphql() {
    for endpoint in [
        "repos/cortexkit/other/issues",
        "/repos/elsewhere/aft/issues",
        "/repos/cortexkit/aft2/issues",
        "https://api.github.com/repos/cortexkit/aft/issues",
        "https://evil.example/repos/cortexkit/aft/issues",
        "//api.github.com/repos/cortexkit/aft/issues",
        "user",
        "/orgs/cortexkit/repos",
        "graphql",
        "/graphql",
        "/repos/cortexkit/aft/../other/issues",
        "/repos/cortexkit/aft/%2e%2e/other",
        "/repos/cortexkit/aft/issues#fragment",
        "/repos/cortexkit/aft/issues\\other",
    ] {
        assert!(
            plan(&args(&["api", endpoint]), "cortexkit/aft").is_err(),
            "{endpoint}"
        );
    }
    for endpoint in [
        "repos/cortexkit/aft/issues",
        "/repos/cortexkit/aft/pulls/42",
        "/repos/cortexkit/aft/actions/runs?per_page=5",
    ] {
        assert!(
            plan(&args(&["api", endpoint]), "cortexkit/aft").is_ok(),
            "{endpoint}"
        );
    }
}

#[test]
fn v20_input_and_unsafe_headers_are_always_refused() {
    for suffix in [
        vec!["--input", "payload.json"],
        vec!["--input=-"],
        vec!["-XGET", "--input=x"],
        vec!["--hostname", "github.example"],
        vec!["--hostname", "evil.example", "--hostname", "api.github.com"],
        vec!["-H", "Authorization: token fake"],
        vec!["-H", "Accept: application/vnd.github.raw"],
        vec!["-H", "Accept: diff"],
        vec!["-XGET", "-F", "file=@secret"],
    ] {
        let mut raw = vec!["api", "repos/cortexkit/aft/issues"];
        raw.extend(suffix);
        assert!(plan(&args(&raw), "cortexkit/aft").is_err(), "{raw:?}");
    }
}

#[test]
fn v20_diff_accept_is_limited_to_pulls_and_compare() {
    for path in [
        "repos/cortexkit/aft/pulls/42",
        "/repos/cortexkit/aft/compare/main...topic",
    ] {
        for format in ["diff", "patch"] {
            let header = format!("Accept: application/vnd.github.{format}");
            assert!(
                matches!(planned(&["api", path, "-H", &header]).api, Some(ReadRequest::Get { accept: Some(found), .. }) if found == format)
            );
        }
    }
    for path in [
        "repos/cortexkit/aft/pulls",
        "repos/cortexkit/aft/pulls/42/files",
        "repos/cortexkit/aft/compare",
        "repos/cortexkit/aft/issues/42",
    ] {
        assert!(plan(
            &args(&["api", path, "-H", "Accept: patch"]),
            "cortexkit/aft"
        )
        .is_err());
    }
}

#[test]
fn v20_unqualified_search_uses_named_actions_without_adding_repo_in_the_shim() {
    for (verb, action) in [
        ("code", "github.search.code"),
        ("issues", "github.search.issues"),
    ] {
        let (value, calls, _) = run_json(
            &["search", verb, "needle", "--json", "url", "--limit", "1"],
            vec![json!({"items":[{"html_url":"https://github.com/cortexkit/aft/issues/42"}]})],
        );
        assert_eq!(
            value,
            json!([{"url":"https://github.com/cortexkit/aft/issues/42"}])
        );
        let ReadRequest::Search {
            action: found,
            query,
            ..
        } = &calls[0]
        else {
            panic!("not a named search");
        };
        assert_eq!(found, action);
        assert!(!query.contains("repo:"));
    }
    for query in [
        "needle repo:elsewhere/repo",
        "repo:cortexkit/aft needle",
        "needle OR org:other",
        "needle user:other",
        "(REPO:other/repo)",
        "\"repo:other/repo\"",
        "-repo:other/repo",
    ] {
        assert!(
            plan(&args(&["search", "code", query]), "cortexkit/aft").is_err(),
            "{query}"
        );
    }
}

#[test]
fn a_job_log_may_be_asked_for_with_the_escape_sequence_flag() {
    let args: Vec<OsString> = [
        "api",
        "--allow-escape-sequences",
        "repos/cortexkit/aft/actions/jobs/42/logs",
    ]
    .map(Into::into)
    .into();
    assert!(api_read_candidate(&args));
    assert_eq!(
        plan(&args, "cortexkit/aft").unwrap().api,
        planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]).api
    );
}

#[test]
fn v20_three_megabyte_job_log_pages_into_one_byte_exact_stream() {
    let mut log = Vec::with_capacity(3 * read_contract::MAX_JOB_LOG_BYTES as usize);
    for index in 0..3 * read_contract::MAX_JOB_LOG_BYTES as usize {
        log.push(b'a' + (index % 26) as u8);
    }
    let window = render::LOG_WINDOW_BYTES;
    let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
    let mut ranges = Vec::new();
    let mut output = Vec::new();
    let status = render::run(
        &plan,
        &mut |request| {
            let ReadRequest::JobLog {
                job_id,
                range: Some(range),
            } = request
            else {
                panic!("full logs must not request Plexus's no-range tail");
            };
            assert_eq!(*job_id, 42);
            assert_eq!(range.length, window);
            ranges.push(range.clone());
            let offset = range.offset as usize;
            let end = (offset + window as usize).min(log.len());
            Ok(log_reply(&log[offset..end], range.offset, log.len() as u64))
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    // 3 MiB does not divide into windows evenly, so a short fourth page follows.
    assert_eq!(
        ranges.iter().map(|range| range.offset).collect::<Vec<_>>(),
        vec![0, window, 2 * window, 3 * window]
    );
    assert_eq!(output, log);
}

/// Decode a job-log reply through the real wire contract, so these paging tests
/// exercise the same range checks that a Plexus reply goes through.
fn decoded_log_reply(
    request: &ReadRequest,
    body: &str,
    offset: u64,
    length: u64,
    total_bytes: u64,
) -> Result<ReadReply, ReadError> {
    let wire = executor::wire_request("cortexkit/aft", request).unwrap();
    executor::decode_reply(
        &wire,
        &json!({"isError":false,"result":{"body":body,"offset":offset,"length":length,"total_bytes":total_bytes}}),
    )
}

// The cursor is raw log bytes; bodies are display text (ANSI stripped, split
// characters as U+FFFD). The second page must start at the first reply's
// offset + length, not at the first body's length.
#[test]
fn v20_job_log_pages_resume_at_raw_offset_plus_length_not_body_length() {
    // Page one raw bytes: ESC[32m ok ESC[0m \n plus the first byte of "é".
    let first_raw: &[u8] = b"\x1b[32mok\x1b[0m\n\xc3";
    // Page two raw bytes: the last byte of "é", then ESC[31m bad ESC[0m \n.
    let second_raw: &[u8] = b"\xa9\x1b[31mbad\x1b[0m\n";
    let pages = [
        (first_raw.len() as u64, "ok\n\u{FFFD}"),
        (second_raw.len() as u64, "\u{FFFD}bad\n"),
    ];
    let total = (first_raw.len() + second_raw.len()) as u64;
    let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
    let mut offsets = Vec::new();
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| {
            let ReadRequest::JobLog {
                range: Some(range), ..
            } = request
            else {
                panic!("full logs must request a byte range");
            };
            offsets.push(range.offset);
            let (length, body) = pages[offsets.len() - 1];
            decoded_log_reply(request, body, range.offset, length, total)
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(offsets, vec![0, first_raw.len() as u64]);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "ok\n\u{FFFD}\u{FFFD}bad\n"
    );
}

// A page made only of colour codes has an empty display body but still
// consumes raw bytes, so paging continues instead of reporting a stall.
#[test]
fn v20_job_log_page_of_only_colour_codes_still_advances() {
    let colour_only: &[u8] = b"\x1b[32m\x1b[0m";
    let pages = [(colour_only.len() as u64, ""), (3, "ok\n")];
    let total = colour_only.len() as u64 + 3;
    let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
    let mut offsets = Vec::new();
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| {
            let ReadRequest::JobLog {
                range: Some(range), ..
            } = request
            else {
                panic!("full logs must request a byte range");
            };
            offsets.push(range.offset);
            let (length, body) = pages[offsets.len() - 1];
            decoded_log_reply(request, body, range.offset, length, total)
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(offsets, vec![0, colour_only.len() as u64]);
    assert_eq!(output, b"ok\n");
}

// A full window whose edges both split a 4-byte character grows by U+FFFD
// replacements (+6 at the start, +2 at the end). The window headroom keeps that
// page under the 1 MiB decoded-reply bound.
#[test]
fn v20_full_log_window_with_split_characters_at_both_edges_is_accepted() {
    let window = render::LOG_WINDOW_BYTES;
    // Three ASCII bytes misalign the 4-byte emoji, so every window boundary
    // falls one byte into a character.
    let mut log = b"abc".to_vec();
    while log.len() < 2 * window as usize + 64 {
        log.extend_from_slice("\u{1F600}".as_bytes());
    }
    let total = log.len() as u64;
    let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
    let mut offsets = Vec::new();
    let mut bodies = Vec::new();
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| {
            let ReadRequest::JobLog {
                range: Some(range), ..
            } = request
            else {
                panic!("full logs must request a byte range");
            };
            offsets.push(range.offset);
            let start = range.offset as usize;
            let end = (start + range.length as usize).min(log.len());
            let body = String::from_utf8_lossy(&log[start..end]).into_owned();
            bodies.push(body.clone());
            decoded_log_reply(request, &body, range.offset, (end - start) as u64, total)
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(offsets, vec![0, window, 2 * window]);
    // The middle page is split at both edges: three lone continuation bytes at
    // the start and one lead byte at the end.
    assert_eq!(bodies[1].len() as u64, window + 8);
    assert!(bodies[1].len() <= read_contract::MAX_JOB_LOG_BYTES as usize);
    assert_eq!(output, bodies.concat().into_bytes());
}

#[test]
fn v20_log_failed_whole_job_fallback_is_complete_across_page_boundaries() {
    let plan = planned(&["run", "view", "8", "--log-failed"]);
    let log = b"2026-10-19T10:00:01Z ok\n2026-10-19T10:00:03Z bad\n";
    let mut requests = Vec::new();
    let mut output = Vec::new();
    render::run(&plan, &mut |request| {
        requests.push(request.clone());
        match request {
            ReadRequest::Get { path, .. } => { assert!(path.starts_with("/repos/cortexkit/aft/actions/runs/8/jobs?")); Ok(reply(json!({"jobs":[{"id":42,"name":"build","conclusion":"failure","steps":[{"name":"setup","started_at":"2026-10-19T10:00:00Z","completed_at":"2026-10-19T10:00:02Z","conclusion":"success"},{"name":"test","started_at":"2026-10-19T10:00:02Z","completed_at":"2026-10-19T10:00:04Z","conclusion":"failure"}]},{"id":43,"conclusion":"success"}]}))) }
            ReadRequest::JobLog { job_id, range: Some(range) } => {
                assert_eq!(*job_id, 42);
                let start = range.offset as usize;
                let end = (start + 13).min(log.len());
                Ok(log_reply(&log[start..end], range.offset, log.len() as u64))
            }
            _ => panic!("unexpected request"),
        }
    }, &mut output).unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "build\tUNKNOWN STEP\t2026-10-19T10:00:01Z ok\nbuild\tUNKNOWN STEP\t2026-10-19T10:00:03Z bad\n"
    );
    assert_eq!(requests.len(), 5);
}

fn landing_policy_job() -> Value {
    json!({"id":120842790454_u64,"name":"Landing policy","conclusion":"failure","steps":[
        {"name":"Run actions/checkout@v4","number":2,"started_at":"2026-10-24T09:57:11Z","completed_at":"2026-10-24T09:57:22Z","conclusion":"success"},
        {"name":"Original PR commit identity and agent attribution","number":3,"started_at":"2026-10-24T09:57:22Z","completed_at":"2026-10-24T09:57:22Z","conclusion":"failure"},
        {"name":"No ignored files tracked under .cortexkit","number":4,"started_at":"2026-10-24T09:57:22Z","completed_at":"2026-10-24T09:57:22Z","conclusion":"skipped"},
        {"name":"Post Run actions/checkout@v4","number":22,"started_at":"2026-10-24T09:57:22Z","completed_at":"2026-10-24T09:57:22Z","conclusion":"success"},
        {"name":"Complete job","number":23,"started_at":"2026-10-24T09:57:22Z","completed_at":"2026-10-24T09:57:22Z","conclusion":"success"}
    ]})
}

fn render_failed_log(body: &str, job: Value) -> (Result<i32, ReadError>, Vec<u8>) {
    let plan = planned(&["run", "view", "40083893167", "--log-failed"]);
    let mut output = Vec::new();
    let result = render::run(
        &plan,
        &mut |request| match request {
            ReadRequest::Get { .. } => Ok(reply(json!({"jobs":[job.clone()]}))),
            ReadRequest::JobLog {
                range: Some(range), ..
            } => {
                assert_eq!(range.offset, 0);
                // Like the Plexus display-text vector, raw storage contains colour
                // escapes that are absent from the decoded display body.
                let raw_length = body.len() as u64 + 9;
                decoded_log_reply(request, body, 0, raw_length, raw_length)
            }
            _ => panic!("unexpected request"),
        },
        &mut output,
    );
    (result, output)
}

#[test]
fn v20_log_failed_real_same_second_steps_print_whole_job_as_unknown_step() {
    // The companion native fixture preserves the operator's per-step archive;
    // this excerpt is from the worker's whole-job display-text response.
    let body = include_str!("../../fixtures/gh_shim/run-40083893167-job-display.txt");
    let (result, output) = render_failed_log(body, landing_policy_job());
    assert_eq!(result.unwrap(), 0);
    let expected = concat!(
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:21.4042950Z ##[group]Checking out the ref\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:21.4043428Z [command]/usr/bin/git checkout --progress --force 4bfc477d907853824afb483e0f2e95f99d9b5cd8\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0036415Z HEAD is now at 4bfc477d9 mason: defer glob edit write checks until content matches\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0073427Z ##[endgroup]\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0128480Z [command]/usr/bin/git log -1 --format=%H\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0158498Z 4bfc477d907853824afb483e0f2e95f99d9b5cd8\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0377683Z ##[group]Run python3 scripts/landing-policy.py --event \"$GITHUB_EVENT_NAME\" --event-path \"$GITHUB_EVENT_PATH\"\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0378545Z python3 scripts/landing-policy.py --event \"$GITHUB_EVENT_NAME\" --event-path \"$GITHUB_EVENT_PATH\"\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0617811Z shell: /usr/bin/bash -e {0}\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0618129Z env:\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0618375Z   SCCACHE_IDLE_TIMEOUT: 0\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0618678Z   SCCACHE_GHA_RW_MODE: READ_ONLY\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0621822Z   GH_TOKEN: ***\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.0622087Z ##[endgroup]\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.1681605Z Landing policy: REFUSED: 7e98a53e8e8d856b919fe52ad0ea8d6662fafc8f: land/storage-floor agent commit missing alfonso-aft co-author trailer\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.1783209Z ##[error]Process completed with exit code 1.\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.1960957Z Post job cleanup.\n",
        "Landing policy\tUNKNOWN STEP\t2026-10-24T09:57:22.2803101Z [command]/usr/bin/git version\n",
    );
    assert_eq!(String::from_utf8(output).unwrap(), expected);
}

#[test]
fn v20_log_failed_empty_and_unattributed_logs_follow_whole_job_fallback() {
    for body in [
        "",
        "not a timestamp or a step boundary\n",
        "2026-10-24T09:57:23.1Z outside all steps\n",
        "2026-10-24T09:57:22.1Z could be checkout, failed step, or cleanup\n",
        "\u{feff}last line without newline",
    ] {
        let (result, output) = render_failed_log(body, landing_policy_job());
        assert_eq!(result.unwrap(), 0);
        let expected = if body.is_empty() {
            String::new()
        } else {
            format!(
                "Landing policy\tUNKNOWN STEP\t{}\n",
                body.trim_end_matches('\n')
            )
        };
        assert_eq!(String::from_utf8(output).unwrap(), expected);
    }
}

#[test]
fn v20_log_failed_accepts_native_gh_failure_states_in_job_order() {
    let plan = planned(&["run", "view", "8", "--log-failed"]);
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| match request {
            ReadRequest::Get { .. } => Ok(reply(json!({"jobs":[
                {"id":4,"name":"required / review","conclusion":"action_required"},
                {"id":3,"name":"startup","conclusion":"startup_failure"},
                {"id":2,"name":"timeout","conclusion":"timed_out"},
                {"id":1,"name":"failed","conclusion":"failure"}
            ]}))),
            ReadRequest::JobLog { .. } => Ok(log_reply(b"line\r\n", 0, 6)),
            _ => panic!("unexpected request"),
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(output).unwrap(),
        concat!(
            "required / review\tUNKNOWN STEP\tline\n",
            "startup\tUNKNOWN STEP\tline\n",
            "timeout\tUNKNOWN STEP\tline\n",
            "failed\tUNKNOWN STEP\tline\n"
        )
    );
}

#[test]
fn v20_log_failed_skips_successful_jobs() {
    let plan = planned(&["run", "view", "40083893167", "--log-failed"]);
    let mut output = Vec::new();
    let mut log_ids = Vec::new();
    let result = render::run(
        &plan,
        &mut |request| match request {
            ReadRequest::Get { .. } => Ok(reply(json!({"jobs":[
                {"id":1,"name":"successful job","conclusion":"success"},
                landing_policy_job(),
                {"id":2,"name":"skipped job","conclusion":"skipped"}
            ]}))),
            ReadRequest::JobLog {
                job_id,
                range: Some(range),
            } => {
                log_ids.push(*job_id);
                assert_eq!(range.offset, 0);
                decoded_log_reply(request, "failed job log\n", 0, 15, 15)
            }
            _ => panic!("unexpected request"),
        },
        &mut output,
    );
    assert_eq!(result.unwrap(), 0);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "Landing policy\tUNKNOWN STEP\tfailed job log\n"
    );
    assert_eq!(log_ids, vec![120842790454]);
}

fn actions_log_case(
    raw: &[&str],
    ids: &[u64],
    refusals: &[(u64, &str)],
) -> (Result<i32, ReadError>, String, String, Vec<u64>) {
    let jobs: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id":id,"name":format!("job {id}"),"conclusion":"failure"
            })
        })
        .collect();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let mut calls = Vec::new();
    let result = render::run_with_io(
        &planned(raw),
        &mut |request| match request {
            ReadRequest::Get { path, .. } => Ok(reply(if path.contains("/actions/jobs/") {
                jobs[0].clone()
            } else {
                json!({"jobs":jobs})
            })),
            ReadRequest::JobLog { job_id, .. } => {
                calls.push(*job_id);
                let value = if let Some((_, code)) = refusals.iter().find(|(id, _)| id == job_id) {
                    json!({"error":{"code":code,"message":code,"transmission":"sent"}})
                } else {
                    json!({"result":{"body":"kept\n","offset":0,"length":5,"total_bytes":5}})
                };
                executor::decode_reply(
                    &executor::wire_request("cortexkit/aft", request).unwrap(),
                    &value,
                )
            }
            _ => panic!("unexpected request {request:?}"),
        },
        &mut output,
        &mut diagnostics,
        &mut |_| panic!("log refusals must not retry or sleep"),
    );
    (
        result,
        String::from_utf8(output).unwrap(),
        String::from_utf8(diagnostics).unwrap(),
        calls,
    )
}

#[test]
fn actions_log_single_job_success_has_no_diagnostic() {
    let (result, output, diagnostics, calls) = actions_log_case(
        &["run", "view", "--job", "133780422078", "--log"],
        &[133780422078],
        &[],
    );
    assert_eq!(result.unwrap(), 0);
    assert_eq!(output, "job 133780422078\tUNKNOWN STEP\tkept\n");
    assert!(diagnostics.is_empty());
    assert_eq!(calls, [133780422078]);
}

#[test]
fn actions_log_unavailable_preserves_other_jobs_and_succeeds() {
    for flag in ["--log", "--log-failed"] {
        let (result, output, diagnostics, calls) = actions_log_case(
            &["run", "view", "44003672471", flag],
            &[1, 2, 3],
            &[(2, "job_log_unavailable")],
        );
        assert_eq!(result.unwrap(), 0);
        assert_eq!(
            output,
            "job 1\tUNKNOWN STEP\tkept\njob 3\tUNKNOWN STEP\tkept\n"
        );
        assert_eq!(
            diagnostics,
            "job 2: no log (GitHub has no log for this job)\n"
        );
        assert_eq!(calls, [1, 2, 3]);
    }
}

#[test]
fn actions_log_incomplete_refusals_preserve_other_jobs_and_fail() {
    for (code, reason) in [
        ("job_not_finished", "the job hasn't finished"),
        (
            "job_log_redirect_refused",
            "the download failed; retry later",
        ),
        ("job_log_read_limit", "the log is over the read limit"),
        (
            "job_log_download_failed",
            "the download failed; retry later",
        ),
    ] {
        let (result, output, diagnostics, calls) = actions_log_case(
            &["run", "view", "44003672471", "--log"],
            &[1, 2, 3],
            &[(2, code)],
        );
        assert_eq!(result.unwrap(), 1, "{code}");
        assert_eq!(
            output,
            "job 1\tUNKNOWN STEP\tkept\njob 3\tUNKNOWN STEP\tkept\n"
        );
        assert_eq!(diagnostics, format!("job 2: no log ({reason})\n"));
        assert_eq!(calls, [1, 2, 3]);
    }
}

#[test]
fn actions_log_all_unavailable_and_single_job_refusals_fail() {
    let (result, output, diagnostics, calls) = actions_log_case(
        &["run", "view", "44003672471", "--log"],
        &[1, 2],
        &[(1, "job_log_unavailable"), (2, "job_log_unavailable")],
    );
    assert_eq!(result.unwrap(), 1);
    assert!(output.is_empty());
    assert_eq!(diagnostics.lines().count(), 2);
    assert_eq!(calls, [1, 2]);
    for code in [
        "job_not_finished",
        "job_log_unavailable",
        "job_log_redirect_refused",
        "job_log_read_limit",
        "job_log_download_failed",
    ] {
        let (result, output, diagnostics, calls) = actions_log_case(
            &["run", "view", "--job", "133780422078", "--log"],
            &[133780422078],
            &[(133780422078, code)],
        );
        assert_eq!(result.unwrap(), 1, "{code}");
        assert!(output.is_empty());
        assert!(diagnostics.starts_with("job 133780422078: no log ("));
        assert_eq!(calls, [133780422078]);
    }
}

#[test]
fn actions_log_exit_status_still_reports_failed_jobs_with_unavailable_logs() {
    let (result, output, diagnostics, calls) = actions_log_case(
        &["run", "view", "44003672471", "--log", "--exit-status"],
        &[1, 2],
        &[(2, "job_log_unavailable")],
    );
    assert_eq!(result.unwrap(), 1);
    assert_eq!(output, "job 1\tUNKNOWN STEP\tkept\n");
    assert!(diagnostics.starts_with("job 2: no log ("));
    assert_eq!(calls, [1, 2]);
}

#[test]
fn actions_log_late_page_refusal_preserves_the_unterminated_log_line() {
    let mut ranges = Vec::new();
    let mut output = Vec::new();
    let mut diagnostics = Vec::new();
    let result = render::run_with_io(
        &planned(&["run", "view", "8", "--log"]),
        &mut |request| match request {
            ReadRequest::Get { .. } => Ok(reply(json!({"jobs":[{"id":1,"name":"test"}]}))),
            ReadRequest::JobLog {
                range: Some(range), ..
            } => {
                ranges.push(range.offset);
                if range.offset == 0 {
                    Ok(log_reply(b"partial", 0, 100))
                } else {
                    Err(ReadError::JobLog {
                        code: "job_log_download_failed".into(),
                        message: "connection dropped".into(),
                    })
                }
            }
            _ => panic!("unexpected request {request:?}"),
        },
        &mut output,
        &mut diagnostics,
        &mut |_| panic!("log refusals must not retry or sleep"),
    );
    assert_eq!(result.unwrap(), 1);
    assert_eq!(output, b"test\tUNKNOWN STEP\tpartial\n");
    assert_eq!(
        diagnostics,
        b"test: no log (the download failed; retry later)\n"
    );
    assert_eq!(ranges, [0, 7]);
}

struct ActionsLogRetry {
    result: Result<i32, ReadError>,
    output: Vec<u8>,
    diagnostics: Vec<u8>,
    attempts: Vec<(Value, Duration)>,
    sleeps: Vec<Duration>,
    elapsed: Duration,
}

fn actions_log_retry_replies() -> impl Iterator<Item = (&'static [u8], &'static str)> {
    READ_DISPATCH_FAILURE_CASES
        .iter()
        .filter(|&&(_, _, status, _)| status == 1)
        .map(|&(_, bytes, _, message)| (bytes, message))
        .chain([(
            br#"{"error":{"code":"read_response_invalid","message":"invalid response body"}}"#
                .as_slice(),
            "read_response_invalid: invalid response body",
        )])
}

fn actions_log_retry_case(
    refusals: &[&[u8]],
    budget: Duration,
    attempt_duration: Duration,
) -> ActionsLogRetry {
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "bot".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: budget,
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let started = std::time::Instant::now();
    let clock = std::cell::Cell::new(started);
    let mut trace = ActionsLogRetry {
        result: Ok(0),
        output: Vec::new(),
        diagnostics: Vec::new(),
        attempts: Vec::new(),
        sleeps: Vec::new(),
        elapsed: Duration::ZERO,
    };
    trace.result = render::run_with_io(
        &planned(&["run", "view", "--job", "133780422078", "--log"]),
        &mut |request| match request {
            ReadRequest::Get { .. } => Ok(reply(json!({"id":133780422078_u64,"name":"test"}))),
            ReadRequest::JobLog { .. } => executor::execute_read_with_clock(
                &context,
                request,
                &mut |wire, remaining| {
                    trace.attempts.push((wire.clone(), remaining));
                    clock.set(clock.get() + attempt_duration);
                    Ok(
                        if let Some(refusal) = refusals.get(trace.attempts.len() - 1) {
                            serde_json::from_slice(refusal).unwrap()
                        } else {
                            json!({"result":{"body":"kept\n","offset":0,"length":5,"total_bytes":5}})
                        },
                    )
                },
                &mut || clock.get(),
                &mut |delay| {
                    trace.sleeps.push(delay);
                    clock.set(clock.get() + delay);
                },
            ),
            _ => panic!("unexpected request"),
        },
        &mut trace.output,
        &mut trace.diagnostics,
        &mut |_| panic!("the renderer must not retry reads itself"),
    );
    trace.elapsed = clock.get().duration_since(started);
    trace
}

#[test]
fn actions_log_final_read_dispatch_failures_do_not_retry() {
    for &(case, bytes, status, message) in READ_DISPATCH_FAILURE_CASES {
        if status != REFUSAL_EXIT_STATUS {
            continue;
        }
        let trace = actions_log_retry_case(&[bytes; 3], Duration::from_secs(1), Duration::ZERO);
        assert_eq!(trace.attempts.len(), 1, "{case}");
        assert!(trace.sleeps.is_empty(), "{case}");
        let error = trace.result.unwrap_err();
        assert_eq!(error.status(), status, "{case}");
        assert_eq!(error.message("bot"), message, "{case}");
    }
}

#[test]
fn actions_log_transient_read_failure_retries_and_succeeds() {
    for (bytes, _) in actions_log_retry_replies() {
        let trace = actions_log_retry_case(&[bytes], Duration::from_secs(1), Duration::ZERO);
        assert_eq!(trace.result.unwrap(), 0);
        assert_eq!(trace.output, b"test\tUNKNOWN STEP\tkept\n");
        assert!(trace.diagnostics.is_empty());
        assert_eq!(trace.sleeps, [Duration::from_millis(100)]);
        assert_eq!(trace.attempts.len(), 2);
        for (wire, _) in &trace.attempts {
            assert_eq!(
                *wire,
                json!({"action":"github.actions.job_log","repository":"cortexkit/aft","args":{"job_id":133780422078_u64,"offset":0,"length":1047552}})
            );
        }
        assert_eq!(trace.attempts[0].1, Duration::from_millis(1000));
        assert_eq!(trace.attempts[1].1, Duration::from_millis(900));
    }
}

#[test]
fn actions_log_transient_read_failure_stops_after_two_retries() {
    for (bytes, expected) in actions_log_retry_replies() {
        let trace = actions_log_retry_case(&[bytes; 3], Duration::from_secs(1), Duration::ZERO);
        let error = trace.result.unwrap_err();
        assert_eq!(error.status(), 1);
        assert_eq!(error.message("bot"), expected);
        assert!(trace.output.is_empty());
        assert!(trace.diagnostics.is_empty());
        assert_eq!(trace.attempts.len(), 3);
        assert_eq!(
            trace.sleeps,
            [Duration::from_millis(100), Duration::from_millis(200)]
        );
        assert_eq!(trace.attempts[2].1, Duration::from_millis(700));
    }
}

#[test]
fn actions_log_read_retries_do_not_reset_the_deadline() {
    for (bytes, expected) in actions_log_retry_replies() {
        let trace = actions_log_retry_case(
            &[bytes; 3],
            Duration::from_millis(300),
            Duration::from_millis(50),
        );
        assert_eq!(trace.result.unwrap_err().message("bot"), expected);
        assert_eq!(trace.attempts.len(), 2);
        assert_eq!(trace.sleeps, [Duration::from_millis(100)]);
        assert_eq!(trace.attempts[0].1, Duration::from_millis(300));
        assert_eq!(trace.attempts[1].1, Duration::from_millis(150));
        assert_eq!(trace.elapsed, Duration::from_millis(200));
    }
}

#[test]
fn actions_log_retries_stop_when_the_shared_read_budget_refuses() {
    let budget = br#"{"error":{"code":"read_budget_exhausted","message":"budget exhausted","transmission":"not_sent","retry_after_ms":60000}}"#;
    for (bytes, _) in actions_log_retry_replies() {
        let trace =
            actions_log_retry_case(&[bytes, budget], Duration::from_secs(1), Duration::ZERO);
        let error = trace.result.unwrap_err();
        assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        assert_eq!(
            error.message("bot"),
            "read budget for bot used up; retry in 1 min"
        );
        assert_eq!(trace.attempts.len(), 2);
        assert_eq!(trace.sleeps, [Duration::from_millis(100)]);
    }
}

#[test]
fn actions_log_retry_budget_preserves_the_existing_read_time_caps() {
    let mut relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(210),
    };
    assert_eq!(
        relay_client::read_request_budget(&relay),
        Duration::from_secs(30)
    );
    relay.relay_budget = Duration::from_millis(250);
    assert_eq!(
        relay_client::read_request_budget(&relay),
        Duration::from_millis(250)
    );
    #[cfg(unix)]
    {
        relay.worker_broker = Some(Err(crate::gh_shim_worker_broker::ClientError::MissingPath(
            "unused",
        )));
        relay.relay_budget = Duration::from_secs(210);
        assert_eq!(
            relay_client::read_request_budget(&relay),
            Duration::from_secs(20)
        );
        relay.relay_budget = Duration::from_millis(250);
        assert_eq!(
            relay_client::read_request_budget(&relay),
            Duration::from_millis(250)
        );
    }
}

#[test]
fn v20_log_protocol_rejects_missing_total_stalls_and_oversized_replies() {
    for response in [
        reply(json!("wrong reply type")),
        log_reply(b"", 0, 3),
        log_reply(
            &vec![b'a'; read_contract::MAX_JOB_LOG_BYTES as usize + 1],
            0,
            3_000_000,
        ),
        log_reply(b"too long", 0, 2),
        log_reply(b"offset mismatch", 1, 100),
    ] {
        let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
        let mut response = Some(response);
        assert!(render::run(
            &plan,
            &mut |_| Ok(response.take().unwrap()),
            &mut Vec::new()
        )
        .is_err());
    }
}

#[test]
fn v20_budget_refusal_names_bot_rounds_minutes_and_is_not_retried() {
    let plan = planned(&["api", "repos/cortexkit/aft/issues"]);
    let mut calls = 0;
    let error = render::run(
        &plan,
        &mut |_| {
            calls += 1;
            Err(ReadError::Budget {
                retry_after_ms: 60_001,
            })
        },
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
    assert_eq!(
        error.message("aft-bot"),
        "read budget for aft-bot used up; retry in 2 min"
    );
}

#[test]
fn v20_head_and_older_manifests_keep_mechanical_classification() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    let _lock = crate::test_env::process_env_lock();
    let manifest = manifest();
    let raw = args(&["api", "repos/cortexkit/aft/issues"]);
    assert!(matches!(
        classify(&raw, &manifest, "linux"),
        Classification::Mechanical
    ));
    assert!(
        plan_for_session(&raw, &manifest, "linux", false, "cortexkit/aft")
            .unwrap()
            .is_none()
    );
    assert!(
        plan_for_session(&raw, &manifest, "linux", true, "cortexkit/aft")
            .unwrap()
            .is_some()
    );
    let mut previous = manifest.clone();
    previous.manifest_version = 19;
    assert!(
        plan_for_session(&raw, &previous, "linux", true, "cortexkit/aft")
            .unwrap()
            .is_none()
    );
    let mut undeclared = manifest.clone();
    undeclared.worker_reads.clear();
    assert!(
        plan_for_session(&raw, &undeclared, "linux", true, "cortexkit/aft")
            .unwrap()
            .is_none()
    );
    assert!(
        plan_for_session(&raw, &manifest, "windows", true, "cortexkit/aft")
            .unwrap()
            .is_none()
    );
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::ZERO,
    };
    assert_eq!(relay_client::worker_session(&relay).unwrap(), None);
}

#[test]
fn v20_signed_read_class_cannot_add_unknown_rows_or_change_v19_writes() {
    let manifest = manifest();
    let previous: Manifest =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v19-manifest.json")).unwrap();
    for raw in [
        vec!["pr", "ready", "42"],
        vec!["issue", "comment", "42", "--body", "hello"],
        vec!["workflow", "run", "ci.yml"],
        vec!["pr", "merge", "42"],
        vec![
            "api",
            "-X",
            "PATCH",
            "repos/cortexkit/aft/issues/comments/42",
            "-f",
            "body=hello",
        ],
        vec![
            "api",
            "-X",
            "PUT",
            "repos/cortexkit/aft/private-vulnerability-reporting",
        ],
    ] {
        assert_eq!(
            format!("{:?}", classify(&args(&raw), &manifest, "linux")),
            format!("{:?}", classify(&args(&raw), &previous, "linux"))
        );
        assert!(
            !candidate(&args(&raw), &manifest, "linux"),
            "write intercepted: {raw:?}"
        );
    }
    let mut invalid = manifest.clone();
    invalid
        .worker_reads
        .push(TupleDecl::Name("pr merge".into()));
    assert!(invalid.validate().unwrap_err().contains("unreviewed"));
    invalid = manifest.clone();
    invalid.worker_reads.push(invalid.worker_reads[0].clone());
    assert!(invalid.validate().unwrap_err().contains("duplicate"));
    invalid = manifest.clone();
    invalid.manifest_version = 19;
    assert!(invalid.validate().unwrap_err().contains("v20"));
    let mut current = serde_json::to_value(&manifest).unwrap();
    let mut previous = serde_json::to_value(&previous).unwrap();
    for field in ["worker_reads", "manifest_version"] {
        current.as_object_mut().unwrap().remove(field);
        previous.as_object_mut().unwrap().remove(field);
    }
    assert_eq!(current, previous);
}

#[test]
fn v20_native_json_aliases_and_jq_render_from_constrained_gets() {
    let _env_lock = crate::test_env::process_env_lock();
    let jq_dir = tempfile::tempdir().unwrap();
    write_jq_fixture(jq_dir.path());
    let _jq_path = TestJqPathGuard::prepend(jq_dir.path());

    let (value, requests, _) = run_json(
        &[
            "run",
            "list",
            "--branch",
            "main",
            "--status",
            "failure",
            "--json",
            "databaseId,displayTitle,headBranch,workflowName",
        ],
        vec![
            json!({"workflow_runs":[{"id":9,"display_title":"Build","head_branch":"main","name":"CI"}]}),
        ],
    );
    assert_eq!(
        value,
        json!([{"databaseId":9,"displayTitle":"Build","headBranch":"main","workflowName":"CI"}])
    );
    assert!(
        matches!(&requests[0], ReadRequest::Get { path, .. } if path == "/repos/cortexkit/aft/actions/runs?branch=main&status=failure&per_page=10&page=1")
    );
    let (value, requests, _) = run_json(
        &[
            "pr",
            "view",
            "42",
            "--json",
            "number,title,state,headRefName,baseRefName,comments",
        ],
        vec![
            json!({"number":42,"title":"A change","state":"closed","merged_at":"2026-10-19","head":{"ref":"topic"},"base":{"ref":"main"}}),
            json!([{"body":"hello","user":{"login":"bot"}}]),
        ],
    );
    assert_eq!(value["state"], "MERGED");
    assert_eq!(value["headRefName"], "topic");
    assert_eq!(value["comments"][0]["body"], "hello");
    assert_eq!(requests.len(), 2);
    let (value, _, _) = run_json(
        &["issue", "view", "42", "--json", "number,title,state"],
        vec![json!({"number":42,"title":"A bug","state":"open"})],
    );
    assert_eq!(value, json!({"number":42,"title":"A bug","state":"OPEN"}));
    let plan = planned(&[
        "pr",
        "view",
        "42",
        "--json",
        "number,title",
        "--jq",
        ".title",
    ]);
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |_| Ok(reply(json!({"number":42,"title":"A\r\nB"}))),
        &mut output,
    )
    .unwrap();
    assert_eq!(output, b"A\r\nB\n");
}

#[test]
fn v20_graphql_only_fields_refuse_by_name_before_execution() {
    for field in [
        "reviewDecision",
        "projectItems",
        "autoMergeRequest",
        "statusCheckRollup",
    ] {
        let error = plan(
            &args(&["pr", "view", "42", "--json", field]),
            "cortexkit/aft",
        )
        .unwrap_err();
        assert_eq!(
            error,
            format!("{field} isn't available to workers: it needs GraphQL, which v20 excludes")
        );
    }
    for raw in [
        vec!["issue", "view", "42", "--web"],
        vec!["pr", "checks", "42", "--watch"],
        vec!["run", "view", "42", "--json", "notAField"],
        vec!["pr", "view", "42", "--jq", ".title"],
        vec!["pr", "view", "https://github.com/other/repo/pull/42"],
        vec!["api", "--repo", "other/repo", "repos/cortexkit/aft/issues"],
        vec!["workflow", "view"],
    ] {
        assert!(plan(&args(&raw), "cortexkit/aft").is_err(), "{raw:?}");
    }
}

#[test]
fn v20_diff_files_comments_workflows_releases_and_repo_use_gets() {
    let plan = planned(&["pr", "diff", "42", "--patch"]);
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| {
            assert_eq!(
                *request,
                ReadRequest::Get {
                    path: "/repos/cortexkit/aft/pulls/42".into(),
                    accept: Some("patch".into())
                }
            );
            Ok(reply(json!("From abc\npatch\n")))
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(output, b"From abc\npatch\n");
    for raw in [
        vec!["pr", "files", "42"],
        vec!["pr", "diff", "42", "--name-only"],
    ] {
        let mut output = Vec::new();
        render::run(&planned(&raw), &mut |request| {
            assert!(matches!(request, ReadRequest::Get { path, accept: None } if path.starts_with("/repos/cortexkit/aft/pulls/42/files?")));
            Ok(reply(json!([{"filename":"src/lib.rs"},{"filename":"README.md"}])))
        }, &mut output).unwrap();
        assert_eq!(output, b"src/lib.rs\nREADME.md\n");
    }
    let mut output = Vec::new();
    render::run(
        &planned(&["issue", "comments", "42"]),
        &mut |_| Ok(reply(json!([{"body":"hello","user":{"login":"bot"}}]))),
        &mut output,
    )
    .unwrap();
    assert_eq!(output, b"bot\thello\n");
    let (value, _, _) = run_json(
        &["workflow", "list", "--json", "id,name,state"],
        vec![
            json!({"workflows":[{"id":7,"name":"CI","state":"active"},{"id":8,"state":"disabled_manually"}]}),
        ],
    );
    assert_eq!(value, json!([{"id":7,"name":"CI","state":"active"}]));
    let mut responses = vec![
        json!({"path":".github/workflows/ci.yml"}),
        json!({"content":"bmFtZTogQ0kK\n"}),
    ]
    .into_iter();
    let mut calls = Vec::new();
    let mut output = Vec::new();
    render::run(
        &planned(&["workflow", "view", "ci.yml", "--yaml", "--ref", "topic"]),
        &mut |request| {
            calls.push(request.clone());
            Ok(reply(responses.next().unwrap()))
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(output, b"name: CI\n");
    assert!(
        matches!(&calls[1], ReadRequest::Get { path, .. } if path == "/repos/cortexkit/aft/contents/.github/workflows/ci.yml?ref=topic")
    );
    let (value, _, _) = run_json(
        &[
            "release",
            "view",
            "v1.2.3",
            "--json",
            "tagName,isDraft,body",
        ],
        vec![json!({"tag_name":"v1.2.3","draft":false,"body":"notes"})],
    );
    assert_eq!(
        value,
        json!({"tagName":"v1.2.3","isDraft":false,"body":"notes"})
    );
    let (value, _, _) = run_json(
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner,description,isPrivate",
        ],
        vec![json!({"full_name":"cortexkit/aft","description":"tools","private":true})],
    );
    assert_eq!(
        value,
        json!({"nameWithOwner":"cortexkit/aft","description":"tools","isPrivate":true})
    );
}

#[test]
fn v20_checks_render_and_preserve_failure_and_pending_exit_codes() {
    for (state, expected_status, bucket) in [
        ("success", 0, "pass"),
        ("failure", 1, "fail"),
        ("pending", 8, "pending"),
    ] {
        let (value, requests, status) = run_json(
            &["pr", "checks", "42", "--json", "name,state,bucket,link"],
            vec![
                json!({"head":{"sha":"abc"}}),
                json!({"check_runs":[{"name":"CI","status":"completed","conclusion":state,"html_url":"https://github.com/check/7"}]}),
                json!({"statuses":[]}),
            ],
        );
        assert_eq!(status, expected_status);
        assert_eq!(value[0]["bucket"], bucket);
        assert_eq!(requests.len(), 3);
    }
}

#[test]
fn review_list_paging_keeps_size_and_trims_without_duplicate_rows() {
    let plan = planned(&["run", "list", "--limit", "155", "--json", "databaseId"]);
    let mut calls = 0;
    let mut output = Vec::new();
    render::run(&plan, &mut |request| {
        calls += 1;
        let wire = executor::wire_request("cortexkit/aft", request).unwrap();
        let WireRequest::Get { args, .. } = wire else { panic!("not a list") };
        let page: usize = args.query["page"].parse().unwrap();
        let size: usize = args.query["per_page"].parse().unwrap();
        assert_eq!(page, calls);
        assert_eq!(size, 10);
        let start = (page - 1) * size;
        Ok(ReadReply::Get(GetReply {
            status: 200,
            body: json!({"workflow_runs": (start..start + size).map(|id| json!({"id":id})).collect::<Vec<_>>()}),
            next_page: Some(page as u64 + 1),
        }))
    }, &mut output).unwrap();
    let rows: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        rows,
        json!((0..155)
            .map(|id| json!({"databaseId":id}))
            .collect::<Vec<_>>())
    );
    assert_eq!(calls, 16);
}

#[test]
fn v20_run_list_resolves_workflow_names_with_gh_case_folding() {
    for (name, selector) in [
        ("CI", "ci"),
        ("CI (Linux)+", "ci (LINUX)+"),
        ("Σ", "ς"),
        ("S", "ſ"),
    ] {
        let (value, requests, status) = run_json(
            &[
                "run",
                "list",
                "--workflow",
                selector,
                "--branch",
                "master",
                "--event",
                "push",
                "--limit",
                "4",
                "--json",
                "databaseId,headSha",
            ],
            vec![
                json!({"workflows":[
                    {"id":8,"name":name,"state":"disabled_manually"},
                    {"id":9,"name":format!("{name} extra"),"state":"active"},
                    {"id":7,"name":name,"state":"active"}
                ]}),
                json!({"workflow_runs":[{"id":42,"head_sha":"abc123"}]}),
            ],
        );
        assert_eq!(status, 0);
        assert_eq!(value, json!([{"databaseId":42,"headSha":"abc123"}]));
        assert_eq!(requests, vec![
            ReadRequest::Get {
                path: "/repos/cortexkit/aft/actions/workflows?per_page=100&page=1".into(),
                accept: None,
            },
            ReadRequest::Get {
                path: "/repos/cortexkit/aft/actions/workflows/7/runs?branch=master&event=push&per_page=4&page=1".into(),
                accept: None,
            },
        ], "selector: {selector}");
    }
}

#[test]
fn v20_run_list_workflow_ids_and_yaml_filenames_use_direct_lookup() {
    for selector in ["7", "007", "ci.yml", "ci.yaml", "CI.YML", "CI.YAML"] {
        let (value, requests, status) = run_json(
            &[
                "run",
                "list",
                "--workflow",
                selector,
                "--json",
                "databaseId",
            ],
            vec![
                json!({"id":7,"state":"active"}),
                json!({"workflow_runs":[{"id":42}]}),
            ],
        );
        assert_eq!(status, 0);
        assert_eq!(value, json!([{"databaseId":42}]));
        assert_eq!(
            requests,
            vec![
                ReadRequest::Get {
                    path: format!("/repos/cortexkit/aft/actions/workflows/{selector}"),
                    accept: None,
                },
                ReadRequest::Get {
                    path: "/repos/cortexkit/aft/actions/workflows/7/runs?per_page=10&page=1".into(),
                    accept: None,
                },
            ]
        );
    }
}

#[test]
fn v20_run_list_workflow_names_include_disabled_states_with_all() {
    for state in ["disabled_manually", "disabled_inactivity"] {
        let (value, requests, status) = run_json(
            &[
                "run",
                "list",
                "--workflow",
                "CI",
                "--all",
                "--json",
                "databaseId",
            ],
            vec![
                json!({"workflows":[
                    {"id":7,"name":"CI","state":state},
                    {"id":8,"name":"CI","state":"deleted"}
                ]}),
                json!({"workflow_runs":[{"id":42}]}),
            ],
        );
        assert_eq!(status, 0);
        assert_eq!(value, json!([{"databaseId":42}]));
        assert_eq!(requests.len(), 2);
        assert!(matches!(&requests[1], ReadRequest::Get { path, .. }
            if path == "/repos/cortexkit/aft/actions/workflows/7/runs?per_page=10&page=1"));
    }
}

#[test]
fn v20_run_list_unknown_workflow_name_refuses_without_direct_lookup() {
    for (selector, workflows) in [
        ("missing", json!([])),
        ("CI", json!([{"name":"CI extra","state":"active"}])),
        ("SS", json!([{"name":"ß","state":"active"}])),
        (
            "CI",
            json!([
                {"name":"CI","state":"disabled_manually"},
                {"name":"CI","state":"disabled_inactivity"}
            ]),
        ),
    ] {
        let plan = planned(&[
            "run",
            "list",
            "--workflow",
            selector,
            "--json",
            "databaseId",
        ]);
        let mut calls = 0;
        let mut output = Vec::new();
        let error = render::run(
            &plan,
            &mut |request| {
                calls += 1;
                assert_eq!(
                    calls, 1,
                    "name resolution must not fall back to direct lookup"
                );
                assert_eq!(
                    *request,
                    ReadRequest::Get {
                        path: "/repos/cortexkit/aft/actions/workflows?per_page=100&page=1".into(),
                        accept: None,
                    }
                );
                let wire = executor::wire_request("cortexkit/aft", request).unwrap();
                executor::decode_reply(
                    &wire,
                    &json!({"isError":false,"result":{
                        "status":200,"body":{"workflows":workflows},"next_page":null
                    }}),
                )
            },
            &mut output,
        )
        .unwrap_err();
        assert!(matches!(&error, ReadError::Refused(_)));
        assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        assert_eq!(
            error.message("test-bot"),
            format!("could not find any workflows named {selector}")
        );
        assert_eq!(calls, 1);
        assert!(output.is_empty());
    }
}

#[test]
fn v20_run_list_ambiguous_workflow_names_refuse_after_all_pages() {
    for second_state in ["active", "disabled_manually"] {
        let mut raw = vec!["run", "list", "--workflow", "CI", "--json", "databaseId"];
        if second_state != "active" {
            raw.push("--all");
        }
        let plan = planned(&raw);
        let mut calls = 0;
        let mut output = Vec::new();
        let error = render::run(
            &plan,
            &mut |request| {
                calls += 1;
                assert!(calls <= 2, "ambiguous names must not query runs or use direct lookup");
                assert_eq!(*request, ReadRequest::Get {
                    path: format!("/repos/cortexkit/aft/actions/workflows?per_page=100&page={calls}"),
                    accept: None,
                });
                let (workflow, next_page) = if calls == 1 {
                    (json!({"id":7,"name":"CI","state":"active","path":".github/workflows/ci.yml"}), Some(2))
                } else {
                    (json!({"id":8,"name":"ci","state":second_state,"path":".github/workflows/build.yaml"}), None)
                };
                let wire = executor::wire_request("cortexkit/aft", request).unwrap();
                executor::decode_reply(&wire, &json!({"isError":false,"result":{
                    "status":200,"body":{"workflows":[workflow]},"next_page":next_page
                }}))
            },
            &mut output,
        ).unwrap_err();
        assert!(matches!(&error, ReadError::Refused(_)));
        assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        assert_eq!(
            error.message("test-bot"),
            "could not resolve to a unique workflow; found: ci.yml build.yaml"
        );
        assert_eq!(calls, 2);
        assert!(output.is_empty());
    }
}

#[test]
fn v20_workflow_run_list_keeps_ten_row_pages_and_trims_to_limit() {
    let plan = planned(&[
        "run",
        "list",
        "--workflow",
        "ci.yml",
        "--limit",
        "12",
        "--json",
        "databaseId",
    ]);
    let mut calls = 0;
    let mut output = Vec::new();
    let status = render::run(
        &plan,
        &mut |request| {
            calls += 1;
            let (path, body, next_page) = match calls {
                1 => (
                    "/repos/cortexkit/aft/actions/workflows/ci.yml",
                    json!({"id":7,"state":"active"}),
                    None,
                ),
                2 => (
                    "/repos/cortexkit/aft/actions/workflows/7/runs?per_page=10&page=1",
                    json!({"workflow_runs":(0..10).map(|id| json!({"id":id})).collect::<Vec<_>>()}),
                    Some(2),
                ),
                3 => (
                    "/repos/cortexkit/aft/actions/workflows/7/runs?per_page=10&page=2",
                    json!({"workflow_runs":(10..20).map(|id| json!({"id":id})).collect::<Vec<_>>()}),
                    Some(3),
                ),
                _ => panic!("unexpected request: {request:?}"),
            };
            assert_eq!(*request, ReadRequest::Get { path: path.into(), accept: None });
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(
                &wire,
                &json!({"isError":false,"result":{"status":200,"body":body,"next_page":next_page}}),
            )
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert_eq!(calls, 3);
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!((0..12)
            .map(|id| json!({"databaseId":id}))
            .collect::<Vec<_>>())
    );
}

#[test]
fn v20_list_oversize_page_two_restarts_at_half_size_without_duplicates() {
    let plan = planned(&["run", "list", "--limit", "12", "--json", "databaseId"]);
    let runs = |ids: std::ops::Range<u64>, next_page: Option<u64>| {
        json!({"isError":false,"result":{"status":200,"body":{
            "workflow_runs":ids.map(|id| json!({"id":id})).collect::<Vec<_>>()
        },"next_page":next_page}})
    };
    let mut replies = [
        ("/repos/cortexkit/aft/actions/runs?per_page=10&page=1", runs(0..10, Some(2))),
        ("/repos/cortexkit/aft/actions/runs?per_page=10&page=2", json!({"isError":true,"error":{
            "code":"response_too_large","transmission":"not_sent","message":"page exceeds relay cap"
        }})),
        ("/repos/cortexkit/aft/actions/runs?per_page=5&page=1", runs(0..5, Some(2))),
        ("/repos/cortexkit/aft/actions/runs?per_page=5&page=2", runs(5..10, Some(3))),
        ("/repos/cortexkit/aft/actions/runs?per_page=5&page=3", runs(10..15, Some(4))),
    ].into_iter();
    let mut output = Vec::new();
    let status = render::run(
        &plan,
        &mut |request| {
            let (path, value) = replies.next().expect("unexpected request");
            assert_eq!(
                *request,
                ReadRequest::Get {
                    path: path.into(),
                    accept: None
                }
            );
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(&wire, &value)
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert!(replies.next().is_none());
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!((0..12)
            .map(|id| json!({"databaseId":id}))
            .collect::<Vec<_>>())
    );
}

#[test]
fn v20_non_run_list_retries_structured_oversize_refusal() {
    let plan = planned(&["workflow", "list", "--json", "id"]);
    let mut replies = [
        ("/repos/cortexkit/aft/actions/workflows?per_page=100&page=1", json!({"isError":true,"error":{
            "code":"response_too_large","transmission":"not_sent","message":"page exceeds relay cap"
        }})),
        ("/repos/cortexkit/aft/actions/workflows?per_page=50&page=1", json!({"isError":false,"result":{
            "status":200,"body":{"workflows":[{"id":7,"state":"active"}]},"next_page":null
        }})),
    ].into_iter();
    let mut output = Vec::new();
    let status = render::run(
        &plan,
        &mut |request| {
            let (path, value) = replies.next().expect("unexpected request");
            assert_eq!(
                *request,
                ReadRequest::Get {
                    path: path.into(),
                    accept: None
                }
            );
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(&wire, &value)
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert!(replies.next().is_none());
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!([{"id":7}])
    );
}

#[test]
fn v20_list_oversize_floor_returns_original_refusal() {
    let plan = planned(&["run", "list", "--json", "databaseId"]);
    let mut sizes = [10, 5, 2, 1].into_iter();
    let mut output = Vec::new();
    let error = render::run(
        &plan,
        &mut |request| {
            let size = sizes.next().expect("must not retry below one row");
            assert_eq!(*request, ReadRequest::Get {
                path: format!("/repos/cortexkit/aft/actions/runs?per_page={size}&page=1"),
                accept: None,
            });
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(&wire, &json!({"isError":true,"error":{
                "code":"response_too_large","transmission":"not_sent","message":format!("page size {size}")
            }}))
        },
        &mut output,
    )
    .unwrap_err();
    assert!(sizes.next().is_none());
    assert_eq!(error.status(), 86);
    assert_eq!(
        error.message("bot"),
        "worker read response exceeds 3 MiB; narrow the request: page size 1"
    );
    assert!(output.is_empty());
}

#[test]
fn v20_list_does_not_retry_other_refusal_codes_with_size_error_text() {
    let plan = planned(&["run", "list"]);
    let mut calls = 0;
    let mut output = Vec::new();
    let error = render::run(
        &plan,
        &mut |request| {
            calls += 1;
            assert_eq!(calls, 1, "only response_too_large is retryable");
            let wire = executor::wire_request("cortexkit/aft", request).unwrap();
            executor::decode_reply(&wire, &json!({"isError":true,"error":{
                "code":"repository_not_visible","transmission":"not_sent","message":"response_too_large"
            }}))
        },
        &mut output,
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.status(), 86);
    assert_eq!(
        error.message("bot"),
        "repository is not visible to the scoped bot; the read was not sent: response_too_large"
    );
    assert!(output.is_empty());
}

#[test]
fn review_search_paging_keeps_size_and_trims_without_duplicate_rows() {
    for verb in ["code", "issues"] {
        let plan = planned(&["search", verb, "needle", "--limit", "150", "--json", "url"]);
        let mut calls = 0;
        let mut output = Vec::new();
        render::run(
            &plan,
            &mut |request| {
                calls += 1;
                let ReadRequest::Search { page, per_page, .. } = request else {
                    panic!("not a search")
                };
                let start = (page - 1) * per_page;
                Ok(ReadReply::Search(read_contract::SearchReply {
                    total_count: 300,
                    incomplete_results: false,
                    items: (start..start + per_page)
                        .map(|id| json!({"html_url":format!("https://github.com/check/{id}")}))
                        .collect(),
                    next_page: Some(page + 1),
                }))
            },
            &mut output,
        )
        .unwrap();
        let rows: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            rows,
            json!((0..150)
                .map(|id| json!({"url":format!("https://github.com/check/{id}")}))
                .collect::<Vec<_>>()),
            "{verb}"
        );
        assert_eq!(calls, 2);
    }
}

#[test]
fn review_checks_include_failure_or_pending_status_from_later_page() {
    for (state, expected) in [("failure", 1), ("pending", 8)] {
        let plan = planned(&["pr", "checks", "42", "--json", "name,bucket"]);
        let mut calls = 0;
        let mut output = Vec::new();
        let status = render::run(
            &plan,
            &mut |request| {
                calls += 1;
                let ReadRequest::Get { path, .. } = request else {
                    panic!("not a GET")
                };
                match calls {
                    1 => Ok(reply(json!({"head":{"sha":"abc"}}))),
                    2 => Ok(reply(json!({"check_runs":[]}))),
                    3 => Ok(ReadReply::Get(GetReply {
                        status: 200,
                        body: json!({"statuses":[{"context":"first","state":"success"}]}),
                        next_page: Some(2),
                    })),
                    4 => {
                        assert!(
                            path.ends_with("/commits/abc/status?per_page=100&page=2"),
                            "{path}"
                        );
                        Ok(reply(
                            json!({"statuses":[{"context":"later","state":state}]}),
                        ))
                    }
                    _ => panic!("unexpected request"),
                }
            },
            &mut output,
        )
        .unwrap();
        assert_eq!(status, expected, "lost page 2 {state} status");
        let rows: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[1]["name"], "later");
        assert_eq!(calls, 4);
    }
}

#[test]
fn review_failed_log_whole_job_fallback_does_not_infer_from_precise_timestamps() {
    let plan = planned(&["run", "view", "8", "--log-failed"]);
    let log = b"2026-10-19T10:00:02.1000000Z passing\n2026-10-19T10:00:02.2000000Z boundary failure\n2026-10-19T10:00:02.3000000Z failure\n2026-10-19T10:00:02.4000000Z after failure\n";
    let mut output = Vec::new();
    render::run(&plan, &mut |request| match request {
        ReadRequest::Get { .. } => Ok(reply(json!({"jobs":[{"id":42,"name":"build","conclusion":"failure","steps":[
            {"name":"setup","started_at":"2026-10-19T10:00:02Z","completed_at":"2026-10-19T10:00:02.2Z","conclusion":"success"},
            {"name":"test","started_at":"2026-10-19T10:00:02.20Z","completed_at":"2026-10-19T10:00:02.4Z","conclusion":"failure"},
            {"name":"cleanup","started_at":"2026-10-19T10:00:02.400Z","completed_at":"2026-10-19T10:00:03Z","conclusion":"success"}
        ]}]}))),
        ReadRequest::JobLog { range: Some(range), .. } => {
            let start = range.offset as usize;
            let end = (start + 13).min(log.len());
            Ok(log_reply(&log[start..end], range.offset, log.len() as u64))
        }
        _ => panic!("unexpected request"),
    }, &mut output).unwrap();
    assert_eq!(String::from_utf8(output).unwrap(), "build\tUNKNOWN STEP\t2026-10-19T10:00:02.1000000Z passing\nbuild\tUNKNOWN STEP\t2026-10-19T10:00:02.2000000Z boundary failure\nbuild\tUNKNOWN STEP\t2026-10-19T10:00:02.3000000Z failure\nbuild\tUNKNOWN STEP\t2026-10-19T10:00:02.4000000Z after failure\n");
}

#[test]
fn review_named_branch_and_release_tag_allow_encoded_slashes() {
    let (value, _, status) = run_json(
        &["release", "view", "release/v1", "--json", "tagName"],
        vec![json!({"tag_name":"release/v1"})],
    );
    assert_eq!(status, 0);
    assert_eq!(value["tagName"], "release/v1");
    let (value, _, status) = run_json(
        &["pr", "checks", "42", "--required", "--json", "name"],
        vec![
            json!({"head":{"sha":"abc"},"base":{"ref":"release/1.x"}}),
            json!({"check_runs":[]}),
            json!({"statuses":[{"context":"CI","state":"success"}]}),
            json!({"contexts":["CI"]}),
        ],
    );
    assert_eq!(status, 0);
    assert_eq!(value, json!([{"name":"CI"}]));
}

#[test]
fn v20_api_pagination_follows_integer_pages_without_changing_repository() {
    let plan = planned(&[
        "api",
        "repos/cortexkit/aft/issues?per_page=5",
        "--paginate",
        "--slurp",
    ]);
    let mut calls = Vec::new();
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |request| {
            calls.push(request.clone());
            Ok(ReadReply::Get(GetReply {
                status: 200,
                body: json!([calls.len()]),
                next_page: (calls.len() == 1).then_some(2),
            }))
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(output, b"[[1],[2]]\n");
    assert_eq!(
        calls[1],
        ReadRequest::Get {
            path: "/repos/cortexkit/aft/issues?page=2&per_page=5".into(),
            accept: None
        }
    );
    let error = render::run(
        &plan,
        &mut |_| {
            Ok(ReadReply::Get(GetReply {
                status: 200,
                body: json!([]),
                next_page: Some(1),
            }))
        },
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
}

#[test]
fn v20_missing_ticket_refuses_without_delegation_or_credentials() {
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::ZERO,
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let error = execute_read(
        &context,
        &ReadRequest::Get {
            path: "/repos/cortexkit/aft/issues".into(),
            accept: None,
        },
    )
    .unwrap_err();
    assert!(error.message("aft-bot").contains("no live command ticket"));
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
}

#[test]
fn v20_status_records_the_last_lookup_outcome_and_reason() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    let _lock = crate::test_env::process_env_lock();
    let dir = tempfile::tempdir().unwrap();
    let paths = StatePaths::from_root(dir.path().to_path_buf());
    crate::gh_shim::tests::connect_bots(&paths, &manifest());
    for (result, outcome, reason) in [
        (Ok(Some(true)), "worker", Value::Null),
        (Ok(Some(false)), "head", Value::Null),
        (
            Ok(None),
            "unscoped",
            json!("no authenticated scoped command session"),
        ),
        (
            Err("daemon offline".into()),
            "unavailable",
            json!("daemon offline"),
        ),
    ] {
        record_lookup(&paths, &result);
        let value = serde_json::to_value(last_lookup(&paths).unwrap()).unwrap();
        assert_eq!(value["outcome"], outcome);
        assert_eq!(value["reason"], reason);
        let status: Value =
            serde_json::from_str(&render_self_report(&paths, false).unwrap()).unwrap();
        assert_eq!(status["last_read_lookup"], value);
    }
}

#[test]
fn v20_native_modifiers_are_not_silently_ignored() {
    for raw in [
        vec!["pr", "diff", "42", "--color", "always"],
        vec!["workflow", "view", "ci.yml", "--ref", "main"],
        vec!["pr", "list", "--author", "@me"],
    ] {
        let plan = plan(&args(&raw), "cortexkit/aft");
        if raw[0] == "pr" && raw[1] == "list" {
            assert!(render::run(
                &plan.unwrap(),
                &mut |_| panic!("@me must refuse before a request"),
                &mut Vec::new()
            )
            .is_err());
        } else {
            assert!(plan.is_err(), "{raw:?}");
        }
    }
    let (value, requests, _) = run_json(
        &[
            "run",
            "list",
            "--workflow",
            "old.yml",
            "--all",
            "--json",
            "databaseId",
        ],
        vec![
            json!({"id":8,"state":"disabled_manually"}),
            json!({"workflow_runs":[{"id":9}]}),
        ],
    );
    assert_eq!(value, json!([{"databaseId":9}]));
    assert!(
        matches!(&requests[1], ReadRequest::Get { path, .. } if path.starts_with("/repos/cortexkit/aft/actions/workflows/8/runs?"))
    );
    let plan = planned(&["run", "view", "42", "--verbose"]);
    let mut responses = vec![json!({"id":42}), json!({"jobs":[{"id":8,"name":"build","steps":[{"name":"test step","conclusion":"success"}]}]})].into_iter();
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |_| Ok(reply(responses.next().unwrap())),
        &mut output,
    )
    .unwrap();
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("  success test step\n"));
    let (value, _, _) = run_json(
        &["pr", "checks", "42", "--json", "event,workflow"],
        vec![
            json!({"head":{"sha":"abc"}}),
            json!({"check_runs":[{"app":{"slug":"github-actions"},"check_suite":{"id":7}}]}),
            json!({"statuses":[]}),
            json!({"workflow_runs":[{"event":"pull_request","name":"CI"}]}),
        ],
    );
    assert_eq!(value, json!([{"event":"pull_request","workflow":"CI"}]));
}

#[test]
fn v20_rest_backed_json_preserves_native_aliases() {
    let (value, _, _) = run_json(
        &["run", "list", "--json", "startedAt"],
        vec![json!({"workflow_runs":[{"id":9,"run_started_at":"2026-10-19T12:00:00Z"}]})],
    );
    assert_eq!(value, json!([{"startedAt":"2026-10-19T12:00:00Z"}]));

    let (value, _, _) = run_json(
        &["release", "view", "v1", "--json", "author"],
        vec![json!({"author":{"node_id":"user-id","login":"bot","type":"Bot"}})],
    );
    assert_eq!(value["author"]["id"], "user-id");
    assert_eq!(value["author"]["is_bot"], true);
    let (value, _, _) = run_json(
        &["pr", "view", "42", "--json", "files"],
        vec![
            json!({"number":42}),
            json!([{"filename":"src/lib.rs","additions":2,"deletions":1}]),
        ],
    );
    assert_eq!(value["files"][0]["path"], "src/lib.rs");
}

#[test]
fn merge_commit_is_null_until_the_pull_request_is_merged() {
    // A reply GitHub gave for an open pull request, which names a test merge.
    let recorded: Value = serde_json::from_str(include_str!(
        "../../fixtures/gh_shim/workflow-approval-replies.json"
    ))
    .unwrap();
    let open = recorded["pull"].clone();
    let sha = open["merge_commit_sha"].clone();
    assert_eq!(open["state"], "open");
    assert!(sha.is_string());
    let mut closed = open.clone();
    closed["state"] = json!("closed");
    closed["merged"] = json!(false);
    closed["merged_at"] = Value::Null;
    let mut merged = closed.clone();
    merged["merged"] = json!(true);
    let mut merged_at = closed.clone();
    merged_at["merged_at"] = json!("2026-10-19T12:00:00Z");

    for (row, state, commit) in [
        (open, "OPEN", Value::Null),
        (closed, "CLOSED", Value::Null),
        (merged, "MERGED", json!({"oid": sha})),
        (merged_at, "MERGED", json!({"oid": sha})),
    ] {
        let expected = json!({"state": state, "mergeCommit": commit});
        let (view, _, _) = run_json(
            &["pr", "view", "2013", "--json", "state,mergeCommit"],
            vec![row.clone()],
        );
        assert_eq!(view, expected);

        let plan = planned(&[
            "pr",
            "list",
            "--state",
            "all",
            "--json",
            "state,mergeCommit",
        ]);
        let mut output = Vec::new();
        render::run(
            &plan,
            &mut |request| match request {
                ReadRequest::Search { .. } => Ok(search_reply(vec![json!({"number": 2013})])),
                _ => Ok(reply(row.clone())),
            },
            &mut output,
        )
        .unwrap();
        let list: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(list, json!([expected]));
    }
}

#[test]
fn rest_members_with_another_meaning_do_not_answer_for_gh_fields() {
    // A release asset's REST `url` is its API address, not its download.
    let (value, _, _) = run_json(
        &["release", "view", "v1", "--json", "assets"],
        vec![json!({"assets": [{
            "id": 5,
            "node_id": "RA_5",
            "name": "aft.zip",
            "url": "https://api.github.com/repos/cortexkit/aft/releases/assets/5",
            "browser_download_url": "https://github.com/cortexkit/aft/releases/download/v1/aft.zip",
        }]})],
    );
    let asset = &value["assets"][0];
    assert_eq!(
        asset["url"],
        "https://github.com/cortexkit/aft/releases/download/v1/aft.zip"
    );
    assert_eq!(
        asset["apiUrl"],
        "https://api.github.com/repos/cortexkit/aft/releases/assets/5"
    );
    assert_eq!(asset["id"], "RA_5");

    // A check's `html_url` is GitHub's page, not the page of the service that ran it.
    let (value, _, _) = run_json(
        &["pr", "checks", "42", "--json", "name,link"],
        vec![
            json!({"head":{"sha":"abc"}}),
            json!({"check_runs":[
                {"name":"external","html_url":"https://github.com/check/7","details_url":"https://ci.example/7"},
                {"name":"no page","html_url":"https://github.com/check/8","details_url":null},
            ]}),
            json!({"statuses":[{"context":"status","state":"success","target_url":"https://ci.example/9"}]}),
        ],
    );
    assert_eq!(
        value,
        json!([
            {"name":"external","link":"https://ci.example/7"},
            {"name":"no page","link":"https://github.com/check/8"},
            {"name":"status","link":"https://ci.example/9"},
        ])
    );

    // REST's numeric `id` is the database ID; gh's `id` is the node ID.
    let (value, _, _) = run_json(
        &["issue", "view", "42", "--json", "labels"],
        vec![json!({"number":42,"labels":[{"id":7,"node_id":"LA_7","name":"bug"}]})],
    );
    assert_eq!(value["labels"][0]["id"], "LA_7");
    assert_eq!(value["labels"][0]["name"], "bug");
    let (value, _, _) = run_json(
        &["repo", "view", "--json", "parent"],
        vec![json!({"parent":{"id":7,"node_id":"R_7","name":"aft"}})],
    );
    assert_eq!(value["parent"]["id"], "R_7");
    assert_eq!(value["parent"]["name"], "aft");
}

#[test]
fn searched_pull_requests_report_that_they_were_merged() {
    let plan = planned(&[
        "search",
        "issues",
        "fix",
        "--include-prs",
        "--json",
        "number,state",
    ]);
    let mut output = Vec::new();
    render::run(
        &plan,
        &mut |_| {
            Ok(search_reply(vec![
                json!({"number":1,"state":"closed","pull_request":{"merged_at":"2026-10-19T12:00:00Z"}}),
                json!({"number":2,"state":"closed","pull_request":{"merged_at":null}}),
                json!({"number":3,"state":"open"}),
            ]))
        },
        &mut output,
    )
    .unwrap();
    let rows: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        rows,
        json!([
            {"number":1,"state":"MERGED"},
            {"number":2,"state":"CLOSED"},
            {"number":3,"state":"OPEN"},
        ])
    );
}

#[test]
fn v20_executor_uses_pinned_plexus_repo_get_request_and_success() {
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "not-sent-as-identity".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: Some("test-ticket".into()),
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(1),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let request = ReadRequest::Get {
        path: "/repos/cortexkit/aft/pulls/7/files?a=b&per_page=10".into(),
        accept: None,
    };
    let mut calls = Vec::new();
    let _result = execute_read_with(&context, &request, &mut |request| {
        calls.push(request.clone());
        Ok(json!({"result":{"status":200,"body":[{"filename":"src/lib.rs"}],"next_page":2},"content":[{"type":"text","text":"never parse this field"}],"isError":false,"structuredContent":{"status":200,"body":[{"filename":"src/lib.rs"}],"next_page":2}}))
    }).expect("draft github_read success must be decoded");
    assert_eq!(
        calls,
        vec![
            json!({"action":"github.repo.get","repository":"cortexkit/aft","args":{"path":"pulls/7/files","query":{"a":"b","per_page":"10"},"accept":"application/vnd.github+json"}})
        ]
    );
}

#[test]
fn audit_candidate_excludes_payloads_methods_graphql_and_malformed_argv() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    let _lock = crate::test_env::process_env_lock();
    let manifest = manifest();
    for suffix in [
        vec!["-f", "a=b"],
        vec!["-F", "a=b"],
        vec!["--field=a=b"],
        vec!["--raw-field", "a=b"],
        vec!["--input", "f"],
        vec!["--input=f"],
        vec!["-X", "POST"],
        vec!["-X", "GET", "-f", "a=b"],
        vec!["-XPOST", "-XGET"],
        vec!["--method"],
        vec!["--unknown"],
    ] {
        let mut raw = vec!["api", "repos/cortexkit/aft/issues"];
        raw.extend(suffix);
        assert!(!candidate(&args(&raw), &manifest, "linux"), "{raw:?}");
    }
    for endpoint in [
        "graphql",
        "GRAPHQL",
        "/GraphQL",
        "/graphql/",
        "https://api.github.com/GRAPHQL",
    ] {
        assert!(
            !candidate(&args(&["api", endpoint]), &manifest, "linux"),
            "{endpoint}"
        );
    }
    assert!(candidate(
        &args(&["api", "-X", "GET", "repos/cortexkit/aft/issues"]),
        &manifest,
        "linux"
    ));
    // Invalid read targets still reach read planning, not ambient gh passthrough.
    assert!(candidate(
        &args(&["api", "https://evil.example/repos/cortexkit/aft/issues"]),
        &manifest,
        "linux"
    ));
}

#[cfg(unix)]
#[test]
fn audit_candidate_rejects_non_utf8_native_arguments() {
    use std::os::unix::ffi::OsStringExt;
    let _lock = crate::test_env::process_env_lock();
    let manifest = manifest();
    for mut argv in [
        args(&["run", "view", "7"]),
        args(&["api", "-X", "POST", "repos/cortexkit/aft/issues"]),
    ] {
        argv.push(OsString::from_vec(vec![0xff]));
        assert!(!candidate(&argv, &manifest, "linux"));
    }
}

#[test]
fn audit_authorization_header_guard_has_a_discriminating_accept_value() {
    let error = plan(
        &args(&[
            "api",
            "repos/cortexkit/aft/pulls/7",
            "-H",
            "Authorization: application/vnd.github.diff",
        ]),
        "cortexkit/aft",
    )
    .unwrap_err();
    assert!(error.contains("only an Accept"), "{error}");
    assert!(plan(
        &args(&[
            "api",
            "repos/cortexkit/aft/pulls/7",
            "-H",
            "Accept: application/vnd.github.diff"
        ]),
        "cortexkit/aft"
    )
    .is_ok());
}

#[test]
fn audit_jq_child_receives_no_operator_credential_environment() {
    let _lock = crate::test_env::process_env_lock();
    let key = "GH_TOKEN";
    let old = std::env::var_os(key);
    std::env::set_var(key, "not-a-real-token");
    let mut output = Vec::new();
    let result = render::run(
        &planned(&["api", "repos/cortexkit/aft/issues", "--jq", "env"]),
        &mut |_| Ok(reply(json!([]))),
        &mut output,
    );
    match old {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
    }
    result.unwrap();
    let environment = serde_json::from_slice::<Value>(&output).unwrap();
    #[cfg(windows)]
    let environment = {
        let mut environment = environment;
        // Windows can set this architecture marker for emulated jq processes.
        // It is not a credential, and AFT does not pass it to jq.
        environment
            .as_object_mut()
            .expect("jq env must return an object")
            .remove("PROCESSOR_ARCHITECTURE");
        environment
    };
    #[cfg(windows)]
    let expected = json!({
        "SystemRoot": std::env::var("SystemRoot").expect("Windows SystemRoot"),
        "WINDIR": std::env::var("WINDIR").expect("Windows WINDIR"),
    });
    #[cfg(not(windows))]
    let expected = json!({});
    assert_eq!(environment, expected);
    assert!(environment.get("GH_TOKEN").is_none());
}

#[test]
fn audit_checkout_binding_cannot_be_retargeted_by_repo_flag() {
    let _lock = crate::test_env::process_env_lock();
    let dir = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "--quiet"])
        .arg(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/cortexkit/aft.git"
        ])
        .status()
        .unwrap()
        .success());
    let manifest = manifest();
    assert!(manifest.bindings.contains_key("cortexkit/common-auth"));
    let old = std::env::var_os("GH_REPO");
    std::env::set_var("GH_REPO", "cortexkit/aft");
    let denied = ticket_bound_repository(
        &args(&["repo", "view", "--repo", "cortexkit/common-auth"]),
        &manifest,
        "cortexkit/aft",
    );
    let control = ticket_bound_repository(
        &args(&["repo", "view", "--repo", "cortexkit/aft"]),
        &manifest,
        "cortexkit/aft",
    );
    match old {
        Some(value) => std::env::set_var("GH_REPO", value),
        None => std::env::remove_var("GH_REPO"),
    }
    assert!(control.is_ok());
    assert!(denied.is_err());
}

#[test]
fn audit_checkout_binding_cannot_be_retargeted_by_gh_repo() {
    let _lock = crate::test_env::process_env_lock();
    let dir = tempfile::tempdir().unwrap();
    assert!(Command::new("git")
        .args(["init", "--quiet"])
        .arg(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .arg("-C")
        .arg(dir.path())
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/cortexkit/aft.git"
        ])
        .status()
        .unwrap()
        .success());
    let old = std::env::var_os("GH_REPO");
    std::env::set_var("GH_REPO", "cortexkit/common-auth");
    let result = ticket_bound_repository(&args(&["repo", "view"]), &manifest(), "cortexkit/aft");
    std::env::set_var("GH_REPO", "cortexkit/aft");
    let control = ticket_bound_repository(&args(&["repo", "view"]), &manifest(), "cortexkit/aft");
    match old {
        Some(value) => std::env::set_var("GH_REPO", value),
        None => std::env::remove_var("GH_REPO"),
    }
    assert!(control.is_ok());
    assert!(result.is_err());
}

#[test]
fn audit_search_repository_json_is_refused_before_any_result_relabeling() {
    for verb in ["code", "issues"] {
        let error = plan(
            &args(&["search", verb, "needle", "--json", "repository"]),
            "cortexkit/aft",
        )
        .unwrap_err();
        assert!(error.contains("repository"), "{error}");
        assert!(plan(
            &args(&["search", verb, "needle", "--json", "url"]),
            "cortexkit/aft"
        )
        .is_ok());
    }
}

#[test]
fn v20_broker_t7_worker_discovery_never_loads_general_connection() {
    let _lock = crate::test_env::process_env_lock();
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("cortexkit");
    std::fs::create_dir_all(&config).unwrap();
    let connection = root.path().join("general-connection.json");
    std::fs::write(&connection, "not-a-real-general-credential").unwrap();
    std::fs::write(
        config.join("aft.jsonc"),
        serde_json::to_vec(&json!({"subc":{"connection_file":connection}})).unwrap(),
    )
    .unwrap();
    let changes = [
        (
            "XDG_CONFIG_HOME",
            root.path().to_string_lossy().into_owned(),
        ),
        ("AFT_GH_SHIM_WORKER", "1".into()),
        ("AFT_GH_SHIM_TICKET", "outer-command-ticket".into()),
        (
            "AFT_GH_READ_SOCKET",
            root.path().join("broker.sock").display().to_string(),
        ),
        (
            "AFT_GH_READ_CAPABILITY_FILE",
            root.path().join("capability").display().to_string(),
        ),
    ];
    let saved: Vec<_> = changes
        .iter()
        .map(|(key, _)| (*key, std::env::var_os(key)))
        .collect();
    for (key, value) in &changes {
        std::env::set_var(key, value);
    }
    let context = RelayContext::from_process();
    for (key, value) in saved {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
    assert!(context.worker_broker.is_some());
    assert!(
        context.ticket.is_none(),
        "a worker must never retain the general relay ticket"
    );
    assert!(
        context.connection_file.is_none(),
        "a worker must never discover the general daemon credential"
    );
}

#[cfg(unix)]
#[test]
fn v20_worker_lookup_failures_keep_cause_and_plain_reads_recover() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    use crate::gh_shim::tests::ScopedTestEnvVar;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let _state = crate::test_env::gh_shim_state_guard();
    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("broker.sock");
    let capability = root.path().join("capability");
    fs::write(&capability, "0123456789abcdef0123456789abcdef").unwrap();
    let _socket = ScopedTestEnvVar::set(crate::gh_shim_worker_broker::SOCKET_ENV, socket.to_str());
    let _capability = ScopedTestEnvVar::set(
        crate::gh_shim_worker_broker::CAPABILITY_FILE_ENV,
        capability.to_str(),
    );
    let _repo = ScopedTestEnvVar::set("GH_REPO", None);
    let _bypass = ScopedTestEnvVar::set("GH_SHIM_BYPASS", None);
    let paths = StatePaths::from_process();
    crate::gh_shim::tests::connect_bots(&paths, &manifest());

    let context =
        json!({"status":"ok","data":{"worker":true,"head":false,"repository":"cortexkit/aft"}});
    let busy = "gh read refused: too many gh commands are running at once in this shell. Retry in 1 second, or run fewer in parallel.";
    let rate = "gh read refused: more than 30 gh reads in one second. Retry in 1 second.";
    let refused = |code: &str, message: &str| json!({"status":"error","data":{"refusal_code":code,"stage":"worker_broker","message":message}});
    let get = |body: Value| json!({"status":"ok","data":{"result":{"status":200,"body":body,"next_page":null}}});
    let replies = vec![
        ("gh_shim.session_context", refused("broker_busy", busy)),
        (
            "gh_shim.session_context",
            refused("request_rate_exceeded", rate),
        ),
        ("gh_shim.session_context", context.clone()),
        ("gh_shim.read_request", get(json!({"id":42793233115u64}))),
        ("gh_shim.read_request", get(json!({"jobs":[]}))),
        ("gh_shim.session_context", refused("broker_busy", busy)),
        ("gh_shim.session_context", context.clone()),
        (
            "gh_shim.read_request",
            get(json!({"number":7,"title":"Title","user":{"login":"author"},"state":"open"})),
        ),
        ("gh_shim.session_context", context),
        (
            "gh_shim.read_request",
            get(json!({"status":"completed","conclusion":"failure"})),
        ),
        (
            "gh_shim.read_request",
            get(json!({"jobs":[{"name":"test","conclusion":"failure"}]})),
        ),
    ];
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let broker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        for (operation, reply) in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "missing {operation}");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            // Darwin can inherit nonblocking mode from the listener. The client
            // may not have written the frame yet when accept returns.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut size = [0; 4];
            stream.read_exact(&mut size).unwrap();
            let mut bytes = vec![0; u32::from_be_bytes(size) as usize];
            stream.read_exact(&mut bytes).unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["operation"]["op"], operation);
            let bytes = serde_json::to_vec(&reply).unwrap();
            stream
                .write_all(&(bytes.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(&bytes).unwrap();
        }
    });
    let run = |raw: &[&str]| {
        run_with(
            &args(raw),
            |_| panic!("worker read reached native gh"),
            identity_for_command,
        )
    };
    let run_args = ["run", "view", "42793233115", "--json", "jobs"];
    let issue_args = [
        "issue",
        "view",
        "7",
        "--repo",
        "cortexkit/aft",
        "--json",
        "title,author,state",
    ];
    for (raw, expected) in [(&run_args[..], busy), (&run_args[..], rate)] {
        let (_capture, lines) = capture_refusals_for_test();
        assert_eq!(run(raw), REFUSAL_EXIT_STATUS);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![refusal_line(
                RefusalCode::GovernanceUnavailable,
                &format!("gh read failed: {expected}")
            )]
        );
    }
    let (_capture, lines) = capture_refusals_for_test();
    assert_eq!(
        run(&run_args),
        0,
        "a plain run read must recover without --repo: {:?}",
        lines.lock().unwrap()
    );
    assert_eq!(run(&issue_args), REFUSAL_EXIT_STATUS);
    assert_eq!(
        *lines.lock().unwrap(),
        vec![refusal_line(
            RefusalCode::GovernanceUnavailable,
            &format!("gh read failed: {busy}")
        )]
    );
    assert_eq!(
        run(&issue_args),
        0,
        "an explicit repository read must also recover"
    );
    lines.lock().unwrap().clear();
    assert_eq!(
        run(&[
            "run",
            "watch",
            "43863185628",
            "-R",
            "cortexkit/aft",
            "--exit-status"
        ]),
        1
    );
    assert!(
        lines.lock().unwrap().is_empty(),
        "watch must use the worker read path, not a native-gh refusal"
    );
    broker.join().unwrap();
}

#[test]
fn v20_watch_polls_status_then_reports_conclusion_and_failed_jobs() {
    let plan = planned(&[
        "run",
        "watch",
        "43863185628",
        "--exit-status",
        "--interval",
        "3",
    ]);
    let mut replies = vec![
        json!({"status":"queued","conclusion":null}),
        json!({"status":"in_progress","conclusion":null}),
        json!({"status":"completed","conclusion":"failure"}),
        json!({"jobs":[{"name":"build","conclusion":"success"},{"name":"unit tests","conclusion":"failure"}]}),
    ].into_iter();
    let mut requests = Vec::new();
    let mut sleeps = Vec::new();
    let mut output = Vec::new();
    let status = render::run_with_sleep(
        &plan,
        &mut |request| {
            requests.push(request.clone());
            Ok(reply(
                replies
                    .next()
                    .expect("one request per poll plus final jobs"),
            ))
        },
        &mut output,
        &mut |duration| sleeps.push(duration),
    )
    .unwrap();
    assert_eq!(status, 1);
    assert_eq!(String::from_utf8(output).unwrap(), "43863185628\tqueued\n43863185628\tin_progress\n43863185628\tcompleted\n43863185628\tfailure\nunit tests\tfailure\n");
    assert_eq!(sleeps, vec![Duration::from_secs(10); 2]);
    assert_eq!(
        requests[..3],
        vec![
            ReadRequest::Get {
                path: "/repos/cortexkit/aft/actions/runs/43863185628".into(),
                accept: None
            };
            3
        ]
    );
    assert_eq!(
        requests[3],
        ReadRequest::Get {
            path: "/repos/cortexkit/aft/actions/runs/43863185628/jobs".into(),
            accept: None
        }
    );
    assert!(replies.next().is_none());
}

#[test]
fn v20_watch_interval_exit_codes_and_signed_read_authorization() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    let manifest = manifest();
    assert!(candidate(&args(&["run", "watch", "7"]), &manifest, "linux"));
    let mut no_view = manifest;
    no_view.worker_reads.retain(|row| row.tuple() != "run view");
    assert!(!candidate(&args(&["run", "watch", "7"]), &no_view, "linux"));
    for value in ["0", "-1", "NaN"] {
        assert_eq!(
            plan(
                &args(&["run", "watch", "7", "--interval", value]),
                "cortexkit/aft"
            )
            .unwrap_err(),
            "--interval must be a positive number of seconds"
        );
    }
    for (flags, interval) in [
        (vec![], 10),
        (vec!["--interval", "1"], 10),
        (vec!["-i", "25"], 25),
    ] {
        let mut raw = vec!["run", "watch", "7", "--exit-status"];
        raw.extend(flags);
        for conclusion in [
            "success",
            "neutral",
            "skipped",
            "failure",
            "cancelled",
            "timed_out",
            "action_required",
        ] {
            let mut calls = 0;
            let mut sleeps = Vec::new();
            let result = render::run_with_sleep(
                &planned(&raw),
                &mut |_| {
                    calls += 1;
                    Ok(reply(match calls {
                        1 | 2 => json!({"status":"in_progress","conclusion":null}),
                        3 => json!({"status":"completed","conclusion":conclusion}),
                        4 => json!({"jobs":[]}),
                        _ => panic!("unexpected poll"),
                    }))
                },
                &mut Vec::new(),
                &mut |duration| sleeps.push(duration),
            )
            .unwrap();
            assert_eq!(sleeps, vec![Duration::from_secs(interval); 2]);
            assert_eq!(
                result,
                i32::from(!matches!(conclusion, "success" | "neutral" | "skipped")),
                "{conclusion}"
            );
            assert_eq!(calls, 4);
        }
    }
    let mut responses = [
        json!({"status":"completed","conclusion":"failure"}),
        json!({"jobs":[]}),
    ]
    .into_iter();
    assert_eq!(
        render::run_with_sleep(
            &planned(&["run", "watch", "7"]),
            &mut |_| Ok(reply(responses.next().unwrap())),
            &mut Vec::new(),
            &mut |_| panic!("completed run must not sleep")
        )
        .unwrap(),
        0
    );
}

#[test]
fn v20_worker_download_refusal_names_the_supported_alternative() {
    let _config = crate::gh_shim::user_config::fixture::OptIn::new();
    use crate::gh_shim::tests::ScopedTestEnvVar;
    let _state = crate::test_env::gh_shim_state_guard();
    let _worker = ScopedTestEnvVar::set(crate::gh_shim_ticket::GH_SHIM_WORKER_ENV, Some("1"));
    let paths = StatePaths::from_process();
    for connected in [false, true] {
        if connected {
            crate::gh_shim::tests::connect_bots(&paths, &manifest());
        }
        let (_capture, lines) = capture_refusals_for_test();
        assert_eq!(
            run_with(
                &args(&[
                    "run",
                    "download",
                    "43863185628",
                    "-R",
                    "cortexkit/common-auth",
                    "-D",
                    "artifacts"
                ]),
                |_| panic!("worker download reached native gh"),
                |_, _, _, _| panic!("unsupported downloads must not query the broker"),
            ),
            REFUSAL_EXIT_STATUS
        );
        assert_eq!(*lines.lock().unwrap(), vec![refusal_line(RefusalCode::WorkerNativeGh,
            "gh run download isn't available in worker shells; ask your head agent to download the artifacts")]);
    }
}

fn patterned_bytes(size: usize) -> String {
    let unit = b"diff line \"quoted\" with \\backslash and tab\ttext\n";
    let mut bytes = Vec::with_capacity(size + unit.len());
    while bytes.len() < size {
        bytes.extend_from_slice(unit);
    }
    String::from_utf8(bytes[..size].to_vec()).unwrap()
}

#[test]
fn v20_2_5_mib_rest_reply_prints_exact_body_for_main_agent() {
    let body = patterned_bytes(5 * 1024 * 1024 / 2);
    assert_eq!(body.len(), 2_621_440);
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(30),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let wire_reply = json!({"isError":false,"result":{"status":200,"body":body,"next_page":null}});
    let mut calls = 0;
    let mut output = Vec::new();
    let status = render::run(
        &planned(&["pr", "diff", "285"]),
        &mut |request| {
            calls += 1;
            executor::execute_read_with(&context, request, &mut |_| Ok(wire_reply.clone()))
        },
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert_eq!(calls, 1);
    assert_eq!(output, body.as_bytes(), "printed bytes must equal the body");

    // The renderer's own body check keeps job logs to 1 MiB and names MiB.
    let plan = planned(&["api", "repos/cortexkit/aft/actions/jobs/42/logs"]);
    let big_log = vec![b'a'; read_contract::MAX_JOB_LOG_BYTES as usize + 1];
    let error = render::run(
        &plan,
        &mut |_| Ok(log_reply(&big_log, 0, 3_000_000)),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert_eq!(
        error.message("bot"),
        "governed read reply exceeds the 1 MiB limit"
    );
}

#[cfg(unix)]
#[test]
fn v20_2_5_mib_rest_reply_passes_through_worker_broker_and_caps_hold() {
    let bulk_cap = read_contract::MAX_READ_REPLY_BYTES as usize;
    let log_cap = read_contract::MAX_JOB_LOG_BYTES as usize;
    assert_eq!(bulk_cap, 3 * 1024 * 1024);
    let diff_body = patterned_bytes(5 * 1024 * 1024 / 2);
    let json_body = json!({
        "notes": patterned_bytes(5 * 1024 * 1024 / 2),
        "tag_name": "v1.2.3"
    });
    assert!(serde_json::to_vec(&json_body).unwrap().len() >= 5 * 1024 * 1024 / 2);

    // Legacy-shaped replies also carry content and structuredContent copies to
    // prove the broker drops those duplicates before framing large bodies.
    let diff_result = json!({"status":200,"body":diff_body.clone(),"next_page":null});
    let over_result = json!({"status":200,"body":"x".repeat(bulk_cap + 1),"next_page":null});
    let log_full = "l".repeat(log_cap);
    let log_over = "l".repeat(log_cap + 1);
    let server_data = vec![
        json!({
            "isError": false,
            "result": diff_result,
            "structuredContent": diff_result.clone(),
            "content": [{"type":"text","text": serde_json::to_string(&diff_result).unwrap()}]
        }),
        json!({"isError": false, "result": {"status":200,"body":json_body.clone(),"next_page":null}}),
        json!({"isError": false, "result": over_result}),
        json!({"result": {
            "body": log_over, "offset": 0, "length": log_cap, "total_bytes": log_cap
        }}),
        json!({"result": {
            "body": log_full, "offset": 0, "length": log_cap, "total_bytes": log_cap
        }}),
    ];

    let root = tempfile::tempdir().unwrap();
    let socket_path = root.path().join("broker.sock");
    let capability_file = root.path().join("capability");
    std::fs::write(&capability_file, "0123456789abcdef0123456789abcdef").unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for data in server_data {
                let (std_stream, _) = listener.accept().unwrap();
                std_stream.set_nonblocking(true).unwrap();
                let mut stream = tokio::net::UnixStream::from_std(std_stream).unwrap();
                let request_bytes = crate::gh_shim_worker_broker::read_frame(
                    &mut stream,
                    crate::gh_shim_worker_broker::MAX_FRAME,
                )
                .await
                .unwrap();
                let envelope = crate::gh_shim_worker_broker::decode(&request_bytes).unwrap();
                let body_cap =
                    crate::gh_shim_worker_broker::operation_reply_body_cap(&envelope.operation);
                crate::gh_shim_worker_broker::write_reply(
                    &mut stream,
                    crate::gh_shim_relay::RelayReply { ok: true, data },
                    body_cap,
                )
                .await
                .unwrap();
            }
        });
    });

    let client = crate::gh_shim_worker_broker::Client {
        socket: socket_path,
        capability_file,
    };
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let relay = RelayContext {
        worker_broker: Some(Ok(client)),
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(30),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };

    // 1. A 2.5 MiB REST diff reply passes through the worker broker and prints exactly.
    let mut printed = Vec::new();
    let status = render::run(
        &planned(&["pr", "diff", "285"]),
        &mut |request| execute_read(&context, request),
        &mut printed,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert_eq!(printed, diff_body.as_bytes());

    // 2. A 2.5 MiB JSON REST reply (non-string body) also passes through intact.
    let json_reply = execute_read(
        &context,
        &ReadRequest::Get {
            path: "/repos/cortexkit/aft/releases".into(),
            accept: None,
        },
    )
    .unwrap();
    let ReadReply::Get(json_reply) = json_reply else {
        panic!("expected a GET reply");
    };
    assert_eq!(json_reply.body, json_body);

    // 3. A 3 MiB + 1 bulk body is refused with response_too_large and the numbers.
    let mut over_output = Vec::new();
    let error = render::run(
        &planned(&["pr", "diff", "285"]),
        &mut |request| execute_read(&context, request),
        &mut over_output,
    )
    .unwrap_err();
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
    let text = error.message("bot");
    assert!(text.contains("response_too_large"), "{text}");
    assert!(text.contains("3145729"), "{text}");
    assert!(text.contains("3145728"), "{text}");
    assert!(text.contains("(3 MiB)"), "{text}");
    assert!(over_output.is_empty());

    // 4. A job log over 1 MiB is still refused through the worker broker.
    let log_read = |range: Option<ByteRange>| ReadRequest::JobLog { job_id: 42, range };
    let error = execute_read(
        &context,
        &log_read(Some(ByteRange {
            offset: 0,
            length: log_cap as u64,
        })),
    )
    .unwrap_err();
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
    let text = error.message("bot");
    assert!(text.contains("response_too_large"), "{text}");
    assert!(text.contains("1048577"), "{text}");
    assert!(text.contains("1048576"), "{text}");
    assert!(text.contains("(1 MiB)"), "{text}");

    // 5. A job log window of exactly 1 MiB still passes.
    let log_reply = execute_read(
        &context,
        &log_read(Some(ByteRange {
            offset: 0,
            length: log_cap as u64,
        })),
    )
    .unwrap();
    let ReadReply::JobLog(log_reply) = log_reply else {
        panic!("expected a job log reply");
    };
    assert_eq!(log_reply.body.len(), log_cap);

    server.join().unwrap();
}

struct LoopbackRelay {
    _daemon: relay_client::tests::FakeRelayDaemon,
    _dir: tempfile::TempDir,
}

fn loopback_relay(
    handler: std::sync::Arc<dyn Fn(&Value) -> (bool, Value) + Send + Sync>,
) -> (LoopbackRelay, RelayContext) {
    let daemon = relay_client::tests::FakeRelayDaemon::spawn_with_frame_choice(handler);
    let dir = tempfile::tempdir().unwrap();
    let connection_file = dir.path().join("connection.json");
    daemon.write_connection_file(&connection_file);
    let relay = RelayContext {
        worker_broker: None,
        connection_file: Some(connection_file),
        ticket: Some("opaque-command-ticket".into()),
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(20),
    };
    (
        LoopbackRelay {
            _daemon: daemon,
            _dir: dir,
        },
        relay,
    )
}

/// Matches aft-subc's `transport_limit_message` for an oversized encoded reply.
fn daemon_transport_limit_message(encoded_len: usize) -> String {
    // CLIENT_REPLY_BODY_LIMIT is MAX_DELIVERED_FRAME_LEN (4 MiB) minus HEADER_LEN (21).
    let max_body_len: usize = 4 * 1024 * 1024 - 21;
    let mib = max_body_len.div_ceil(1024 * 1024).max(1);
    format!(
        "tool response serialized to {encoded_len} bytes, exceeding the daemon transport limit of {max_body_len} bytes; re-run with a narrower range, a smaller limit, or offset+limit paging; output over {mib} MiB cannot cross the daemon transport"
    )
}

#[test]
fn v20_plain_2_9_mib_body_under_transport_limit_passes_main_agent() {
    let body = "a".repeat(29 * 1024 * 1024 / 10); // 2.9 MiB
    assert!(body.len() < read_contract::MAX_READ_REPLY_BYTES as usize);
    let control_envelope = json!({
        "op": crate::gh_shim_relay::READ_REQUEST_OPERATION,
        "status": "ok",
        "data": {"isError": false, "result": {"status": 200, "body": body, "next_page": null}}
    });
    assert!(serde_json::to_vec(&control_envelope).unwrap().len() < 4 * 1024 * 1024 - 21);
    drop(control_envelope);
    let expected = body.clone();
    let (_relay_daemon, relay) = loopback_relay(std::sync::Arc::new(move |_| {
        (
            false,
            json!({"op":crate::gh_shim_relay::READ_REQUEST_OPERATION,"status":"ok","data":{
                "isError": false,
                "result": {"status":200,"body":body,"next_page":null}
            }}),
        )
    }));
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let reply = execute_read(
        &context,
        &ReadRequest::Get {
            path: "/repos/cortexkit/aft/pulls/285".into(),
            accept: Some("diff".into()),
        },
    )
    .unwrap();
    assert_eq!(reply.bytes().unwrap(), expected.as_bytes());
}

#[test]
fn v20_encoded_over_limit_transport_refusal_is_narrowable_response_too_large() {
    // A 2.9 MiB body is under the 3 MiB body cap, but JSON escaping quotes or
    // control bytes pushes its encoded reply past the daemon's 4 MiB delivery
    // limit, so the daemon answers with a response_too_large Error frame.
    for fill in ['"', '\0'] {
        let body = fill.to_string().repeat(29 * 1024 * 1024 / 10);
        assert!(body.len() < read_contract::MAX_READ_REPLY_BYTES as usize);
        let envelope = json!({
            "op": crate::gh_shim_relay::READ_REQUEST_OPERATION,
            "status": "ok",
            "data": {"isError": false, "result": {"status": 200, "body": body, "next_page": null}}
        });
        let encoded_len = serde_json::to_vec(&envelope).unwrap().len();
        assert!(
            encoded_len > 4 * 1024 * 1024 - 21,
            "{fill:?}: {encoded_len}"
        );

        let message = daemon_transport_limit_message(encoded_len);
        let (_relay_daemon, relay) = loopback_relay(std::sync::Arc::new(move |_| {
            (
                true,
                json!({"code": "response_too_large", "message": message}),
            )
        }));
        let binding = AgentBinding {
            repo: "cortexkit/aft".into(),
            agent_id: "aft-bot".into(),
        };
        let context = ExecutionContext {
            binding: &binding,
            relay: &relay,
        };
        let request = ReadRequest::Get {
            path: "/repos/cortexkit/aft/pulls/285".into(),
            accept: Some("diff".into()),
        };
        let error = execute_read(&context, &request).unwrap_err();
        assert!(
            matches!(error, ReadError::ResponseTooLarge(_)),
            "{fill:?}: {error:?}"
        );
        assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        let text = error.message("aft-bot");
        assert!(text.contains("narrow the request"), "{fill:?}: {text}");
        assert!(text.contains(&encoded_len.to_string()), "{fill:?}: {text}");
        assert!(!text.contains("malformed"), "{fill:?}: {text}");
        assert!(
            !text.contains("governed read transport failed"),
            "{fill:?}: {text}"
        );

        let mut output = Vec::new();
        let error = render::run(
            &planned(&["pr", "diff", "285"]),
            &mut |request| execute_read(&context, request),
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        let text = error.message("aft-bot");
        assert!(text.contains("narrow the request"), "{fill:?}: {text}");
        assert!(!text.contains("malformed"), "{fill:?}: {text}");
        assert!(output.is_empty());
    }
}

#[test]
fn v20_encoded_over_limit_transport_refusal_halves_list_page_size() {
    let seen_per_page = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&seen_per_page);
    let (_relay_daemon, relay) = loopback_relay(std::sync::Arc::new(move |body| {
        let per_page = body
            .pointer("/params/request/args/query/per_page")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        seen.lock().unwrap().push(per_page.clone());
        if per_page == "10" {
            // 2.9 MiB of quotes is encoded over 4 MiB, so daemon refused framing.
            let message = daemon_transport_limit_message(6_100_000);
            (
                true,
                json!({"code": "response_too_large", "message": message}),
            )
        } else {
            let runs: Vec<Value> = (0..5).map(|id| json!({"databaseId": id})).collect();
            (
                false,
                json!({"op":crate::gh_shim_relay::READ_REQUEST_OPERATION,"status":"ok","data":{
                    "isError": false,
                    "result": {"status":200,"body":{"workflow_runs": runs},"next_page":null}
                }}),
            )
        }
    }));
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let mut output = Vec::new();
    let status = render::run(
        &planned(&["run", "list", "--limit", "20", "--json", "databaseId"]),
        &mut |request| execute_read(&context, request),
        &mut output,
    )
    .unwrap();
    assert_eq!(status, 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!((0..5)
            .map(|id| json!({"databaseId": id}))
            .collect::<Vec<_>>())
    );
    assert_eq!(seen_per_page.lock().unwrap().join(","), "10,5");
}
