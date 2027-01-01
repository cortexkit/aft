use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{download_pinned_files, download_snapshot, DownloadError, Snapshot, SnapshotFile};
use crate::search_state::rerank::onnx::{pinned_snapshot_dir, AllowedModel, PinnedFile};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn sha256_hex(bytes: &[u8]) -> &'static str {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Box::leak(hex.into_boxed_str())
}

fn model_bytes() -> Vec<u8> {
    (0..200_000u32).map(|n| (n % 251) as u8).collect()
}

fn pin() -> AllowedModel {
    AllowedModel {
        name: "fixture",
        repo: "fixture/model-onnx",
        commit: COMMIT,
        model_file: PinnedFile {
            path: "onnx/model.onnx",
            sha256: sha256_hex(&model_bytes()),
        },
        extra_files: &[],
        tokenizer_file: PinnedFile {
            path: "tokenizer.json",
            sha256: sha256_hex(b"{}"),
        },
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Serve {
    /// Close the first connection after so many bytes of the model.
    CutFirstAt(usize),
    /// Answer a range with the whole file.
    IgnoreRanges,
    /// Serve bytes that don't match the pin.
    WrongModel,
    Well,
}

/// What a request for the model asked for: `None` is the whole file.
type Ranges = Arc<Mutex<Vec<Option<String>>>>;

fn serve(how: Serve, tls: Option<Arc<rustls::ServerConfig>>) -> (String, Ranges) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scheme = if tls.is_some() { "https" } else { "http" };
    let endpoint = format!("{scheme}://{}", listener.local_addr().unwrap());
    let ranges = Ranges::default();
    let seen = ranges.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            match &tls {
                Some(config) => {
                    let connection = rustls::ServerConnection::new(config.clone()).unwrap();
                    let mut stream = rustls::StreamOwned::new(connection, stream);
                    let _ = answer(&mut stream, how, &seen);
                    stream.conn.send_close_notify();
                    let _ = stream.flush();
                }
                None => {
                    let mut stream = stream;
                    let _ = answer(&mut stream, how, &seen);
                }
            }
        }
    });
    (endpoint, ranges)
}

fn answer(stream: &mut (impl Read + Write), how: Serve, seen: &Ranges) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let range = head
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes="))
        .map(str::to_owned);
    let path = head.split_whitespace().nth(1).unwrap_or_default();

    let mut cut = usize::MAX;
    let content = if path == format!("/fixture/model-onnx/resolve/{COMMIT}/onnx/model.onnx") {
        let mut seen = seen.lock().unwrap();
        if let (Serve::CutFirstAt(at), true) = (how, seen.is_empty()) {
            cut = at;
        }
        seen.push(range.clone());
        if how == Serve::WrongModel {
            b"another model".to_vec()
        } else {
            model_bytes()
        }
    } else if path == format!("/fixture/model-onnx/resolve/{COMMIT}/tokenizer.json") {
        b"{}".to_vec()
    } else {
        return stream.write_all(
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
    };

    let total = content.len();
    let start = match range.filter(|_| how != Serve::IgnoreRanges) {
        Some(range) => range.trim_end_matches('-').parse().unwrap(),
        None => 0,
    };
    let status = if start == 0 {
        "200 OK".to_owned()
    } else if start < total {
        format!(
            "206 Partial Content\r\ncontent-range: bytes {start}-{}/{total}",
            total - 1
        )
    } else {
        return stream.write_all(
            b"HTTP/1.1 416 Range Not Satisfiable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
    };
    let body = &content[start..];
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body[..body.len().min(cut)])?;
    stream.flush()
}

struct Cache(tempfile::TempDir);

impl Cache {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn model(&self) -> PathBuf {
        pinned_snapshot_dir(self.0.path(), &pin()).join("onnx/model.onnx")
    }

    fn part(&self) -> PathBuf {
        self.0
            .path()
            .join("models--fixture--model-onnx/blobs")
            .join(format!("{}.part", pin().model_file.sha256))
    }

    fn with_part(bytes: &[u8]) -> Self {
        let cache = Self::new();
        std::fs::create_dir_all(cache.part().parent().unwrap()).unwrap();
        std::fs::write(cache.part(), bytes).unwrap();
        cache
    }

    fn download(&self, endpoint: &str) -> Result<(), String> {
        download_pinned_files(&pin(), self.0.path(), Some(endpoint))
    }

    fn download_sized(&self, endpoint: &str, bytes: u64) -> Result<(), DownloadError> {
        let pin = pin();
        download_snapshot(
            &Snapshot {
                name: pin.name,
                repo: pin.repo,
                commit: COMMIT,
                files: &[SnapshotFile {
                    pin: pin.model_file,
                    bytes: Some(bytes),
                }],
            },
            self.0.path(),
            Some(endpoint),
        )
    }

    #[track_caller]
    fn assert_complete(&self) {
        assert!(std::fs::read(self.model()).unwrap() == model_bytes());
        assert!(!self.part().exists(), "the part is still there");
    }
}

fn asked(ranges: &Ranges) -> Vec<Option<String>> {
    ranges.lock().unwrap().clone()
}

#[test]
fn a_download_that_broke_off_continues_where_it_stopped() {
    let cache = Cache::new();
    let (endpoint, ranges) = serve(Serve::CutFirstAt(120_000), None);

    cache.download(&endpoint).unwrap_err();
    assert!(!cache.model().exists(), "half a model must not look usable");
    let kept = std::fs::metadata(cache.part()).unwrap().len();
    assert!(kept > 0, "nothing was kept");

    cache.download(&endpoint).unwrap();
    cache.assert_complete();
    assert_eq!(asked(&ranges), [None, Some(format!("{kept}-"))]);
}

#[test]
fn a_part_that_is_already_complete_is_used() {
    let cache = Cache::with_part(&model_bytes());
    let (endpoint, ranges) = serve(Serve::Well, None);

    cache.download(&endpoint).unwrap();
    cache.assert_complete();
    assert_eq!(asked(&ranges), [Some("200000-".to_owned())]);
}

#[test]
fn a_damaged_part_is_thrown_away_and_the_file_fetched_whole() {
    let cache = Cache::with_part(&[0xff; 5_000]);
    let (endpoint, ranges) = serve(Serve::Well, None);

    cache.download(&endpoint).unwrap();
    cache.assert_complete();
    assert_eq!(asked(&ranges), [Some("5000-".to_owned()), None]);
}

#[test]
fn a_server_without_ranges_replaces_the_part() {
    let cache = Cache::with_part(&model_bytes()[..5_000]);
    let (endpoint, ranges) = serve(Serve::IgnoreRanges, None);

    cache.download(&endpoint).unwrap();
    cache.assert_complete();
    assert_eq!(asked(&ranges), [Some("5000-".to_owned())]);
}

#[test]
fn a_file_with_the_wrong_hash_is_refused_and_not_kept() {
    let cache = Cache::new();
    let (endpoint, ranges) = serve(Serve::WrongModel, None);

    let error = cache.download(&endpoint).unwrap_err();
    assert!(error.contains("onnx/model.onnx: sha256 is"), "{error}");
    assert!(!cache.model().exists());
    assert!(!cache.part().exists());
    assert_eq!(asked(&ranges), [None]);
}

#[test]
fn scan_model_download_refuses_a_response_larger_than_the_pin() {
    let cache = Cache::new();
    let (endpoint, ranges) = serve(Serve::Well, None);
    let result = cache.download_sized(&endpoint, 100_000);
    assert!(
        matches!(result, Err(DownloadError::Network(message)) if message.contains("exceeded its pinned size"))
    );
    assert!(!cache.model().exists());
    assert!(std::fs::metadata(cache.part()).unwrap().len() <= 100_000);
    assert_eq!(asked(&ranges), [None]);
}

#[cfg(feature = "test-support")]
#[test]
fn scan_model_download_does_not_contact_the_server_without_space_to_finish() {
    let cache = Cache::with_part(&model_bytes()[..5_000]);
    let _free = aft_base::disk_full::free_bytes_for_test(cache.0.path(), Some(194_999));
    let (endpoint, ranges) = serve(Serve::Well, None);
    assert!(matches!(
        cache.download_sized(&endpoint, 200_000),
        Err(DownloadError::Disk(_))
    ));
    assert!(asked(&ranges).is_empty());
    assert_eq!(std::fs::metadata(cache.part()).unwrap().len(), 5_000);
}

/// The file in `SSL_CERT_FILE` stands in for the computer's certificate list,
/// which a process reads once. So each case runs in a process of its own.
#[test]
fn the_computers_certificate_list_counts_for_model_downloads() {
    const CHILD: &str = "AFT_TEST_MODEL_DOWNLOAD_TLS_CHILD";
    if let Some(expected) = std::env::var_os(CHILD) {
        let authority = PathBuf::from(std::env::var_os("SSL_CERT_FILE").unwrap());
        check_download_over_tls(&authority, expected == "accepted");
        return;
    }
    for expected in ["accepted", "refused"] {
        let folder = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        for proxy in ["http_proxy", "https_proxy", "all_proxy"] {
            command
                .env_remove(proxy)
                .env_remove(proxy.to_ascii_uppercase());
        }
        let output = command
            .args([
                "--exact",
                "model_download::tests::the_computers_certificate_list_counts_for_model_downloads",
            ])
            .env(CHILD, expected)
            .env("SSL_CERT_FILE", folder.path().join("authorities.pem"))
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{expected}\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn check_download_over_tls(list: &Path, accepted: bool) {
    crate::platform_tls::install_default_provider();
    let authority = |name: &str| {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        (params.self_signed(&key).unwrap(), key)
    };
    let (issuer, issuer_key) = authority("Company");
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&key, &issuer, &issuer_key)
        .unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    let listed = if accepted {
        issuer
    } else {
        authority("Another Company").0
    };
    std::fs::write(list, listed.pem()).unwrap();

    let cache = Cache::new();
    let (endpoint, _) = serve(Serve::Well, Some(Arc::new(config)));
    let result = cache.download(&endpoint);
    if accepted {
        result.unwrap();
        cache.assert_complete();
    } else {
        let error = result.unwrap_err();
        assert!(error.contains("UnknownIssuer"), "{error}");
        assert!(!cache.model().exists());
    }
}
