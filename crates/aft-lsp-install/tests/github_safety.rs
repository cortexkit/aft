mod github_fixture;

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aft_lsp_install::cache_paths::{CachePaths, FAILED_FILE};
use aft_lsp_install::github::{GithubInstallOptions, GithubInstaller, GithubOutcome};
use aft_lsp_install::lock::InstallLock;
use aft_lsp_install::tables::{server, Arch, Host, Platform};
use aft_lsp_install::validate::{GithubFailureMarker, GithubMetadata};
use aft_lsp_install::version::VersionCheck;
use chrono::{DateTime, Utc};
use github_fixture::{Fixture, Reply, API, ASSET, UNLISTED};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const HOST: Host = Host {
    platform: Platform::Linux,
    arch: Arch::X64,
};
const REPO: &str = "latex-lsp/texlab";
const LIST: &str = "/repos/latex-lsp/texlab/releases?per_page=30";
const TAG: &str = "/repos/latex-lsp/texlab/releases/tags/v1";
const ASSET_NAME: &str = "texlab-x86_64-linux.tar.gz";
const CAP: usize = 256 * 1024 * 1024;

fn now() -> DateTime<Utc> {
    "2026-01-15T00:00:00Z".parse().unwrap()
}

struct Cache {
    _root: tempfile::TempDir,
    paths: CachePaths,
}

impl Cache {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(root.path());
        Self { _root: root, paths }
    }

    fn archive(&self) -> PathBuf {
        self.paths.github("texlab").join(ASSET_NAME)
    }

    fn assert_clean(&self) {
        assert!(!self.archive().exists(), "partial archive left behind");
        assert!(!aft_lsp_install::digest::sidecar_path(&self.archive()).exists());
        if let Ok(entries) = fs::read_dir(self.paths.github("texlab")) {
            for entry in entries {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with(".staging-"));
                assert!(!name.to_string_lossy().starts_with(".rollback-"));
            }
        }
        assert!(!self.paths.install_lock(REPO).exists());
        assert!(!InstallLock::is_busy(&self.paths, REPO, now()).unwrap());
    }
}

type Attempt = JoinHandle<io::Result<GithubOutcome>>;

fn start(fixture: &Fixture, cache: &Cache, pin: Option<&'static str>) -> Attempt {
    start_with(fixture, cache, pin, None, now, || false, || {})
}

fn start_with(
    fixture: &Fixture,
    cache: &Cache,
    pin: Option<&'static str>,
    token: Option<&str>,
    clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
    cancelled: impl Fn() -> bool + Clone + Send + Sync + 'static,
    before_install: impl FnOnce() + Send + 'static,
) -> Attempt {
    let installer = GithubInstaller::new(fixture.client.clone(), token.map(str::to_owned)).unwrap();
    let paths = cache.paths.clone();
    tokio::spawn(async move {
        installer
            .install(
                &paths,
                server("texlab").unwrap(),
                GithubInstallOptions {
                    host: HOST,
                    pin,
                    grace_days: 7,
                    now: &clock,
                },
                cancelled,
                before_install,
            )
            .await
    })
}

async fn finish(attempt: Attempt) -> io::Result<GithubOutcome> {
    tokio::time::timeout(Duration::from_secs(15), attempt)
        .await
        .expect("install stopped")
        .unwrap()
}

fn failed(result: io::Result<GithubOutcome>, text: &str) {
    match result.unwrap() {
        GithubOutcome::Failed { reason, .. } => assert!(
            reason.contains(text),
            "unexpected install failure: {reason}"
        ),
        other => panic!("expected install failure, got {other:?}"),
    }
}

fn released(size: Option<usize>) -> Vec<u8> {
    release("v1", size, &format!("https://{ASSET}/download"))
}

fn release(tag: &str, size: Option<usize>, url: &str) -> Vec<u8> {
    json!({
        "tag_name": tag,
        "published_at": "2026-01-01T00:00:00Z",
        "assets": [{ "name": ASSET_NAME, "browser_download_url": url, "size": size }],
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
#[should_panic(expected = "HTTP request head exceeds 16 KiB")]
async fn fixture_reports_http_exchange_errors() {
    let mut fixture = Fixture::new().await;
    let send = fixture
        .client
        .get(format!("https://{API}/fixture-probe"))
        .header("x-padding", "a".repeat(16 * 1024))
        .send();
    let _ = tokio::join!(send, fixture.next("/fixture-probe"));
}

#[tokio::test]
async fn five_redirects_succeed_and_the_sixth_is_refused() {
    let mut fixture = Fixture::new().await;
    for redirects in [5, 6] {
        let cache = Cache::new();
        let attempt = start(&fixture, &cache, None);
        fixture.next(LIST).await.respond(Reply::redirect("/hop/1"));
        for hop in 1..=5 {
            let request = fixture.next(&format!("/hop/{hop}")).await;
            if hop < redirects {
                request.respond(Reply::redirect(&format!("/hop/{}", hop + 1)));
            } else {
                request.respond(Reply::ok(b"[]"));
            }
        }
        let result = finish(attempt).await;
        if redirects == 5 {
            assert!(matches!(result.unwrap(), GithubOutcome::Skipped { .. }));
            assert!(cache.paths.version_check(REPO).exists());
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("too many GitHub redirects"));
            assert!(!cache.paths.version_check(REPO).exists());
        }
        fixture.assert_no_request();
        cache.assert_clean();
    }
}

#[tokio::test]
async fn non_allowlisted_redirect_is_never_requested() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let attempt = start(&fixture, &cache, None);
    fixture
        .next(LIST)
        .await
        .respond(Reply::redirect(&format!("https://{UNLISTED}/outside")));
    assert!(finish(attempt)
        .await
        .unwrap_err()
        .to_string()
        .contains("not in the GitHub allowlist"));
    fixture.assert_no_request();
}

#[tokio::test]
async fn token_never_returns_after_leaving_the_api_origin_and_none_never_sends_it() {
    let mut fixture = Fixture::new().await;
    let bare = fixture
        .client
        .get(format!("https://{API}/no-user-agent"))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), reqwest::StatusCode::FORBIDDEN);
    for token in [Some("fixture-token"), None, Some("")] {
        let cache = Cache::new();
        let attempt = start_with(&fixture, &cache, None, token, now, || false, || {});
        let first = fixture.next(LIST).await;
        assert_eq!(first.headers["accept"], "application/vnd.github+json");
        assert_eq!(first.headers["x-github-api-version"], "2022-11-28");
        let expected = token
            .filter(|token| !token.is_empty())
            .map(|token| format!("Bearer {token}"));
        assert_eq!(first.headers.get("authorization"), expected.as_ref());
        first.respond(Reply::redirect(&format!("https://{ASSET}/asset-hop")));
        let second = fixture.next("/asset-hop").await;
        assert!(!second.headers.contains_key("authorization"));
        second.respond(Reply::redirect(&format!("https://{API}/return")));
        let third = fixture.next("/return").await;
        assert!(!third.headers.contains_key("authorization"));
        third.respond(Reply::ok(b"[]"));
        assert!(matches!(
            finish(attempt).await.unwrap(),
            GithubOutcome::Skipped { .. }
        ));
    }
}

#[tokio::test]
async fn declared_oversize_asset_makes_no_download_request() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let attempt = start(&fixture, &cache, Some("v1"));
    fixture
        .next(TAG)
        .await
        .respond(Reply::ok(released(Some(CAP + 1))));
    failed(
        finish(attempt).await,
        "declared GitHub asset exceeds 256 MiB",
    );
    fixture.assert_no_request();
    cache.assert_clean();
}

#[tokio::test]
async fn oversized_content_length_is_refused_before_opening_the_archive_path() {
    let mut fixture = Fixture::new().await;
    for occupied in [false, true] {
        let cache = Cache::new();
        if occupied {
            // create_new would fail on this file if the size check came later.
            fs::create_dir_all(cache.archive().parent().unwrap()).unwrap();
            fs::write(cache.archive(), b"sentinel").unwrap();
        }
        let attempt = start(&fixture, &cache, Some("v1"));
        fixture.next(TAG).await.respond(Reply::ok(released(None)));
        fixture
            .next("/download")
            .await
            .respond(Reply::oversized_header());
        failed(
            finish(attempt).await,
            "GitHub Content-Length exceeds 256 MiB",
        );
        if occupied {
            assert_eq!(fs::read(cache.archive()).unwrap(), b"sentinel");
            fs::remove_file(cache.archive()).unwrap();
        }
        cache.assert_clean();
    }
}

#[tokio::test]
async fn oversized_undeclared_stream_is_refused_and_removed() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let attempt = start(&fixture, &cache, Some("v1"));
    fixture.next(TAG).await.respond(Reply::ok(released(None)));
    fixture
        .next("/download")
        .await
        .respond(Reply::Stream { bytes: CAP + 1 });
    failed(
        finish(attempt).await,
        "streamed GitHub asset exceeds 256 MiB",
    );
    cache.assert_clean();
}

async fn shift_clock(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

fn stall() -> (Reply, oneshot::Receiver<()>, oneshot::Receiver<()>) {
    let (started, sent) = oneshot::channel();
    let (closed, stopped) = oneshot::channel();
    (Reply::Stall { started, closed }, sent, stopped)
}

#[tokio::test]
async fn redirects_and_stalled_bodies_share_the_list_and_tag_deadlines() {
    let mut fixture = Fixture::new().await;
    for (first, budget) in [(LIST, 10), (TAG, 15)] {
        let cache = Cache::new();
        let attempt = start(&fixture, &cache, (first != LIST).then_some("v1"));
        let request = fixture.next(first).await;
        shift_clock(budget - 3).await;
        request.respond(Reply::redirect("/late-body"));
        let (reply, sent, stopped) = stall();
        fixture.next("/late-body").await.respond(reply);
        sent.await.unwrap();
        shift_clock(4).await;
        let result = tokio::time::timeout(Duration::from_secs(1), attempt)
            .await
            .expect("a redirect must not reset the original deadline")
            .unwrap();
        let message = format!("HTTP operation exceeded {budget} s");
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains(&message));
        assert!(!cache.paths.version_check(REPO).exists());
        tokio::time::timeout(Duration::from_secs(1), stopped)
            .await
            .unwrap()
            .unwrap();
        cache.assert_clean();
    }
}

async fn await_downloaded(cache: &Cache, bytes: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fs::metadata(cache.archive()).is_ok_and(|meta| meta.len() == bytes) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the bytes sent so far should be in the partial archive");
}

/// Starts a download that gets one byte every 50 seconds.
async fn trickle(
    fixture: &mut Fixture,
    cache: &Cache,
    body: Vec<u8>,
    seconds: u64,
) -> (Attempt, mpsc::UnboundedSender<usize>) {
    let attempt = start(fixture, cache, Some("v1"));
    fixture.next(TAG).await.respond(Reply::ok(released(None)));
    let (step, steps) = mpsc::unbounded_channel();
    fixture
        .next("/download")
        .await
        .respond(Reply::Paced { body, steps });
    for bytes in 1..=seconds / 50 {
        step.send(1).unwrap();
        await_downloaded(cache, bytes).await;
        shift_clock(50).await;
    }
    (attempt, step)
}

#[cfg(unix)]
#[tokio::test]
async fn a_slow_download_that_keeps_moving_is_installed() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let script = b"#!/bin/sh\ntest \"$1\" = --version\n";
    let body = tar_gz(&[("texlab", tar::EntryType::Regular, "", script)]);
    let (attempt, step) = trickle(&mut fixture, &cache, body, 600).await;
    drop(step);
    let result = finish(attempt).await.unwrap();
    assert!(
        matches!(result, GithubOutcome::Installed { .. }),
        "{result:?}"
    );
    cache.assert_clean();
}

#[tokio::test]
#[cfg(unix)]
async fn a_download_shares_two_minutes_between_redirect_and_first_byte() {
    let mut fixture = Fixture::new().await;
    let script = b"#!/bin/sh\ntest \"$1\" = --version\n";
    for (before_redirect, after_headers, installs) in
        [(70, 40, true), (40, 70, true), (70, 51, false)]
    {
        let cache = Cache::new();
        let attempt = start(&fixture, &cache, Some("v1"));
        fixture.next(TAG).await.respond(Reply::ok(released(None)));
        let request = fixture.next("/download").await;
        shift_clock(before_redirect).await;
        request.respond(Reply::redirect("/late-download"));
        let (step, steps) = mpsc::unbounded_channel();
        fixture.next("/late-download").await.respond(Reply::Paced {
            body: tar_gz(&[("texlab", tar::EntryType::Regular, "", script)]),
            steps,
        });
        await_downloaded(&cache, 0).await;
        shift_clock(after_headers).await;
        if installs {
            drop(step);
            let result = finish(attempt).await.unwrap();
            assert!(
                matches!(result, GithubOutcome::Installed { .. }),
                "{result:?}"
            );
        } else {
            failed(finish(attempt).await, "download received no data for 120 s");
            drop(step);
        }
        cache.assert_clean();
    }
}

#[tokio::test]
async fn a_download_ends_after_a_minute_without_data() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let attempt = start(&fixture, &cache, Some("v1"));
    fixture.next(TAG).await.respond(Reply::ok(released(None)));
    let (reply, sent, stopped) = stall();
    fixture.next("/download").await.respond(reply);
    sent.await.unwrap();
    await_downloaded(&cache, 1).await;
    shift_clock(50).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!attempt.is_finished());
    shift_clock(10).await;
    failed(finish(attempt).await, "download received no data for 60 s");
    stopped.await.unwrap();
    cache.assert_clean();
}

#[tokio::test]
async fn a_download_that_only_trickles_ends_after_fifteen_minutes() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let (attempt, _step) = trickle(&mut fixture, &cache, vec![0; 1024], 900).await;
    failed(finish(attempt).await, "HTTP operation exceeded 900 s");
    cache.assert_clean();
}

#[tokio::test]
async fn cancelling_a_stalled_download_releases_the_repo_after_cleanup_without_backoff() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let flag = Arc::new(AtomicBool::new(false));
    let cancel = Arc::clone(&flag);
    let attempt = start_with(
        &fixture,
        &cache,
        None,
        None,
        now,
        move || cancel.load(Ordering::Relaxed),
        || {},
    );
    let list = [b"[".as_slice(), &released(None), b"]"].concat();
    fixture.next(LIST).await.respond(Reply::ok(list));
    let (reply, sent, stopped) = stall();
    fixture.next("/download").await.respond(reply);
    sent.await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if fs::metadata(cache.archive()).is_ok_and(|meta| meta.len() == 1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("partial archive expected");
    assert!(InstallLock::is_busy(&cache.paths, REPO, now()).unwrap());
    flag.store(true, Ordering::Relaxed);
    let error = tokio::time::timeout(Duration::from_secs(1), attempt)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    tokio::time::timeout(Duration::from_secs(1), stopped)
        .await
        .unwrap()
        .unwrap();
    assert!(!cache.paths.github("texlab").join(FAILED_FILE).exists());
    let record = VersionCheck::read(&cache.paths.version_check(REPO)).unwrap();
    assert_eq!(record.latest_eligible.as_deref(), Some("v1"));
    cache.assert_clean();
    let retry = start(&fixture, &cache, None);
    fixture
        .next(TAG)
        .await
        .respond(Reply::ok(released(Some(CAP + 1))));
    failed(finish(retry).await, "declared GitHub asset exceeds 256 MiB");
}

fn tar_gz(entries: &[(&str, tar::EntryType, &str, &[u8])]) -> Vec<u8> {
    let mut buffer = Vec::new();
    {
        let gzip = flate2::write::GzEncoder::new(&mut buffer, flate2::Compression::fast());
        let mut tar = tar::Builder::new(gzip);
        for &(name, kind, link, body) in entries {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(kind);
            header.set_mode(0o644);
            header.set_size(body.len() as u64);
            // Write the fixture's literal name/link fields. The archive writer's
            // safe-path helpers would reject intentional malformed members.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
            header.set_cksum();
            tar.append(&header, body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }
    buffer
}

async fn serve_tar(fixture: &mut Fixture, body: Vec<u8>) {
    fixture
        .next(TAG)
        .await
        .respond(Reply::ok(released(Some(body.len()))));
    fixture.next("/download").await.respond(Reply::ok(body));
}

#[cfg(unix)]
#[tokio::test]
async fn retries_after_an_abandoned_partial_download() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let archive = cache.archive();
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&archive, b"partial download").unwrap();

    let lock = InstallLock::try_acquire(&cache.paths, REPO, now())
        .unwrap()
        .unwrap();
    assert!(matches!(
        finish(start(&fixture, &cache, Some("v1"))).await.unwrap(),
        GithubOutcome::Busy
    ));
    assert_eq!(fs::read(&archive).unwrap(), b"partial download");
    fixture.assert_no_request();
    drop(lock);

    let script = b"#!/bin/sh\ntest \"$1\" = --version\n";
    let attempt = start(&fixture, &cache, Some("v1"));
    serve_tar(
        &mut fixture,
        tar_gz(&[("texlab", tar::EntryType::Regular, "", script)]),
    )
    .await;
    let result = finish(attempt).await.unwrap();
    let GithubOutcome::Installed { install, .. } = result else {
        panic!("expected a successful retry, got {result:?}");
    };
    assert_eq!(fs::read(install.folder.join("texlab")).unwrap(), script);
    assert!(!cache.paths.github("texlab").join(FAILED_FILE).exists());
    cache.assert_clean();
}

/// Tinymist's archives for macOS and Linux hold one folder with the program in
/// it. Only a folder that holds the whole archive is removed: with a second
/// entry beside it, the installer can't tell which one is the server.
#[cfg(unix)]
#[tokio::test]
async fn installs_a_program_from_the_only_top_folder_of_its_archive() {
    let mut fixture = Fixture::new().await;
    let script = b"#!/bin/sh\ntest \"$1\" = --version\n".as_slice();
    let stem = "tinymist-x86_64-unknown-linux-gnu";
    let member = format!("{stem}/tinymist");
    let regular = tar::EntryType::Regular;
    for second_entry in [false, true] {
        let cache = Cache::new();
        let installer = GithubInstaller::new(fixture.client.clone(), None).unwrap();
        let paths = cache.paths.clone();
        let attempt = tokio::spawn(async move {
            installer
                .install(
                    &paths,
                    server("tinymist").unwrap(),
                    GithubInstallOptions {
                        host: HOST,
                        pin: Some("v0.15.12"),
                        grace_days: 7,
                        now: &now,
                    },
                    || false,
                    || {},
                )
                .await
        });
        let release = json!({"tag_name":"v0.15.12", "assets":[{
            "name":format!("{stem}.tar.gz"), "browser_download_url":format!("https://{ASSET}/download"),
        }]});
        fixture
            .next("/repos/Myriad-Dreamin/tinymist/releases/tags/v0.15.12")
            .await
            .respond(Reply::ok(release.to_string()));
        let mut entries = vec![(member.as_str(), regular, "", script)];
        if second_entry {
            entries.push(("other/tinymist", regular, "", script));
        }
        fixture
            .next("/download")
            .await
            .respond(Reply::ok(tar_gz(&entries)));
        let result = finish(attempt).await;
        if second_entry {
            failed(result, "staged archive lacks its executable");
            continue;
        }
        let GithubOutcome::Installed { install, .. } = result.unwrap() else {
            panic!("tinymist should install from its own folder");
        };
        assert_eq!(fs::read(install.folder.join("tinymist")).unwrap(), script);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_a_symlink_at_the_archive_path() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let archive = cache.archive();
    let sentinel = cache._root.path().join("sentinel");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&sentinel, b"untouched").unwrap();
    std::os::unix::fs::symlink(&sentinel, &archive).unwrap();

    let attempt = start(&fixture, &cache, Some("v1"));
    serve_tar(&mut fixture, Vec::new()).await;
    failed(finish(attempt).await, "File exists");
    assert_eq!(fs::read_link(&archive).unwrap(), sentinel);
    assert_eq!(fs::read(sentinel).unwrap(), b"untouched");
}

#[tokio::test]
async fn extraction_refuses_traversal_outside_hardlinks_and_all_symlinks() {
    let mut fixture = Fixture::new().await;
    for (name, kind, link, reason) in [
        (
            "a/../outside",
            tar::EntryType::Regular,
            "",
            "escapes the staging directory",
        ),
        (
            "/outside",
            tar::EntryType::Regular,
            "",
            "escapes the staging directory",
        ),
        (
            "hard",
            tar::EntryType::Link,
            "../outside",
            "escapes the staging directory",
        ),
        (
            "hard",
            tar::EntryType::Link,
            "not-staged",
            "not an already staged file",
        ),
        (
            "sym",
            tar::EntryType::Symlink,
            "../outside",
            "contains a symlink",
        ),
        (
            "sym",
            tar::EntryType::Symlink,
            "inside",
            "contains a symlink",
        ),
        ("fifo", tar::EntryType::Fifo, "", "contains a special file"),
    ] {
        let cache = Cache::new();
        let attempt = start(&fixture, &cache, Some("v1"));
        let body = tar_gz(&[
            ("inside", tar::EntryType::Regular, "", b"ok"),
            (name, kind, link, b""),
        ]);
        serve_tar(&mut fixture, body).await;
        failed(finish(attempt).await, reason);
        cache.assert_clean();
        assert!(!cache.paths.github("texlab").join("outside").exists());
    }
}

#[tokio::test]
async fn cancelling_after_extraction_begins_removes_the_stage_before_releasing_lock() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let pkg = cache.paths.github("texlab");
    let saw_file = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&saw_file);
    let cancelled = move || {
        if observed.load(Ordering::Relaxed) {
            return true;
        }
        let file_exists = fs::read_dir(&pkg)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                entry.file_name().to_string_lossy().starts_with(".staging-")
                    && fs::metadata(entry.path().join("extracted/large"))
                        .is_ok_and(|meta| meta.len() >= 8 * 1024 * 1024)
            });
        if file_exists {
            observed.store(true, Ordering::Relaxed);
        }
        file_exists
    };
    let body = tar_gz(&[(
        "large",
        tar::EntryType::Regular,
        "",
        &vec![0; 16 * 1024 * 1024],
    )]);
    let attempt = start_with(&fixture, &cache, Some("v1"), None, now, cancelled, || {
        panic!("cancelled before swap")
    });
    serve_tar(&mut fixture, body).await;
    let error = tokio::time::timeout(Duration::from_secs(30), attempt)
        .await
        .expect("installer should reach extraction, cancel, and finish cleanup")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(saw_file.load(Ordering::Relaxed));
    assert!(!cache.paths.github("texlab").join(FAILED_FILE).exists());
    cache.assert_clean();
}

#[tokio::test]
async fn declared_uncompressed_member_over_one_gib_is_refused() {
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut header = tar::Header::new_ustar();
    header.set_path("large").unwrap();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(1024 * 1024 * 1024 + 1);
    header.set_cksum();
    gzip.write_all(header.as_bytes()).unwrap();
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let attempt = start(&fixture, &cache, Some("v1"));
    serve_tar(&mut fixture, gzip.finish().unwrap()).await;
    failed(finish(attempt).await, "uncompressed archive exceeds 1 GiB");
    cache.assert_clean();
}

fn record_old_digest(cache: &Cache, tag: &str, legacy: bool) {
    let pkg = cache.paths.github("texlab");
    fs::create_dir_all(&pkg).unwrap();
    let old = "a".repeat(64);
    let meta = if legacy {
        json!({"version":tag, "sha256":old, "installedAt":"2026-01-01T00:00:00Z"})
    } else {
        json!({"version":tag, "archiveSha256":old, "binarySha256":old, "sha256":old, "installedAt":"2026-01-01T00:00:00Z"})
    };
    fs::write(pkg.join(".aft-installed"), meta.to_string()).unwrap();
}

#[tokio::test]
async fn changed_archive_digest_is_checked_for_the_same_tag_in_both_metadata_formats() {
    let mut fixture = Fixture::new().await;
    for (recorded, legacy, error) in [
        ("v1", false, "archive digest changed for the recorded tag"),
        ("v1", true, "archive digest changed for the recorded tag"),
        ("v0", false, "staged archive lacks its executable"),
        ("v0", true, "staged archive lacks its executable"),
        ("1", false, "staged archive lacks its executable"),
    ] {
        let cache = Cache::new();
        record_old_digest(&cache, recorded, legacy);
        let attempt = start(&fixture, &cache, Some("v1"));
        serve_tar(&mut fixture, tar_gz(&[])).await;
        failed(finish(attempt).await, error);
        let meta = GithubMetadata::read(&cache.paths.github("texlab")).unwrap();
        assert_eq!(meta.installed.version, recorded);
        cache.assert_clean();
    }
}

#[tokio::test]
async fn fresh_cached_tag_is_tried_before_list_and_only_successful_lists_write_a_check() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let check_path = cache.paths.version_check(REPO);
    let prior = VersionCheck::github(now() - chrono::TimeDelta::days(1), Some("v1"), 7);
    prior.write(&check_path).unwrap();
    let attempt = start(&fixture, &cache, None);
    fixture.next(TAG).await.respond(Reply::missing());
    fixture
        .next("/repos/latex-lsp/texlab/releases/tags/1")
        .await
        .respond(Reply::missing());
    fixture.next(LIST).await.respond(Reply::missing());
    assert!(finish(attempt).await.is_err());
    assert_eq!(VersionCheck::read(&check_path), Some(prior));

    let attempt = start(&fixture, &cache, None);
    fixture.next(TAG).await.respond(Reply::missing());
    fixture
        .next("/repos/latex-lsp/texlab/releases/tags/1")
        .await
        .respond(Reply::missing());
    let asset_url = format!("https://{ASSET}/download");
    let old: serde_json::Value =
        serde_json::from_slice(&release("v2", Some(CAP + 1), &asset_url)).unwrap();
    let records = json!([
        {"tag_name":"too-new", "published_at":"2026-01-14T00:00:00Z"},
        {"tag_name":"draft", "published_at":"2026-01-07T00:00:00Z", "draft":true},
        {"tag_name":"pre", "published_at":"2026-01-06T00:00:00Z", "prerelease":true},
        old,
    ]);
    fixture
        .next(LIST)
        .await
        .respond(Reply::ok(records.to_string()));
    failed(
        finish(attempt).await,
        "declared GitHub asset exceeds 256 MiB",
    );
    assert_eq!(
        VersionCheck::read(&check_path),
        Some(VersionCheck::github(now(), Some("v2"), 7))
    );
    fixture.assert_no_request();
}

#[tokio::test]
async fn failure_backoff_matches_pin_spelling_and_expires_at_six_hours() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let pkg = cache.paths.github("texlab");
    let marker = GithubFailureMarker::new(now(), "v1", "", "bad archive");
    marker.write(&pkg).unwrap();
    for pin in [None, Some("1"), Some("v1")] {
        let attempt = start(&fixture, &cache, pin);
        let result = finish(attempt).await.unwrap();
        let GithubOutcome::Backoff { retry_at, reason } = result else {
            panic!("expected backoff: {result:?}")
        };
        assert_eq!(retry_at, now() + chrono::TimeDelta::hours(6));
        assert_eq!(reason, "bad archive");
        fixture.assert_no_request();
    }
    let attempt = start_with(
        &fixture,
        &cache,
        Some("1"),
        None,
        || now() + chrono::TimeDelta::hours(6),
        || false,
        || {},
    );
    fixture
        .next("/repos/latex-lsp/texlab/releases/tags/1")
        .await
        .respond(Reply::missing());
    fixture.next(TAG).await.respond(Reply::missing());
    assert!(finish(attempt)
        .await
        .unwrap_err()
        .to_string()
        .contains("pinned tag 1 not found"));
    assert!(!pkg.join(FAILED_FILE).exists());

    marker.write(&pkg).unwrap();
    let attempt = start(&fixture, &cache, Some("v2"));
    fixture
        .next("/repos/latex-lsp/texlab/releases/tags/v2")
        .await
        .respond(Reply::ok(release(
            "v2",
            Some(CAP + 1),
            &format!("https://{ASSET}/download"),
        )));
    failed(
        finish(attempt).await,
        "declared GitHub asset exceeds 256 MiB",
    );
    assert_eq!(GithubFailureMarker::read(&pkg).unwrap().release, "v2");
}

#[tokio::test]
async fn zip_distribution_without_the_required_runtime_is_rejected_before_smoke() {
    let mut fixture = Fixture::new().await;
    let cache = Cache::new();
    let installer = GithubInstaller::new(fixture.client.clone(), None).unwrap();
    let paths = cache.paths.clone();
    let attempt = tokio::spawn(async move {
        installer
            .install(
                &paths,
                server("clangd").unwrap(),
                GithubInstallOptions {
                    host: HOST,
                    pin: Some("v1"),
                    grace_days: 7,
                    now: &now,
                },
                || false,
                || panic!("missing runtime must not reach swap"),
            )
            .await
    });
    let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    zip.start_file(
        "clangd_1/bin/clangd",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"fixture executable").unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    let release = json!({"tag_name":"v1", "assets":[{
        "name":"clangd-linux-1.zip", "browser_download_url":format!("https://{ASSET}/download"),
    }]});
    fixture
        .next("/repos/clangd/clangd/releases/tags/v1")
        .await
        .respond(Reply::ok(release.to_string()));
    fixture.next("/download").await.respond(Reply::ok(bytes));
    failed(finish(attempt).await, "missing required runtime files");
    let pkg = cache.paths.github("clangd");
    assert!(!pkg.join("clangd-linux-1.zip").exists());
    assert!(!pkg.join("extracted").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn smoke_uses_version_and_records_binary_digest_and_sidecar_even_after_timeout() {
    use aft_lsp_install::digest::{sidecar_path, DigestCache};
    use aft_lsp_install::validate::SmokeVerdict;

    let mut fixture = Fixture::new().await;
    for (script, verdict) in [
        ("#!/bin/sh\ntest \"$1\" = --version\n", SmokeVerdict::Passed),
        (
            "#!/bin/sh\ntest \"$1\" = --version || exit 1\nexec /bin/sleep 30\n",
            SmokeVerdict::Timeout,
        ),
    ] {
        let cache = Cache::new();
        record_old_digest(&cache, "v0", true);
        let attempt = start(&fixture, &cache, Some("v1"));
        // A hard link back to an already staged regular file is permitted.
        let body = tar_gz(&[
            ("source", tar::EntryType::Regular, "", script.as_bytes()),
            ("texlab", tar::EntryType::Link, "source", b""),
        ]);
        serve_tar(&mut fixture, body).await;
        let result = finish(attempt).await.unwrap();
        let GithubOutcome::Installed {
            install,
            recheck_at: None,
        } = result
        else {
            panic!("expected pinned install: {result:?}")
        };
        let binary = install.folder.join("texlab");
        assert_eq!(fs::read(&binary).unwrap(), script.as_bytes());
        let sidecar: serde_json::Value =
            serde_json::from_slice(&fs::read(sidecar_path(&binary)).unwrap()).unwrap();
        assert_eq!(sidecar["sha256"].as_str(), Some(install.sha256.as_str()));
        assert_eq!(
            DigestCache::default().sha256(&binary).unwrap(),
            install.sha256
        );
        let metadata = GithubMetadata::read(&cache.paths.github("texlab")).unwrap();
        assert_eq!(metadata.installed.version, "v1");
        assert_eq!(
            metadata.binary_sha256.as_deref(),
            Some(install.sha256.as_str())
        );
        assert_eq!(metadata.smoke.unwrap().verdict, verdict);
        assert!(metadata.archive_sha256.is_some());
        cache.assert_clean();

        let attempt = start(&fixture, &cache, Some("v1"));
        fixture.next(TAG).await.respond(Reply::ok(released(None)));
        assert!(matches!(
            finish(attempt).await.unwrap(),
            GithubOutcome::Current { recheck_at: None }
        ));
        fixture.assert_no_request();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn smoke_failure_never_swaps_and_metadata_failure_restores_old_payload() {
    let mut fixture = Fixture::new().await;
    for smoke_fails in [false, true] {
        let cache = Cache::new();
        let pkg = cache.paths.github("texlab");
        fs::create_dir_all(pkg.join("extracted")).unwrap();
        fs::write(pkg.join("extracted/old"), b"old distribution").unwrap();
        fs::create_dir_all(pkg.join("bin")).unwrap();
        fs::write(pkg.join("bin/texlab"), b"old binary").unwrap();
        // An existing directory at the metadata destination prevents the
        // atomic rename that commits the newly swapped payload.
        fs::create_dir(pkg.join(".aft-installed")).unwrap();
        let called = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&called);
        let for_callback = pkg.clone();
        let paths = cache.paths.clone();
        let attempt = start_with(
            &fixture,
            &cache,
            Some("v1"),
            None,
            now,
            || false,
            move || {
                assert!(InstallLock::is_busy(&paths, REPO, now()).unwrap());
                assert_eq!(
                    fs::read(for_callback.join("bin/texlab")).unwrap(),
                    b"old binary"
                );
                observed.store(true, Ordering::Relaxed);
            },
        );
        let script = if smoke_fails {
            "#!/bin/sh\nexit 9\n"
        } else {
            "#!/bin/sh\ntest \"$1\" = --version\n"
        };
        serve_tar(
            &mut fixture,
            tar_gz(&[("texlab", tar::EntryType::Regular, "", script.as_bytes())]),
        )
        .await;
        if smoke_fails {
            failed(
                finish(attempt).await,
                "staged binary failed runtime smoke check",
            );
        } else {
            assert!(matches!(
                finish(attempt).await.unwrap(),
                GithubOutcome::Failed { .. }
            ));
        }
        assert_eq!(called.load(Ordering::Relaxed), !smoke_fails);
        assert_eq!(
            fs::read(pkg.join("extracted/old")).unwrap(),
            b"old distribution"
        );
        assert_eq!(fs::read(pkg.join("bin/texlab")).unwrap(), b"old binary");
        cache.assert_clean();
    }
}
