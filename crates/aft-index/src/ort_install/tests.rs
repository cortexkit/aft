use std::fs::{self, File, FileTimes};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::thread;
use std::time::{Instant, SystemTime};

use sha2::{Digest, Sha256};

use super::*;

#[path = "tests/fixture.rs"]
mod fixture;
#[cfg(any(target_os = "linux", windows))]
#[path = "tests/scan.rs"]
mod scan;

const LIBRARY: &[u8] = b"native runtime fixture, not an actual shared library";

fn fixture_pin() -> Pin {
    Pin {
        version: download_version(),
        entry: match std::env::consts::OS {
            "macos" => "runtimes/test/native/libonnxruntime.dylib",
            "windows" => "runtimes/test/native/onnxruntime.dll",
            _ => "runtimes/test/native/libonnxruntime.so",
        },
        sha256: Box::leak(format!("{:x}", Sha256::digest(LIBRARY)).into_boxed_str()),
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Ranges,
    Full,
    Cut,
    Redirect,
    Stall,
}

struct Server {
    url: Url,
    requests: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(zip: Vec<u8>, reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let requests = requests.clone();
            let closing = closing.clone();
            move || {
                while !closing.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            requests.fetch_add(1, Ordering::Relaxed);
                            // On Windows an accepted socket doesn't wait either.
                            socket.set_nonblocking(false).unwrap();
                            serve(socket, &zip, reply).unwrap();
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("listen: {error}"),
                    }
                }
            }
        });
        Self {
            url: Url::parse(&format!("http://{address}/package")).unwrap(),
            requests,
            closing,
            worker: Some(worker),
        }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        if let Err(panic) = self.worker.take().unwrap().join() {
            if !thread::panicking() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

fn serve(mut socket: TcpStream, zip: &[u8], reply: Reply) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = BufReader::new(&socket);
    let mut line = String::new();
    request.read_line(&mut line)?;
    let redirect = matches!(reply, Reply::Redirect) && line.starts_with("GET /package ");
    let mut range = None;
    loop {
        line.clear();
        if request.read_line(&mut line)? == 0 {
            // A cancelled client can hang up before its request is complete.
            return Ok(());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(raw) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            range = Some(raw.trim().to_owned());
        }
    }
    let range = range.expect("every ZIP request sends Range");
    if redirect {
        return write!(socket, "HTTP/1.1 302 Found\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    if matches!(reply, Reply::Full) {
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            zip.len()
        )?;
        return socket.write_all(zip);
    }
    let (a, b) = range.split_once('-').unwrap();
    let (start, end) = if a.is_empty() {
        (zip.len().saturating_sub(b.parse().unwrap()), zip.len() - 1)
    } else {
        (a.parse().unwrap(), b.parse().unwrap())
    };
    let data = &zip[start..=end];
    write!(socket, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", zip.len(), data.len())?;
    if matches!(reply, Reply::Stall) {
        thread::sleep(Duration::from_secs(2));
        return Ok(());
    }
    socket.write_all(if matches!(reply, Reply::Cut) {
        &data[..data.len() / 2]
    } else {
        data
    })
}

fn test_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .use_preconfigured_tls(aft_base::platform_tls::client_config().unwrap())
        .build()
        .unwrap()
}

fn usable(base: &Path, pin: Pin) -> bool {
    crate::ort_pin::sha256_file(&base.join(pin.version).join(pin.lib()))
        .is_ok_and(|hash| hash == pin.sha256)
}

async fn install(base: &Path, pin: Pin, url: Url) -> io::Result<Option<u64>> {
    publish::install(
        base,
        pin,
        &test_client(),
        url,
        || usable(base, pin),
        || false,
    )
    .await
}

#[tokio::test]
async fn ranges_fetch_only_the_zip_parts_needed_for_the_library_and_follow_redirects() {
    let pin = fixture_pin();
    let zip = fixture::zip(pin.entry, LIBRARY);
    for (reply, requests) in [(Reply::Ranges, 4), (Reply::Redirect, 8)] {
        let server = Server::new(zip.clone(), reply);
        let dir = tempfile::tempdir().unwrap();
        let bytes = install(dir.path(), pin, server.url.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.requests(), requests);
        assert!(
            bytes < zip.len() as u64 / 2,
            "range requests received {bytes} bytes"
        );
        assert!(usable(dir.path(), pin));
    }
}

#[tokio::test]
async fn range_ignored_spools_one_package_and_publishes_only_the_library() {
    let pin = fixture_pin();
    let zip = fixture::zip(pin.entry, LIBRARY);
    let len = zip.len() as u64;
    let server = Server::new(zip, Reply::Full);
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        install(dir.path(), pin, server.url.clone()).await.unwrap(),
        Some(len)
    );
    assert_eq!(server.requests(), 1);
    assert!(usable(dir.path(), pin));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(!dir.path().join(pin.version).join("runtime.nupkg").exists());
}

#[tokio::test]
async fn cut_response_and_bad_hash_do_not_publish_or_move_an_old_copy() {
    let pin = fixture_pin();
    for reply in [Reply::Cut, Reply::Ranges] {
        let server = Server::new(fixture::zip(pin.entry, b"incorrect content"), reply);
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(pin.version);
        fs::create_dir(&old).unwrap();
        fs::write(old.join(pin.lib()), b"old copy").unwrap();
        let error = install(dir.path(), pin, server.url.clone())
            .await
            .unwrap_err();
        if matches!(reply, Reply::Ranges) {
            assert!(error.to_string().contains("hash not accepted"), "{error}");
        }
        assert_eq!(fs::read(old.join(pin.lib())).unwrap(), b"old copy");
        assert!(!old.join(".aft-onnx-installed").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn two_installers_in_process_share_the_result() {
    let pin = fixture_pin();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = tokio::join!(
        install(dir.path(), pin, server.url.clone()),
        install(dir.path(), pin, server.url.clone()),
    );
    assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
    assert!(usable(dir.path(), pin));
    assert_eq!(server.requests(), 4);
}

#[tokio::test]
async fn two_routes_use_the_module_storage_and_both_find_the_published_runtime() {
    use managed::{classify_with, LateOnnxRuntime};

    let pin = fixture_pin();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    let module = tempfile::tempdir().unwrap();
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    let routes = [one.path(), two.path()].map(|route| RuntimeStorage {
        route,
        module: Some(module.path()),
    });
    let bases = routes.map(|root| root.install_root().join("onnxruntime"));
    let (a, b) = tokio::join!(
        install(&bases[0], pin, server.url.clone()),
        install(&bases[1], pin, server.url.clone()),
    );
    assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
    assert_eq!(server.requests(), 4);
    let published = module
        .path()
        .join("onnxruntime")
        .join(pin.version)
        .join(pin.lib());
    for roots in routes {
        assert!(!roots.route.join("onnxruntime").exists());
        assert_eq!(
            classify_with(
                roots.route,
                false,
                || roots.discover(|root| managed::find_compatible(root, |file| {
                    crate::ort_pin::sha256_file(file).is_ok_and(|hash| hash == pin.sha256)
                })),
                || panic!("a route with an accepted module runtime must not install"),
            ),
            LateOnnxRuntime::Published(published.clone())
        );
    }
    assert_eq!(
        RuntimeStorage {
            route: one.path(),
            module: None
        }
        .install_root(),
        one.path()
    );
}

#[test]
fn two_installer_processes_share_the_result() {
    let pin = fixture_pin();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    let dir = tempfile::tempdir().unwrap();
    let spawn = || {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ort_install::tests::installer_child"])
            .env("AFT_ORT_TEST_DIR", dir.path())
            .env("AFT_ORT_TEST_URL", server.url.as_str())
            .spawn()
            .unwrap()
    };
    let mut first = spawn();
    let mut other = spawn();
    assert!(first.wait().unwrap().success());
    assert!(other.wait().unwrap().success());
    assert!(usable(dir.path(), pin));
    assert_eq!(server.requests(), 4);
}

#[tokio::test]
async fn installer_child() {
    let Some(dir) = std::env::var_os("AFT_ORT_TEST_DIR") else {
        return;
    };
    let url = Url::parse(&std::env::var("AFT_ORT_TEST_URL").unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    let dir = PathBuf::from(dir);
    let pin = fixture_pin();
    install(&dir, pin, url).await.unwrap();
    assert!(usable(&dir, pin));
}

fn old(path: &Path) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(660)))
        .unwrap();
}

fn dead_pid() -> u32 {
    let mut child = if cfg!(windows) {
        Command::new("cmd").args(["/C", "exit"]).spawn()
    } else {
        Command::new("true").spawn()
    }
    .unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    pid
}

#[test]
fn dead_lock_and_old_malformed_lock_are_reclaimed_but_live_owner_is_never_reclaimed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LOCK_NAME);
    let dead = dead_pid();
    assert!(!crate::fs_lock::process_alive(dead));
    fs::write(&path, format!("{dead}\r\n2026-01-01T00:00:00.000Z\r\n")).unwrap();
    let own = lock::InstallLock::try_claim(&path).unwrap().unwrap();
    old(&path);
    assert!(lock::InstallLock::try_claim(&path).unwrap().is_none());
    own.refresh().unwrap();
    assert!(lock::age(fs::metadata(&path).unwrap().modified().unwrap()) < Duration::from_secs(5));
    drop(own);
    assert!(!path.exists());
    fs::write(&path, "partial record").unwrap();
    assert!(lock::InstallLock::try_claim(&path).unwrap().is_none());
    old(&path);
    assert!(lock::InstallLock::try_claim(&path).unwrap().is_some());
    assert!(!path.exists());
}

#[test]
fn dropping_a_previous_lock_owner_leaves_the_new_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LOCK_NAME);
    let own = lock::InstallLock::try_claim(&path).unwrap().unwrap();
    fs::rename(&path, dir.path().join("previous")).unwrap();
    fs::write(&path, "replacement").unwrap();
    drop(own);
    assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
}

#[tokio::test]
async fn drain_cancels_stalled_transfer_and_the_next_installer_sweeps_staging() {
    let pin = fixture_pin();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Stall);
    let dir = tempfile::tempdir().unwrap();
    let result = publish::install(
        dir.path(),
        pin,
        &test_client(),
        server.url.clone(),
        || false,
        || server.requests() > 0,
    )
    .await;
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(!dir.path().join(pin.version).exists());
    assert!(!dir.path().join(LOCK_NAME).exists());
    let staging = fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let abandoned = dir
        .path()
        .join(format!("{}.tmp.{}.fixture", pin.version, dead_pid()));
    fs::rename(&staging, &abandoned).unwrap();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Full);
    install(dir.path(), pin, server.url.clone()).await.unwrap();
    assert!(!abandoned.exists());
    assert!(usable(dir.path(), pin));
}

#[tokio::test]
async fn old_live_owner_can_publish_without_a_second_download() {
    let pin = fixture_pin();
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LOCK_NAME);
    fs::write(
        &path,
        format!("{}\n2026-01-01T00:00:00.000Z\n", std::process::id()),
    )
    .unwrap();
    old(&path);
    let writer = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let target = dir.path().join(pin.version);
        fs::create_dir(&target).unwrap();
        fs::write(target.join(pin.lib()), LIBRARY).unwrap();
    };
    let (result, ()) = tokio::join!(install(dir.path(), pin, server.url.clone()), writer);
    assert_eq!(result.unwrap(), None);
    assert!(path.exists());
    assert_eq!(server.requests(), 0);
}

#[test]
fn platform_and_configuration_gate() {
    assert!(!eligible(false, true, false), "standalone");
    assert!(
        !eligible(true, false, false),
        "disabled or non-native backend"
    );
    assert!(!eligible(true, true, true), "explicit ORT_DYLIB_PATH");
    assert!(eligible(true, true, false));
    assert!(platform_pin("macos", "x86_64").is_none());
    for (os, arch, path) in [
        (
            "macos",
            "aarch64",
            "runtimes/osx-arm64/native/libonnxruntime.dylib",
        ),
        (
            "linux",
            "x86_64",
            "runtimes/linux-x64/native/libonnxruntime.so",
        ),
        (
            "linux",
            "aarch64",
            "runtimes/linux-arm64/native/libonnxruntime.so",
        ),
        (
            "windows",
            "x86_64",
            "runtimes/win-x64/native/onnxruntime.dll",
        ),
        (
            "windows",
            "aarch64",
            "runtimes/win-arm64/native/onnxruntime.dll",
        ),
    ] {
        assert_eq!(platform_pin(os, arch).unwrap().entry, path);
    }
}

#[tokio::test]
async fn late_arrival_from_absent_to_downloading_to_ready_without_restart() {
    use managed::{classify_with, LateOnnxRuntime};
    let dir = tempfile::tempdir().unwrap();
    let pin = fixture_pin();
    let base = dir.path().join("onnxruntime");
    let installed = base.join(pin.version).join(pin.lib());
    let find = || {
        managed::find_compatible(dir.path(), |library| {
            crate::ort_pin::sha256_file(library).is_ok_and(|hash| hash == pin.sha256)
        })
    };
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"unaccepted cache content").unwrap();
    assert!(managed::find_pinned_managed_onnx_runtime(dir.path()).is_none());
    assert_eq!(
        classify_with(dir.path(), false, find, || false),
        LateOnnxRuntime::Absent
    );
    assert_eq!(
        classify_with(dir.path(), false, find, || true),
        LateOnnxRuntime::Downloading
    );
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    install(&base, pin, server.url.clone()).await.unwrap();
    assert_eq!(
        classify_with(dir.path(), false, find, || panic!(
            "accepted cache must not download"
        )),
        LateOnnxRuntime::Published(installed)
    );
    assert_eq!(install(&base, pin, server.url.clone()).await.unwrap(), None);
    assert_eq!(server.requests(), 4);
    assert_eq!(
        classify_with(
            dir.path(),
            true,
            || panic!("explicit path takes precedence"),
            || panic!("explicit path must not download")
        ),
        LateOnnxRuntime::Absent
    );
}

#[tokio::test]
async fn rust_and_bridge_share_the_installed_cache_layout() {
    if std::env::var_os("AFT_ORT_TEST_BUN").is_none() {
        eprintln!("set AFT_ORT_TEST_BUN=1 to run the Bun cache interoperability check");
        return;
    }
    let rust = tempfile::tempdir().unwrap();
    let ts = tempfile::tempdir().unwrap();
    let pin = fixture_pin();
    let base = rust.path().join("onnxruntime");
    let server = Server::new(fixture::zip(pin.entry, LIBRARY), Reply::Ranges);
    install(&base, pin, server.url.clone()).await.unwrap();
    let bridge_base = ts.path().join("onnxruntime");
    aft_base::private_storage::create_dir(&bridge_base).unwrap();
    let guard = lock::InstallLock::try_claim(&bridge_base.join(LOCK_NAME))
        .unwrap()
        .unwrap();
    let package = aft_base::test_support::manifest_dir().join("../../packages/aft-bridge");
    let output = Command::new("bun").current_dir(package).args(["-e", r#"
        import { strict as assert } from 'node:assert';
        import { readFileSync, writeFileSync } from 'node:fs';
        import { join } from 'node:path';
        import { sha256File } from './src/binary-identity.ts';
        import { __test__ as ort } from './src/onnx-runtime.ts';
        const { RUST_ORT_ROOT, BRIDGE_ORT_ROOT, ORT_LIB } = process.env;
        const rustVersion = join(RUST_ORT_ROOT, 'onnxruntime', ort.ORT_VERSION);
        assert.equal(ort.resolveCachedOnnxRuntimeDir(rustVersion, ORT_LIB), rustVersion);
        const meta = JSON.parse(readFileSync(join(rustVersion, ort.ONNX_INSTALLED_META_FILE), 'utf8'));
        assert.equal(meta.version, ort.ORT_VERSION);
        assert.equal(new Date(meta.installedAt).toISOString(), meta.installedAt);
        const resolved = await ort.resolveOnnxRuntime(RUST_ORT_ROOT, {
            platformInfo: { rid: 'fixture', libName: ORT_LIB, librarySha256: meta.sha256 },
            download() { throw new Error('Rust cache was not accepted'); },
            systemSearchPaths: [],
        });
        assert.equal(resolved, rustVersion);
        assert.equal(await sha256File(join(resolved, ORT_LIB)), meta.sha256);
        const bridgeVersion = join(BRIDGE_ORT_ROOT, 'onnxruntime', ort.ORT_VERSION);
        // The native installer still owns the lock in this cache. The bridge
        // must wait for publication, not download or sweep the native install.
        let attemptedDownload = false;
        const waiting = ort.resolveOnnxRuntime(BRIDGE_ORT_ROOT, {
            platformInfo: { rid: 'fixture', libName: ORT_LIB, librarySha256: meta.sha256 },
            async download() { attemptedDownload = true; return null; },
            systemSearchPaths: [],
            lockPollMs: 10,
        });
        await new Promise(setImmediate);
        assert.equal(attemptedDownload, false);
        // Publish a fixture while the native lock is held, as Rust's installer does.
        await ort.stageOnnxLibrary(bridgeVersion, ORT_LIB, readFileSync(join(resolved, ORT_LIB)));
        writeFileSync(join(bridgeVersion, ort.ONNX_INSTALLED_META_FILE), JSON.stringify({
            version: ort.ORT_VERSION, installedAt: new Date().toISOString(),
            sha256: await sha256File(join(bridgeVersion, ORT_LIB)),
        }));
        assert.equal(await waiting, bridgeVersion);
    "#]).env("RUST_ORT_ROOT", rust.path()).env("BRIDGE_ORT_ROOT", ts.path()).env("ORT_LIB", pin.lib())
        .output().expect("run the Bun cache interoperability test");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    guard.ensure_owned().unwrap();
    let detected = managed::find_compatible(ts.path(), |path| {
        crate::ort_pin::sha256_file(path).is_ok_and(|hash| hash == pin.sha256)
    });
    assert_eq!(
        detected,
        Some(
            ts.path()
                .join("onnxruntime")
                .join(pin.version)
                .join(pin.lib())
        )
    );
}

#[tokio::test]
#[ignore = "downloads a pinned ONNX Runtime entry from NuGet"]
async fn downloads_real_pinned_nuget_library() {
    let pin = platform_pin("linux", "x86_64").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let bytes = publish::install(
        dir.path(),
        pin,
        &http::client().unwrap(),
        package_url(pin),
        || false,
        || false,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(usable(dir.path(), pin));
    eprintln!(
        "verified {} ({} bytes transferred, elapsed {:?})",
        pin.entry,
        bytes,
        started.elapsed()
    );
}
