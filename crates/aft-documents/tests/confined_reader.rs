//! A document reader keeps working after it has given up files, the network and
//! other programs. This program is the reader too, as AFT's own is in AFT: only
//! a process that starts like AFT's has the one thread that Linux asks for.

use std::process::ExitCode;

#[cfg(not(unix))]
fn main() -> ExitCode {
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((first, rest)) = args.split_first() {
        #[cfg(target_os = "macos")]
        if first == aft_documents::process::RECOGNISER_ENTRY_ARG {
            return aft_documents::process::run_recogniser_entry(rest);
        }
        if first == aft_documents::process::ENTRY_ARG {
            return aft_documents::process::run_entry(rest);
        }
    }
    confined::every_format_is_read();
    #[cfg(target_os = "macos")]
    confined::recogniser_box_denies_files_and_connections();
    #[cfg(target_os = "macos")]
    if let Some(path) = std::env::var_os("AFT_TEST_SCAN_PDF") {
        confined::measure_scans(path);
    }
    println!("confined_reader: every format is read by a confined process");
    ExitCode::SUCCESS
}

#[cfg(unix)]
mod confined {
    use std::io::{Cursor, Write};
    use std::time::{Duration, Instant};

    use aft_documents::process::DocumentReader;
    use aft_documents::Format;
    use aft_store::ContentKey;

    #[cfg(target_os = "macos")]
    pub fn recogniser_box_denies_files_and_connections() {
        let directory =
            aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-box")
                .unwrap();
        assert!(
            aft_documents::process::verify_recogniser_box(directory.path()),
            "the scan recogniser did not prove its sandbox"
        );
        println!("confined_reader: scan recogniser proved its file and network restrictions");
    }

    pub fn every_format_is_read() {
        let directory =
            aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-confined")
                .unwrap();
        let reader = DocumentReader::global();
        let pdf = include_bytes!("files/two-pages.pdf").to_vec();
        let calc = include_bytes!("files/calc.ods").to_vec();
        let letter = b"From: a@example.org\r\nDate: Fri, 1 Jan 2027 10:00:00 +0100\r\nSubject: Lease\r\nContent-Type: text/plain; charset=iso-8859-9\r\n\r\nKira s\xf6zle\xfemesi\r\n".to_vec();
        for (format, bytes, expected) in [
            // The PDF reader loads fonts and falls back to its own ones.
            (Format::Pdf, pdf, ""),
            (Format::OpenSheet, calc, ""),
            (Format::Email, letter, "Kira s\u{f6}zle\u{15f}mesi"),
            (Format::Word, word(), "A clause about the deposit"),
        ] {
            let text = reader
                .read(
                    directory.path(),
                    format,
                    ContentKey::of(&bytes),
                    bytes,
                    Instant::now() + Duration::from_secs(20),
                )
                .unwrap_or_else(|error| panic!("{format:?}: {error:?}"))
                .unwrap_or_else(|| panic!("{format:?}: no answer in time"));
            assert!(!text.text.trim().is_empty(), "{format:?}");
            assert!(text.text.contains(expected), "{format:?}: {}", text.text);
        }
        let readers = children();
        assert!(
            !readers.is_empty(),
            "the reader stays for the next document"
        );
        for pid in readers {
            assert!(is_confined(pid), "reader {pid} runs without confinement");
        }
    }

    #[cfg(target_os = "macos")]
    pub fn measure_scans(path: std::ffi::OsString) {
        use aft_documents::process::ScanInput;
        use aft_documents::{GapKind, Locator, PartKind, PartSource};
        use std::sync::Arc;

        let fixture = std::fs::read(path).unwrap();
        let key = ContentKey::of(&fixture);
        let directory = aft_base::private_storage::create_temp_dir_in(
            &std::env::temp_dir(),
            "aft-scan-fixture",
        )
        .unwrap();
        let reader = DocumentReader::global();
        let base = reader
            .read(
                directory.path(),
                Format::Pdf,
                key,
                fixture.clone(),
                Instant::now() + Duration::from_secs(20),
            )
            .unwrap()
            .unwrap();
        let scan_pages: Vec<_> = base.scan_candidates().map(|page| page.number).collect();
        assert_eq!(scan_pages, [1, 2, 3, 4, 5, 6, 7, 8]);

        let truth = [
            "Fünf grüne Körbe Für die Mühle Betrag 8732 Euro",
            "Çığlık ve ışık Küçük gölün suyu Yıllık aidat 2436 lira",
            "The alder lantern An unusual receipt The balance is 7352 coins",
            "Μια πράσινη λάμπα Ο λογαριασμός είναι 4827 δραχμές",
            "Birch valley Western ridge Number 1254 Maple river Eastern shore Number 9276",
            "Rotated lantern Reference 3107",
            "Faint pencil Order number 4502",
            "",
        ];
        let mut failed = Vec::new();
        for (&page, expected) in scan_pages.iter().zip(truth) {
            let started = Instant::now();
            let text = reader.read_scan(ScanInput {
                root: directory.path(),
                content: key,
                bytes: &fixture,
                base: Arc::clone(&base),
                page,
                idle: false,
                deadline: started + Duration::from_secs(if page == 1 { 95 } else { 23 }),
            });
            let elapsed = started.elapsed().as_secs_f64();
            let (error, lines, lowest, covered) =
                reader.scan_measurement(directory.path(), key, page);
            let error = error.as_deref().unwrap_or("none");
            let lowest = lowest.map_or_else(|| "n/a".into(), |score| format!("{score:.3}"));
            let covered =
                covered.map_or_else(|| "n/a".into(), |share| format!("{:.1}%", share * 100.0));
            let footprint = children()
                .iter()
                .filter_map(|&pid| footprint(pid))
                .max()
                .unwrap_or(0);
            let Some(text) = text else {
                println!("scan page {page}: no answer, error={error}, lines={lines}, lowest={lowest}, covered={covered}, {elapsed:.3}s, footprint {footprint} bytes");
                failed.push(page);
                continue;
            };
            let mut parts = text.parts.iter().filter(|part| part.kind == PartKind::Page);
            let part = parts
                .find(|part| part.locator == Locator::Page { number: page })
                .unwrap();
            let start = part.first_line as usize;
            let end = parts.next().map_or_else(
                || text.text.lines().count(),
                |next| next.first_line as usize - 1,
            );
            let actual: Vec<_> = text
                .text
                .lines()
                .enumerate()
                .filter(|(index, _)| (start..end).contains(index))
                .flat_map(|(_, line)| line.split_whitespace())
                .collect();
            let expected: Vec<_> = expected.split_whitespace().collect();
            let words = matched(&expected, &actual, |word| {
                !word.bytes().all(|b| b.is_ascii_digit())
            });
            let numbers = matched(&expected, &actual, |word| {
                word.bytes().all(|b| b.is_ascii_digit())
            });
            let source = part.source == Some(PartSource::Scan);
            let unreadable = text.gaps.iter().any(|gap| {
                gap.kind == GapKind::ScanUnreadable && gap.place.as_deref() == Some(&part.label)
            });
            let correct = match page {
                4 => unreadable && !source,
                8 => {
                    !source
                        && !unreadable
                        && text
                            .scan_candidates()
                            .all(|candidate| candidate.number != page)
                }
                5 => source && actual == expected,
                _ => source && words.0 * 5 >= words.1 * 4 && numbers.0 == numbers.1,
            };
            println!("scan page {page}: words {}/{}, numbers {}/{}, recognized={source}, unreadable={unreadable}, error={error}, lines={lines}, lowest={lowest}, covered={covered}, {elapsed:.3}s, footprint {footprint} bytes", words.0, words.1, numbers.0, numbers.1);
            if !correct {
                failed.push(page);
            }
        }
        assert!(
            failed.is_empty(),
            "scan fixture pages that failed: {failed:?}"
        );
    }

    #[cfg(target_os = "macos")]
    fn matched(
        expected: &[&str],
        actual: &[&str],
        include: impl Fn(&str) -> bool,
    ) -> (usize, usize) {
        let mut actual = actual.to_vec();
        let mut correct = 0;
        let mut total = 0;
        for &word in expected.iter().filter(|&&word| include(word)) {
            total += 1;
            if let Some(index) = actual.iter().position(|&candidate| candidate == word) {
                correct += 1;
                actual.swap_remove(index);
            }
        }
        (correct, total)
    }

    #[cfg(target_os = "macos")]
    fn footprint(pid: i32) -> Option<u64> {
        let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        let rc =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
        (rc == 0).then(|| unsafe { usage.assume_init() }.ri_phys_footprint)
    }

    fn word() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, value) in [
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
            ),
            (
                "word/document.xml",
                r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>A clause about the deposit</w:t></w:r></w:p></w:body></w:document>"#,
            ),
        ] {
            zip.start_file(name, options).unwrap();
            zip.write_all(value.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[cfg(target_os = "linux")]
    fn children() -> Vec<i32> {
        let parent = std::process::id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|pid: &i32| {
                // Another process can end between the listing and this read.
                std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|status| {
                    status
                        .lines()
                        .any(|line| line.split_whitespace().eq(["PPid:", parent.as_str()]))
                })
            })
            .collect()
    }

    /// `2` is seccomp's filter mode.
    #[cfg(target_os = "linux")]
    fn is_confined(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap()
            .lines()
            .any(|line| line.split_whitespace().eq(["Seccomp:", "2"]))
    }

    #[cfg(target_os = "macos")]
    fn children() -> Vec<i32> {
        let mut pids = [0i32; 64];
        let count = unsafe {
            libc::proc_listchildpids(
                libc::getpid(),
                pids.as_mut_ptr().cast(),
                std::mem::size_of_val(&pids) as i32,
            )
        };
        assert!(count >= 0);
        pids[..count as usize].to_vec()
    }

    #[cfg(target_os = "macos")]
    fn is_confined(pid: i32) -> bool {
        extern "C" {
            // With no operation it only tells whether the process has a sandbox.
            fn sandbox_check(pid: i32, operation: *const libc::c_char, kind: i32, ...) -> i32;
        }
        unsafe { sandbox_check(pid, std::ptr::null(), 0) == 1 }
    }
}
