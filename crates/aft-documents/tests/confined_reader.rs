//! A document reader keeps working after it has given up files, the network and
//! other programs. This program is the reader too, as AFT's own is in AFT: only
//! a process that starts like AFT's has the one thread that Linux asks for.

use std::process::ExitCode;

#[cfg(not(unix))]
fn main() -> ExitCode {
    ExitCode::SUCCESS
}

#[cfg(unix)]
const PROBE_ARG: &str = "--probe-confinement";

#[cfg(unix)]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((first, rest)) = args.split_first() {
        if first == aft_documents::process::ENTRY_ARG {
            return aft_documents::process::run_entry(rest);
        }
        if first == PROBE_ARG {
            let parent = rest[0].to_str().unwrap().parse().unwrap();
            return aft_documents::process::probe_confinement(parent);
        }
    }
    let probe = std::process::Command::new(std::env::current_exe().unwrap())
        .args([PROBE_ARG, &std::process::id().to_string()])
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        probe.success(),
        "a reader still reaches a file, the network or another program: {probe}"
    );
    confined::every_format_is_read();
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
}
