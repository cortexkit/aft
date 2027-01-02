use std::io::{self, BufRead};
use std::path::Path;
use std::process::Command;

use super::{transport::Reader, wire::Request, *};

const FIXTURE: &str = "AFT_DOCUMENT_READER_FIXTURE";
const MARKER: &[u8] = b"aft document fixture\n";

pub(super) fn configure_fixture(command: &mut Command, parent: String) {
    command
        .args(["--exact", "process::tests::reader_fixture", "--nocapture"])
        .env(FIXTURE, parent);
}

pub(super) fn skip_test_harness(output: &mut impl BufRead) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        if output.read_until(b'\n', &mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line.ends_with(MARKER) {
            return Ok(());
        }
        line.clear();
    }
}

#[test]
fn reader_fixture() {
    let Some(parent) = std::env::var_os(FIXTURE) else {
        return;
    };
    println!("aft document fixture");
    let status = run_entry(&[parent]);
    std::process::exit(i32::from(status != std::process::ExitCode::SUCCESS));
}

pub(super) fn fixture_answer(format: Format, bytes: &[u8]) -> Option<super::wire::Answer> {
    if !bytes.starts_with(b"made-up:") {
        return None;
    }
    if bytes == b"made-up:crash" {
        panic!("a made-up panic carrying document content");
    } else if bytes == b"made-up:hang" {
        thread::sleep(Duration::from_secs(300));
    } else if bytes == b"made-up:slow" {
        thread::sleep(Duration::from_millis(250));
    } else if bytes == b"made-up:memory" {
        let mut blocks = Vec::new();
        for _ in 0..96 {
            blocks.push(vec![0x5bu8; 16 << 20]);
            std::hint::black_box(&blocks);
            // Give the host's footprint sampler a chance to see each step.
            thread::sleep(Duration::from_millis(4));
        }
    }
    let text = format!("{}:{}", std::process::id(), bytes.len());
    #[cfg(target_os = "linux")]
    let text = if bytes == b"made-up:peak-rss" {
        // Ask the kernel in the reader, without relying on a procfs mount.
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // getrusage writes the structure on success. On Linux ru_maxrss is KiB.
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
            0
        );
        unsafe { usage.assume_init() }.ru_maxrss.to_string()
    } else {
        text
    };
    Some(Ok(DocumentText {
        picture_long_side: None,
        format,
        title: None,
        text,
        parts: Vec::new(),
        gaps: Vec::new(),
    }))
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(8)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) fn fixture_scan(bytes: &[u8], idle: bool, out: &mut impl io::Write) -> io::Result<bool> {
    let kind = match bytes {
        b"made-up:idle-scan-dies" if !idle => 2, // Blank.
        b"made-up:scan-undrawable" => 3,         // Unreadable.
        b"made-up:idle-scan-dies" | b"made-up:scan-always-dies" => {
            // Start the image frame, then end before it contains a raster.
            out.write_all(&[1, 1, 0, 0, 0])?;
            out.flush()?;
            std::process::exit(1);
        }
        _ => return Ok(false),
    };
    out.write_all(&[kind])?;
    out.flush()?;
    Ok(true)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn scan_reader_failure_gets_one_foreground_retry() {
    use crate::{GapKind, Locator, PartKind, TextBuilder};

    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-failure")
            .unwrap();
    let root = dir.path();
    let mut builder = TextBuilder::new(1_000);
    builder.begin(
        PartKind::Page,
        "page 1",
        None,
        1,
        Locator::Page { number: 1 },
    );
    builder.gap(GapKind::PageWithoutText, Some("page 1".into()), 1);
    let base = Arc::new(builder.finish(Format::Pdf, None));
    let reader = DocumentReader::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT);
    let submit = |reader: &DocumentReader, bytes: &[u8], idle| {
        reader
            .read_scan(ScanInput {
                root,
                content: ContentKey::of(bytes),
                bytes,
                base: Arc::clone(&base),
                page: 1,
                idle,
                deadline: deadline(),
                #[cfg(any(target_os = "linux", windows))]
                prepare: |_| panic!("the fixture never returns an image to recognise"),
                #[cfg(any(target_os = "linux", windows))]
                model_storage: root,
            })
            .expect("saved scan result")
    };
    for (bytes, marked, clears_gap) in [
        (&b"made-up:idle-scan-dies"[..], true, true),
        (&b"made-up:scan-always-dies"[..], true, false),
        (&b"made-up:scan-undrawable"[..], false, false),
    ] {
        let content = ContentKey::of(bytes);
        let cached = DocumentReader::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT);
        let failed = submit(&reader, bytes, true);
        assert_eq!(failed.gaps[0].kind, GapKind::ScanUnreadable);
        assert_eq!(failed.scan_candidates().count(), 0);
        let (saved, retry) = reader.with_saved_scans_for_open(root, content, Arc::clone(&base));
        assert_eq!(failed, saved);
        assert_eq!(retry.contains(&1), marked);
        assert_eq!(submit(&cached, bytes, true), failed);
        assert!(
            cached.worker.lock().unwrap().is_none(),
            "idle read must use the saved verdict"
        );

        let retried = submit(&cached, bytes, false);
        assert_eq!(cached.worker.lock().unwrap().is_some(), marked);
        assert_eq!(retried.gaps.is_empty(), clears_gap);
        let (saved, retry) = reader.with_saved_scans_for_open(root, content, Arc::clone(&base));
        assert_eq!(retried, saved);
        assert!(retry.is_empty());

        let finished = DocumentReader::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT);
        assert_eq!(submit(&finished, bytes, false), retried);
        assert!(
            finished.worker.lock().unwrap().is_none(),
            "no third raster request"
        );
    }
}

fn submit(
    reader: &DocumentReader,
    root: &Path,
    bytes: &[u8],
    until: Instant,
) -> Result<Option<Arc<DocumentText>>, DocumentError> {
    reader.read(
        root,
        Format::Word,
        ContentKey::of(bytes),
        bytes.to_vec(),
        until,
    )
}

fn child_pid(text: &DocumentText) -> &str {
    text.text.split_once(':').unwrap().0
}

#[test]
fn document_process_keeps_work_after_deadline_and_reuses_one_child() {
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-reader")
            .unwrap();
    let root = directory.path();
    let reader = DocumentReader::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT);
    let first = submit(&reader, root, b"made-up:warm", deadline())
        .unwrap()
        .unwrap();
    let slow = b"made-up:slow";
    assert!(submit(
        &reader,
        root,
        slow,
        Instant::now() + Duration::from_millis(15)
    )
    .unwrap()
    .is_none());
    let queued = b"made-up:behind";
    assert!(submit(
        &reader,
        root,
        queued,
        Instant::now() + Duration::from_millis(15)
    )
    .unwrap()
    .is_none());
    // Neither caller remained waiting on the request. Both results should
    // appear on their own, without a second caller resubmitting the bytes.
    let until = deadline();
    let cached = loop {
        if let Some(result) = reader.known(root, Format::Word, &ContentKey::of(queued)) {
            break result.unwrap();
        }
        assert!(Instant::now() < until, "queued request was not cached");
        thread::sleep(Duration::from_millis(10));
    };
    let slow = reader
        .known(root, Format::Word, &ContentKey::of(slow))
        .unwrap()
        .unwrap();
    assert_eq!(child_pid(&first), child_pid(&slow));
    assert_eq!(child_pid(&first), child_pid(&cached));
}

#[test]
fn document_process_foreground_publishes_separate_readings_even_if_a_caller_leaves() {
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-reader")
            .unwrap();
    let root = directory.path();
    let reader = DocumentReader::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT);
    let search = |bytes: &[u8], at| {
        reader.read_for_search(
            root,
            Format::Email,
            ContentKey::of(bytes),
            bytes.to_vec(),
            at,
            true,
        )
    };
    let first = b"made-up:first";
    let ready = search(first, deadline()).unwrap().unwrap().unwrap();
    assert_eq!(
        reader.known(root, Format::Email, &ContentKey::of(first)),
        Some(Ok(Arc::clone(&ready)))
    );

    let slow = b"made-up:slow";
    assert!(search(slow, Instant::now() + Duration::from_millis(15))
        .unwrap()
        .is_none());
    let after = b"made-up:next-one";
    let next = search(after, deadline()).unwrap().unwrap().unwrap();
    let late = reader
        .known(root, Format::Email, &ContentKey::of(slow))
        .unwrap()
        .unwrap();
    assert_eq!(child_pid(&ready), child_pid(&next));
    assert_eq!(child_pid(&ready), child_pid(&late));
    for (text, bytes) in [
        (&ready, first.as_slice()),
        (&late, slow.as_slice()),
        (&next, after.as_slice()),
    ] {
        assert_eq!(
            text.text.split_once(':').unwrap().1,
            bytes.len().to_string()
        );
    }
}

/// Callers that gave up leave their documents in the queue. It takes only so
/// many bytes of them; who comes later waits for room, or gets no answer yet.
#[test]
fn document_process_queue_holds_a_limited_number_of_bytes() {
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-reader")
            .unwrap();
    let root = directory.path();
    let mut reader = DocumentReader::new(IDLE_TIMEOUT, Duration::from_secs(4));
    reader.queued_bytes = 40;
    submit(&reader, root, b"made-up:warm", deadline())
        .unwrap()
        .unwrap();
    let soon = || Instant::now() + Duration::from_millis(15);
    // The reader is busy with this one for four seconds; it isn't queued.
    assert!(submit(&reader, root, b"made-up:hang", soon())
        .unwrap()
        .is_none());
    let queued = || {
        let worker = reader.worker.lock().unwrap();
        let queue = worker.as_ref().unwrap().pending.queue.lock().unwrap();
        (queue.bytes, queue.flights.len())
    };
    while queued() != (0, 1) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(submit(&reader, root, &[b'a'; 30], soon())
        .unwrap()
        .is_none());
    assert_eq!(queued(), (30, 2));
    let refused = [b'b'; 30];
    assert!(submit(&reader, root, &refused, soon()).unwrap().is_none());
    assert_eq!(queued(), (30, 2), "no room for a second one");
    // When the reader goes on, a caller that still waits gets its turn.
    let late = submit(&reader, root, b"made-up:late", deadline()).unwrap();
    assert!(late.is_some());
    // The worker leaves the queue a moment after it has answered.
    let end = deadline();
    while queued() != (0, 0) {
        assert!(Instant::now() < end, "{:?}", queued());
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn document_process_crash_and_hang_end_reader_and_are_cached() {
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-reader")
            .unwrap();
    let root = directory.path();
    let reader = DocumentReader::new(IDLE_TIMEOUT, Duration::from_secs(2));
    let first = submit(&reader, root, b"made-up:warm", deadline())
        .unwrap()
        .unwrap();
    let crash = submit(&reader, root, b"made-up:crash", deadline()).unwrap_err();
    assert!(matches!(crash, DocumentError::ReaderEnded { .. }));
    let second = submit(&reader, root, b"made-up:new", deadline())
        .unwrap()
        .unwrap();
    assert_ne!(child_pid(&first), child_pid(&second));
    let hang = submit(&reader, root, b"made-up:hang", deadline()).unwrap_err();
    assert_eq!(hang, ended("document reader exceeded its time limit"));
    for (bytes, error) in [
        (b"made-up:crash".as_slice(), crash),
        (b"made-up:hang", hang),
    ] {
        assert_eq!(
            reader.known(root, Format::Word, &ContentKey::of(bytes)),
            Some(Err(error))
        );
    }
    let third = submit(&reader, root, b"made-up:again", deadline())
        .unwrap()
        .unwrap();
    assert_ne!(child_pid(&second), child_pid(&third));
}

#[test]
fn document_edit_worker_crash_and_hang_refuse_without_preventing_the_next_read() {
    let reader = DocumentReader::new(IDLE_TIMEOUT, Duration::from_secs(2));
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-edit")
            .unwrap();
    let mut before = submit(&reader, directory.path(), b"made-up:warm", deadline())
        .unwrap()
        .unwrap();
    for (marker, control) in [
        ("made-up:crash", "made-up:after-crash"),
        ("made-up:hang", "made-up:after-hang"),
    ] {
        let result = reader.edit(
            Format::Word,
            marker.as_bytes().to_vec(),
            EditRequest::new("old", "new"),
            deadline(),
        );
        assert_eq!(result.unwrap_err(), EditRefusal::ReaderEnded);
        let after = submit(&reader, directory.path(), control.as_bytes(), deadline())
            .unwrap()
            .unwrap();
        assert_ne!(child_pid(&before), child_pid(&after));
        before = after;
    }
}

#[test]
fn document_process_stops_allocating_at_the_memory_limit() {
    let mut reader = Reader::start(deadline()).unwrap();
    let request = || Request::native(Format::Word, Limits::default());
    assert!(reader
        .read(request(), b"made-up:warm".to_vec(), deadline())
        .is_ok());
    let result = reader.read(request(), b"made-up:memory".to_vec(), deadline());
    assert!(
        matches!(result, Err(DocumentError::ReaderEnded { .. })),
        "{result:?}"
    );
    assert_ne!(
        result,
        Err(ended("document reader exceeded its time limit"))
    );
}

#[test]
fn pdf_page_panic_is_an_unread_part_and_the_child_keeps_reading() {
    let mut reader = Reader::start(deadline()).unwrap();
    let request = Request::native(Format::Pdf, Limits::default());
    let bytes = crate::readers::pdf::tests::page_panic_pdf();
    let result = reader.read(request, bytes, deadline()).unwrap();
    assert!(result.text.contains("A page before the panic"));
    assert!(result.text.contains("A page after the panic"));
    assert_eq!(result.gaps[0].kind, crate::GapKind::UnreadPart);
    assert_eq!(result.gaps[0].place.as_deref(), Some("page 2"));
}

#[test]
fn pdf_stream_bombs_fail_one_read_without_ending_the_process() {
    use crate::readers::pdf::tests::{object_stream_pdf, page_stream_pdf, simple_pdf};

    let request = || Request::native(Format::Pdf, Limits::default());
    for (name, fixture) in [
        ("page content", page_stream_pdf as fn(usize) -> Vec<u8>),
        ("compressed catalog", object_stream_pdf),
    ] {
        let control = fixture(0);
        let bomb = fixture(65);
        let mut reader = Reader::start(deadline()).unwrap();
        assert!(
            reader
                .read(request(), control, deadline())
                .unwrap()
                .text
                .contains("A page of text"),
            "{name}"
        );
        let error = reader.read(request(), bomb, deadline()).unwrap_err();
        assert!(
            matches!(
                error,
                DocumentError::Damaged { .. } | DocumentError::UnpacksTooLarge { .. }
            ),
            "{name}: {error:?}"
        );
        assert!(reader
            .read(request(), simple_pdf(), deadline())
            .unwrap()
            .text
            .contains("A page of text"));
        #[cfg(target_os = "linux")]
        {
            let peak_kib: usize = reader
                .read(request(), b"made-up:peak-rss".to_vec(), deadline())
                .unwrap()
                .text
                .parse()
                .unwrap();
            println!("{name} bomb: reader peak {peak_kib} KiB");
            assert!((1..1024 * 1024).contains(&peak_kib));
        }
    }
}

#[test]
fn document_process_idle_timeout_releases_child() {
    let directory =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-doc-reader")
            .unwrap();
    let root = directory.path();
    let reader = DocumentReader::new(Duration::from_millis(75), DOCUMENT_TIMEOUT);
    let first = submit(&reader, root, b"made-up:first", deadline())
        .unwrap()
        .unwrap();
    // Every read starts the idle time anew, so a stalled machine gets a longer
    // pause each round instead of more frequent looks.
    let mut pause = Duration::from_millis(150);
    loop {
        thread::sleep(pause);
        let input = format!("made-up:after {pause:?}");
        let next = submit(&reader, root, input.as_bytes(), deadline())
            .unwrap()
            .unwrap();
        if child_pid(&next) != child_pid(&first) {
            break;
        }
        pause *= 2;
        assert!(
            pause < Duration::from_secs(20),
            "the idle reader never ended"
        );
    }
}

#[test]
fn document_process_measure_start_and_transfer() {
    let request = || Request::native(Format::Word, Limits::default());
    let small = b"made-up:warm".to_vec();
    let mut sample = vec![b'x'; 10 << 20];
    sample[..small.len()].copy_from_slice(&small);
    let mut start = Instant::now();
    let mut reader = Reader::start(deadline()).unwrap();
    reader.read(request(), small.clone(), deadline()).unwrap();
    let first = start.elapsed();
    drop(reader);
    start = Instant::now();
    let mut reader = Reader::start(deadline()).unwrap();
    reader.read(request(), small.clone(), deadline()).unwrap();
    let restarted = start.elapsed();
    start = Instant::now();
    reader.read(request(), small, deadline()).unwrap();
    let reused = start.elapsed();
    start = Instant::now();
    let text = reader.read(request(), sample, deadline()).unwrap();
    let large = start.elapsed();
    assert!(text.text.ends_with(":10485760"));
    println!("document reader first launch + small frame {first:?}; restart {restarted:?}; warm small frame {reused:?}; warm 10 MiB frame {large:?}");
}
