use super::{configure_grep, tool, zip, AftProcess};
use serde_json::json;
use std::fs;

fn compound_with_stream(stream: &str) -> Vec<u8> {
    // Keep the real compound directory and allocation table. Its stream
    // content is irrelevant: the refusal only needs to identify the format.
    let mut bytes = include_bytes!("../../../aft-documents/tests/files/calc.xls").to_vec();
    let workbook: Vec<_> = "Workbook\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let at = bytes
        .windows(workbook.len())
        .position(|name| name == workbook)
        .unwrap();
    let name: Vec<_> = stream
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    bytes[at..at + 64].fill(0);
    bytes[at..at + name.len()].copy_from_slice(&name);
    bytes[at + 64..at + 66].copy_from_slice(&(name.len() as u16).to_le_bytes());
    bytes
}

#[test]
fn document_tools_diagnose_a_cut_off_pdf_without_losing_its_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut-off.pdf");
    let pdf = include_bytes!("../fixtures/document-two-pages.pdf");
    fs::write(&path, &pdf[..pdf.len() / 2]).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let damaged = "The file is damaged or incomplete, so AFT can't read its text.";

    let grep = tool(&mut aft, "grep", json!({"path":path,"pattern":"telescope"}));
    assert!(grep.to_string().contains(damaged), "{grep}");
    let reply = tool(&mut aft, "read", json!({"path":path}));
    assert!(reply.to_string().contains(damaged), "{reply}");
    assert_eq!(reply["document_damaged"], true, "{reply}");
    assert!(reply.to_string().contains("application/pdf"), "{reply}");
    assert!(!reply.to_string().contains("Render its pages"), "{reply}");
}

#[test]
fn document_tools_give_the_same_conversion_advice_for_unsupported_formats() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let cases = [
        (
            "archive.doc",
            compound_with_stream("WordDocument"),
            "Word document (.doc)",
            "textutil -convert docx",
        ),
        (
            "renamed.doc",
            compound_with_stream("PowerPoint Document"),
            "PowerPoint presentation (.ppt)",
            "soffice --headless --convert-to pptx",
        ),
        (
            "rich-text.rtf",
            br"{\rtf1\ansi A typographic document.}".to_vec(),
            "Rich Text Format (.rtf)",
            "textutil -convert docx",
        ),
        (
            "writing.pages",
            zip(&[(
                "index.xml",
                r#"<sl:document xmlns:sl="http://developer.apple.com/namespaces/sl"/>"#,
            )]),
            "Apple Pages document (.pages)",
            "export it as .docx",
        ),
        (
            "tables.numbers",
            zip(&[(
                "index.xml",
                r#"<ls:document xmlns:ls="http://developer.apple.com/namespaces/ls"/>"#,
            )]),
            "Apple Numbers spreadsheet (.numbers)",
            "export it as .xlsx",
        ),
        (
            "talk.key",
            zip(&[(
                "index.apxl",
                r#"<key:presentation xmlns:key="http://developer.apple.com/namespaces/keynote2"/>"#,
            )]),
            "Apple Keynote presentation (.key)",
            "export it as .pptx",
        ),
    ];
    for (name, bytes, format, advice) in cases {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        let mut message = None;
        for name in ["read", "outline", "zoom"] {
            let args = if name == "zoom" {
                json!({"batch":[{"target":path,"symbols":["first"]}]})
            } else if name == "read" {
                json!({"path":path})
            } else {
                json!({"target":path})
            };
            let reply = tool(&mut aft, name, args);
            let display = reply["text"]
                .as_str()
                .or_else(|| reply["message"].as_str())
                .unwrap_or_else(|| panic!("{name}: {reply}"));
            let rendered = display
                .lines()
                .find_map(|line| line.find(format).map(|start| &line[start..]))
                .unwrap_or_else(|| panic!("{name}: {reply}"));
            assert!(rendered.contains(advice), "{name}: {reply}");
            if let Some(expected) = &message {
                assert_eq!(rendered, expected, "{name}: {reply}");
            } else {
                message = Some(rendered.to_owned());
            }
        }
    }
    let fake = dir.path().join("plain.rtf");
    fs::write(&fake, "This is plain text.\n").unwrap();
    assert!(tool(&mut aft, "read", json!({"path":fake}))
        .to_string()
        .contains("This is plain text."));
    let fake = dir.path().join("archive.pages");
    fs::write(&fake, zip(&[("data.txt", "Not a Pages file.")])).unwrap();
    let reply = tool(&mut aft, "read", json!({"path":fake}));
    assert_eq!(reply["binary"], true, "{reply}");
    assert!(!reply.to_string().contains("export it"), "{reply}");
}
