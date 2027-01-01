use std::io::{Cursor, Read, Write};

use super::*;
use crate::Format;

mod rules;
mod tracked;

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
        EditRequest::new("30 days & more\n", "14 days & more\n"),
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
    generated_edits(false);
}

fn generated_edits(tracking: bool) {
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
        let bytes = if tracking {
            tracked::document(&body, "", &[])
        } else {
            document(&body, "", &[])
        };
        let request = EditRequest::new(&text, &new);
        let request = if tracking {
            request.with_author(tracked::AUTHOR)
        } else {
            request
        };
        match edit(bytes, request, &limits) {
            Ok(result) => {
                successes += 1;
                assert_eq!(
                    crate::read(Format::Word, &result.bytes, &limits)
                        .unwrap()
                        .text,
                    new,
                    "generated case {seed}"
                );
                if tracking {
                    tracked::assert_rejects_to(&result.bytes, &text);
                } else {
                    let back = edit(result.bytes, EditRequest::new(&new, &text), &limits)
                        .unwrap_or_else(|e| {
                            panic!("generated case {seed} could not be reversed: {e}")
                        });
                    assert_eq!(back.text.text, text, "generated case {seed}");
                }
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
    let req = EditRequest::new("old\n", "new\n");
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

    let input = PathBuf::from(std::env::var_os("AFT_WORD_INTEROP_INPUT_DIR").unwrap());
    let output = PathBuf::from(std::env::var_os("AFT_WORD_INTEROP_OUTPUT_DIR").unwrap());
    assert!(
        input.is_absolute() && output.is_absolute(),
        "pass absolute paths to the fixture runner"
    );
    fs::create_dir_all(&output).unwrap();
    let (mut cases, mut failures) = (0, Vec::new());
    for path in fs::read_dir(&input).unwrap() {
        let path = path.unwrap().path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(case) = name.strip_suffix(".plan.json") else {
            continue;
        };
        let before = format!("{case}.before.docx");
        let after = format!("{case}.after.docx");
        let mut plan: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(plan["before"], before);
        assert_eq!(plan["after"], after);
        let old = plan["old"].as_str().unwrap();
        let new = plan["new"].as_str().unwrap();
        let bytes = fs::read(input.join(&before)).unwrap();
        cases += 1;
        let text = match crate::read(Format::Word, &bytes, &Limits::default()) {
            Ok(result) => result.text,
            Err(error) => {
                failures.push(format!("{case}: initial read failed: {error}"));
                continue;
            }
        };
        if text.matches(old).count() != 1 {
            failures.push(format!(
                "{case}: expected one occurrence of {old:?}, read {text:?}"
            ));
            continue;
        }
        let is_list = plan["edit"] == "list-before";
        let edited = if is_list {
            let line = text
                .split_inclusive('\n')
                .find(|line| line.trim_end_matches('\n').ends_with(old))
                .unwrap();
            let mark = line.trim_end_matches('\n').strip_suffix(old).unwrap();
            assert!(!mark.is_empty(), "the target must be an item in a list");
            text.replace(line, &format!("{mark}{new}\n{line}"))
        } else {
            text.replace(old, new)
        };
        assert_ne!(text, edited);
        fs::write(output.join(before), &bytes).unwrap();
        let request = EditRequest::new(&text, &edited);
        let request = if plan["tracked"] == true {
            request.with_author(tracked::AUTHOR)
        } else {
            request
        };
        let result = crate::DocumentReader::global().edit(
            Format::Word,
            bytes,
            request,
            Instant::now() + Duration::from_secs(8),
        );
        let result = match result {
            Ok(Some(edited)) => edited,
            Ok(None) => {
                failures.push(format!("{case}: edit timed out"));
                continue;
            }
            Err(error) => {
                failures.push(format!(
                    "{case}: edit refused: {error:?}; requested {edited:?} from {text:?}"
                ));
                continue;
            }
        };
        if is_list {
            assert_eq!(
                result.notes,
                [crate::EditNote::ListNumbersChanged { count: 2 }]
            );
        } else {
            assert_eq!(result.text.text, edited);
        }
        plan["aft_original"] = text.into();
        plan["aft_planned"] = edited.into();
        plan["aft_actual"] = result.text.text.into();
        fs::write(output.join(after), result.bytes).unwrap();
        fs::write(output.join(name), serde_json::to_vec_pretty(&plan).unwrap()).unwrap();
    }
    assert!(cases > 0, "no made-up interchange fixtures were found");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("Prepared {cases} before/after Word file pairs and their edit plans");
}
