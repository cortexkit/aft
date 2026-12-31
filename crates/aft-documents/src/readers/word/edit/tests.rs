use std::io::{Cursor, Read, Write};

use super::*;
use crate::Format;

mod rules;

const WORD: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const ID: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

// Small, hand-written Office parts: the producer-specific files are exercised
// separately so these tests can assert exact spelling and offsets.
pub(in crate::readers::word) fn document(
    body: &str,
    related: &str,
    extras: &[(&str, &str)],
) -> Vec<u8> {
    let main =
        format!("<w:document xmlns:w='{WORD}' xmlns:r='{ID}'><w:body>{body}</w:body></w:document>");
    let rels = format!("<Relationships xmlns='{RELS}'><Relationship Id='rDoc' Type='{ID}/officeDocument' Target='word/document.xml'/></Relationships>");
    let doc_rels = format!("<Relationships xmlns='{RELS}'>{related}</Relationships>");
    let mut zip = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("[Content_Types].xml", "<Types xmlns='http://schemas.openxmlformats.org/package/2006/content-types'><Override PartName='/word/document.xml' ContentType='application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml'/></Types>"),
        ("_rels/.rels", &rels),
        ("word/document.xml", &main),
        ("word/_rels/document.xml.rels", &doc_rels),
    ].into_iter().chain(extras.iter().copied()) {
        zip.start_file(name, ::zip::write::SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Deflated)).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn part(bytes: &[u8], name: &str) -> String {
    let mut archive = ::zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut out = String::new();
    archive
        .by_name(name)
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    out
}

#[test]
fn document_edit_words_replace_only_their_xml_bytes_and_keep_the_first_runs_format() {
    let body = "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>3</w:t></w:r><!-- no change --><w:r><w:lastRenderedPageBreak/></w:r><w:r><w:t xml:space='preserve'>0 days &amp; more</w:t></w:r></w:p>";
    let bytes = document(
        body,
        "",
        &[
            ("custom/untouched.xml", "<extra/>"),
            ("custom/another.xml", "<more different='yes'/>"),
            ("word/media/opaque.bin", "untouched opaque data"),
            ("word/theme/theme1.xml", "<theme/>"),
            ("word/fontTable.xml", "<fontTable/>"),
        ],
    );
    let edited = edit(
        bytes.clone(),
        EditRequest {
            old: "30 days & more\n",
            new: "14 days & more\n",
        },
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(edited.text.text, "14 days & more\n");
    assert_eq!(
        part(&edited.bytes, "word/document.xml"),
        part(&bytes, "word/document.xml")
            .replace(">3<", ">14<")
            .replace(">0 days", "> days")
    );
    assert_eq!(part(&edited.bytes, "custom/untouched.xml"), "<extra/>");
    let mut before = ::zip::ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut after = ::zip::ZipArchive::new(Cursor::new(&edited.bytes)).unwrap();
    assert_eq!(before.len(), after.len());
    for index in 0..before.len() {
        let mut a = before.by_index_raw(index).unwrap();
        let mut b = after.by_index_raw(index).unwrap();
        let name = a.name().unwrap().into_owned();
        assert_eq!(name, b.name().unwrap());
        if name == "word/document.xml" {
            continue;
        }
        let (mut original, mut copied) = (Vec::new(), Vec::new());
        a.read_to_end(&mut original).unwrap();
        b.read_to_end(&mut copied).unwrap();
        assert_eq!(copied, original, "compressed data for {name}");
    }
}

#[test]
fn generated_single_line_edits_are_refused_or_round_trip_to_the_original_text() {
    let choices = [
        "copper",
        "one two",
        "über",
        "ikindi",
        "絵",
        "keep & this",
        "value < six",
    ];
    let replacements = [
        "more & < less >",
        "fourteen",
        "a\tb",
        "break<br>here",
        "two words",
        "λ",
        "",
    ];
    let mut seed = 0xb64f_a803_13e2_9174_u64;
    let mut pick = |n| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed as usize) % n
    };
    let limits = Limits::default();
    let mut successes = 0;
    for seed in 0..96 {
        let mut body = String::new();
        let mut text = String::new();
        let line_count = 2 + pick(4);
        let change = pick(line_count);
        let mut target = None;
        for line in 0..line_count {
            let a = choices[pick(choices.len())];
            let b = choices[pick(choices.len())];
            let label = format!("l{line}: ");
            let a_xml = crate::edit::xml::escape(a).unwrap();
            let b_xml = crate::edit::xml::escape(b).unwrap();
            body.push_str(&format!("<w:p><w:r><w:t xml:space='preserve'>{label}</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>{a_xml}</w:t><w:lastRenderedPageBreak/></w:r><w:r><w:t xml:space='preserve'> {b_xml}</w:t></w:r></w:p>"));
            if line == change {
                target = Some(text.len() + label.len()..text.len() + label.len() + a.len());
            }
            text.push_str(&format!("{label}{a} {b}\n"));
        }
        let mut new = text.clone();
        new.replace_range(target.unwrap(), replacements[pick(replacements.len())]);
        let bytes = document(&body, "", &[]);
        match edit(
            bytes,
            EditRequest {
                old: &text,
                new: &new,
            },
            &limits,
        ) {
            Ok(result) => {
                successes += 1;
                assert_eq!(
                    crate::read(Format::Word, &result.bytes, &limits)
                        .unwrap()
                        .text,
                    new,
                    "generated case {seed}"
                );
                let back = edit(
                    result.bytes,
                    EditRequest {
                        old: &new,
                        new: &text,
                    },
                    &limits,
                )
                .unwrap_or_else(|e| panic!("generated case {seed} could not be reversed: {e}"));
                assert_eq!(back.text.text, text, "generated case {seed}");
            }
            Err(error) => assert!(
                !matches!(
                    error,
                    EditRefusal::Damaged | EditRefusal::StaleText | EditRefusal::ReaderEnded
                ),
                "generated case {seed}: {error}"
            ),
        }
    }
    assert!(
        successes >= 80,
        "only {successes} of the simple generated edits were accepted"
    );
}

#[test]
fn edit_damaged_stale_read_only_and_small_limits_are_refusals() {
    let limit = Limits::default();
    let req = EditRequest {
        old: "old\n",
        new: "new\n",
    };
    let word = Format::Word;
    assert_eq!(
        crate::edit::run(word, b"PK broken".to_vec(), req, &limit).unwrap_err(),
        EditRefusal::Damaged
    );
    assert_eq!(
        crate::edit::run(Format::OldExcel, Vec::new(), req, &limit).unwrap_err(),
        EditRefusal::ReadOnlyFormat
    );
    let bytes = document("<w:p><w:r><w:t>real</w:t></w:r></w:p>", "", &[]);
    assert_eq!(
        crate::edit::run(word, bytes.clone(), req, &limit).unwrap_err(),
        EditRefusal::StaleText
    );
    for limits in [
        Limits {
            file_bytes: bytes.len() as u64 - 1,
            ..limit
        },
        Limits {
            unpacked_bytes: bytes.len() as u64 / 2,
            ..limit
        },
        Limits {
            text_bytes: 3,
            ..limit
        },
    ] {
        assert_eq!(
            crate::edit::run(word, bytes.clone(), req, &limits).unwrap_err(),
            EditRefusal::Limit
        );
    }
}

#[test]
#[ignore = "run with tests/word-edit-interop.py and external readers"]
fn word_edit_interop_generate() {
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };

    let directory = PathBuf::from(std::env::var_os("AFT_WORD_INTEROP_DIR").unwrap());
    for path in fs::read_dir(&directory).unwrap() {
        let path = path.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("replace") {
            continue;
        }
        let instructions = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = instructions.lines().collect();
        let [old, new] = lines.as_slice() else {
            panic!("invalid made-up fixture instructions");
        };
        let bytes = fs::read(path.with_extension("docx")).unwrap();
        let text = crate::read(Format::Word, &bytes, &Limits::default())
            .unwrap()
            .text;
        let edited = text.replace(old, new);
        assert_ne!(text, edited);
        let result = crate::DocumentReader::global()
            .edit(
                Format::Word,
                bytes,
                EditRequest {
                    old: &text,
                    new: &edited,
                },
                Instant::now() + Duration::from_secs(8),
            )
            .unwrap()
            .unwrap();
        fs::write(path.with_extension("edited.docx"), result.bytes).unwrap();
    }
}
