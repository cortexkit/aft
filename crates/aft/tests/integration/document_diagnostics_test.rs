use super::{configure_grep, tool, zip, AftProcess};
use serde_json::json;
use std::fs;

fn compound_with_stream(stream: &str) -> Vec<u8> {
    // A version 3 Compound File, with one directory sector, one FAT sector,
    // and one named empty stream. No Word or PowerPoint content is needed to
    // test recognition from the directory type and stream name.
    const END: u32 = 0xffff_fffe;
    const FREE: u32 = 0xffff_ffff;
    let mut bytes = vec![0; 1536];
    fn word(bytes: &mut [u8], at: usize, value: u16) {
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn dword(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[..8].copy_from_slice(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]);
    for (offset, value) in [(24, 0x3e), (26, 3), (28, 0xfffe), (30, 9), (32, 6)] {
        word(&mut bytes, offset, value);
    }
    for (offset, value) in [(44, 1), (56, 4096), (60, END), (68, END), (76, 1)] {
        dword(&mut bytes, offset, value);
    }
    bytes[80..512].fill(0xff);
    for (base, name, kind, child) in [(512, "Root Entry", 5, 1), (640, stream, 2, FREE)] {
        let name: Vec<_> = name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        bytes[base..base + name.len()].copy_from_slice(&name);
        word(&mut bytes, base + 64, name.len() as u16);
        bytes[base + 66] = kind;
        bytes[base + 67] = 1;
        for (offset, value) in [(68, FREE), (72, FREE), (76, child), (116, END)] {
            dword(&mut bytes, base + offset, value);
        }
    }
    bytes[1024..].fill(0xff);
    dword(&mut bytes, 1024, END);
    dword(&mut bytes, 1028, 0xffff_fffd);
    bytes
}

#[test]
fn document_tools_diagnose_a_cut_off_pdf_without_losing_its_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut-off.pdf");
    let pdf = include_bytes!("../fixtures/document-two-pages.pdf");
    // Cut off the catalog itself; cutting later can leave a readable page.
    fs::write(&path, &pdf[..32]).unwrap();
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
                .unwrap_or_else(|| panic!("{name} {}: {reply}", path.display()));
            let rendered = display
                .lines()
                .find_map(|line| line.find(format).map(|start| &line[start..]))
                .unwrap_or_else(|| panic!("{name} {}: {reply}", path.display()));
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
