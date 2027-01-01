use std::io::Write;

use pdf_oxide::editor::{
    DocumentEditor, EncryptionAlgorithm, EncryptionConfig, Permissions, SaveOptions,
};

use super::*;

const FONT: &str =
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>";
const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R >>";

struct Pdf {
    objects: Vec<Vec<u8>>,
    pages: Vec<usize>,
}

impl Pdf {
    fn new() -> Self {
        Self {
            objects: vec![
                CATALOG.as_bytes().to_vec(),
                Vec::new(),
                FONT.as_bytes().to_vec(),
            ],
            pages: Vec::new(),
        }
    }

    fn add(&mut self, object: impl AsRef<[u8]>) -> usize {
        self.objects.push(object.as_ref().to_vec());
        self.objects.len()
    }

    fn stream(&mut self, dict: &str, data: &[u8]) -> usize {
        self.add(stream(dict, data))
    }

    fn page(&mut self, contents: &str, resources: &str, other: &str) -> usize {
        let id = self.add(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> {resources} >> {contents} {other} >>"));
        self.pages.push(id);
        id
    }

    fn text(&mut self, instructions: &str, other: &str) -> usize {
        let id = self.stream("", instructions.as_bytes());
        self.page(&format!("/Contents {id} 0 R"), "", other)
    }

    fn header(&mut self) -> (Vec<u8>, Vec<usize>) {
        let kids: String = self.pages.iter().map(|id| format!("{id} 0 R ")).collect();
        self.objects[1] = format!(
            "<< /Type /Pages /Kids [{kids}] /Count {} >>",
            self.pages.len()
        )
        .into_bytes();
        let mut bytes = b"%PDF-1.7\n%\xd0\xd1\xd2\xd3\n".to_vec();
        let mut offsets = vec![0];
        for (index, object) in self.objects.iter().enumerate() {
            if object.is_empty() {
                offsets.push(0);
                continue;
            }
            offsets.push(bytes.len());
            writeln!(bytes, "{} 0 obj", index + 1).unwrap();
            bytes.extend_from_slice(object);
            bytes.extend_from_slice(b"\nendobj\n");
        }
        (bytes, offsets)
    }

    fn finish(mut self, trailer: &str) -> Vec<u8> {
        let (mut bytes, offsets) = self.header();
        let xref = bytes.len();
        let size = offsets.len();
        writeln!(bytes, "xref\n0 {size}\n0000000000 65535 f ").unwrap();
        for offset in &offsets[1..] {
            writeln!(bytes, "{offset:010} 00000 n ").unwrap();
        }
        writeln!(
            bytes,
            "trailer\n<< /Size {size} /Root 1 0 R {trailer} >>\nstartxref\n{xref}\n%%EOF"
        )
        .unwrap();
        bytes
    }
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn one_line(line: &str) -> String {
    format!("BT /F1 12 Tf 72 710 Td ({line}) Tj ET")
}

#[cfg(target_os = "macos")]
pub(super) fn unembedded_helvetica() -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.text("BT /F1 30 Tf 72 710 Td (Birch lantern 7352) Tj ET", "");
    pdf.finish("")
}

pub(crate) fn simple_pdf() -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.text(&one_line("A page of text"), "");
    pdf.finish("")
}

pub(crate) fn page_panic_pdf() -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.text(&one_line("A page before the panic"), "");
    pdf.text("% Synthetic parser panic\n", "");
    pdf.text(&one_line("A page after the panic"), "");
    pdf.finish("")
}

#[test]
fn pages_have_labels_title_and_bookmarks_at_their_lines() {
    let mut pdf = Pdf::new();
    let first = pdf.text("BT /F1 12 Tf 72 710 Td 20 TL (Before the section) Tj T* (Some Title) Tj T* (First body) Tj ET", "");
    let second = pdf.text(&one_line("Second body"), "");
    let labels = pdf.add("<< /Nums [0 << /S /D >> 1 << /S /r /St 4 >>] >>");
    let info = pdf.add("<< /Title (A document title) >>");
    let root = pdf.add("");
    let item = pdf.add("");
    let child = pdf.add(format!(
        "<< /Parent {item} 0 R /Title (Unprinted bookmark) /Dest [{second} 0 R /Fit] >>"
    ));
    pdf.objects[item - 1] = format!("<< /Parent {root} 0 R /Title (sometitle) /Dest [{first} 0 R /Fit] /First {child} 0 R /Last {child} 0 R /Count 1 >>").into_bytes();
    pdf.objects[root - 1] =
        format!("<< /Type /Outlines /First {item} 0 R /Last {item} 0 R /Count 2 >>").into_bytes();
    pdf.objects[0] =
        format!("<< /Type /Catalog /Pages 2 0 R /Outlines {root} 0 R /PageLabels {labels} 0 R >>")
            .into_bytes();

    let result = read(
        &pdf.finish(&format!("/Info {info} 0 R")),
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(result.title.as_deref(), Some("A document title"));
    let parts: Vec<_> = result
        .parts
        .iter()
        .map(|part| {
            (
                part.kind,
                part.label.as_str(),
                part.level,
                result
                    .text
                    .lines()
                    .nth(part.first_line as usize - 1)
                    .unwrap(),
            )
        })
        .collect();
    assert_eq!(
        parts,
        [
            (PartKind::Page, "page 1", 1, "── page 1 ──"),
            (PartKind::Heading, "sometitle", 1, "# Some Title"),
            (PartKind::Page, "page 2 (iv)", 1, "── page 2 (iv) ──"),
            (PartKind::Heading, "Unprinted bookmark", 2, "Second body"),
        ]
    );
    assert_eq!(result.parts[3].locator, Locator::Page { number: 2 });
    assert!(!result.text.contains("Unprinted bookmark"));
}

#[test]
fn two_columns_read_down_before_crossing_the_gutter() {
    let mut pdf = Pdf::new();
    let mut text = String::new();
    for (index, word) in [
        "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight",
    ]
    .iter()
    .enumerate()
    {
        let y = 714 - index * 16;
        text.push_str(&format!(
            "BT /F1 11 Tf 52 {y} Td (Left {word} describes the field notes.) Tj ET\n"
        ));
        text.push_str(&format!(
            "BT /F1 11 Tf 331 {y} Td (Right {word} records the observations.) Tj ET\n"
        ));
    }
    pdf.text(&text, "");
    let result = read(&pdf.finish(""), &Limits::default()).unwrap();
    assert!(
        result.text.find("Left Eight").unwrap() < result.text.find("Right One").unwrap(),
        "{}",
        result.text
    );
    assert!(result.text.find("Right One").unwrap() < result.text.find("Right Eight").unwrap());
}

#[test]
fn pdf_joins_lowercase_continuations_but_not_joining_words_or_caps() {
    let mut pdf = Pdf::new();
    pdf.text("BT /F1 12 Tf 72 710 Td 16 TL (Verwirk-) Tj T* (lichung der Idee.) Tj T* (Vor-) Tj T* (und Nachteile.) Tj T* (Cap-) Tj T* (Words stay separate.) Tj ET", "");
    let result = read(&pdf.finish(""), &Limits::default()).unwrap();
    assert!(result.text.contains("Verwirklichung"), "{}", result.text);
    assert!(
        result.text.contains("Vor-\nund Nachteile.") || result.text.contains("Vor- und Nachteile."),
        "{}",
        result.text
    );
    assert!(
        result.text.contains("Cap-\nWords stay separate.")
            || result.text.contains("Cap- Words stay separate."),
        "{}",
        result.text
    );
}

#[test]
fn filled_forms_are_read_on_the_widget_page_and_empty_fields_are_omitted() {
    let mut pdf = Pdf::new();
    pdf.text(&one_line("First page"), "");
    let name = pdf.add("");
    let name_widget = pdf.add(format!(
        "<< /Type /Annot /Subtype /Widget /Parent {name} 0 R /Rect [0 0 0 0] >>"
    ));
    pdf.objects[name - 1] =
        format!("<< /FT /Tx /T (Account) /V (Ocean LLC) /Kids [{name_widget} 0 R] >>").into_bytes();
    let checked = pdf.add("<< /Type /Annot /Subtype /Widget /T (Accepted) /FT /Btn /V /Selected /AS /Selected /Rect [25 570 38 585] >>");
    let empty = pdf.add(
        "<< /Type /Annot /Subtype /Widget /T (Unfilled) /FT /Tx /V () /Rect [25 530 83 545] >>",
    );
    pdf.text(
        &one_line("Second page"),
        &format!("/Annots [{name_widget} 0 R {checked} 0 R {empty} 0 R]"),
    );
    pdf.objects[0] = format!("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{name} 0 R {checked} 0 R {empty} 0 R] >> >>").into_bytes();
    let result = read(&pdf.finish(""), &Limits::default()).unwrap();
    let (first, second) = result.text.split_once("── page 2 ──").unwrap();
    assert!(!first.contains("Ocean LLC"));
    assert_eq!(second.matches("Ocean LLC").count(), 1, "{second}");
    assert!(second.contains("[x]"), "{second}");
    assert!(!second.contains("Unfilled"));
}

#[test]
fn pictures_drawings_and_undecodable_letters_are_not_blank_pages() {
    let mut pdf = Pdf::new();
    let image = pdf.stream("/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB", &[0, 0, 0]);
    let instructions = pdf.stream("", b"q 100 0 0 100 0 0 cm /Im Do Q");
    let images = format!("/XObject << /Im {image} 0 R >>");
    pdf.page(&format!("/Contents {instructions} 0 R"), &images, "");
    let graphics_setup = pdf.stream(
        "",
        b"% Paper background only\nq 1 1 1 rg 0 0 612 792 re f Q",
    );
    pdf.page(&format!("/Contents {graphics_setup} 0 R"), &images, "");
    let drawing = pdf.stream("", b"20 20 100 100 re f");
    pdf.page(&format!("/Contents {drawing} 0 R"), "", "");
    let cmap = pdf.stream("", b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapType 2 def 1 begincodespacerange <00> <FF> endcodespacerange 3 beginbfchar <41> <E000> <42> <FFFD> <43> <0004> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end");
    pdf.objects[2] =
        format!("{} /ToUnicode {cmap} 0 R >>", FONT.trim_end_matches(" >>")).into_bytes();
    pdf.text(&one_line("AABBCC"), "");
    let result = read(&pdf.finish(""), &Limits::default()).unwrap();
    assert_eq!(result.parts.len(), 4);
    assert_eq!(
        result
            .gaps
            .iter()
            .map(|gap| (gap.kind, gap.place.as_deref()))
            .collect::<Vec<_>>(),
        [
            (GapKind::PageWithoutText, Some("page 1")),
            (GapKind::PageWithoutText, Some("page 3")),
            (GapKind::PageWithoutText, Some("page 4")),
        ]
    );
    assert!(!result.text.contains(['\u{e000}', '\u{fffd}', '\u{0004}']));
}

#[test]
fn encrypted_pdfs_with_an_empty_opening_password_read_but_locked_ones_do_not() {
    fn encrypted(password: &str) -> Vec<u8> {
        let mut editor = DocumentEditor::from_bytes(simple_pdf()).unwrap();
        let config = EncryptionConfig::new(password, "fixture owner password")
            .with_algorithm(EncryptionAlgorithm::Rc4_128)
            .with_permissions(Permissions {
                copy: true,
                ..Permissions::default()
            });
        editor
            .save_to_bytes_with_options(SaveOptions::with_encryption(config))
            .unwrap()
    }
    let open = read(&encrypted(""), &Limits::default()).unwrap();
    assert!(open.text.contains("A page of text"));
    assert_eq!(
        read(&encrypted("fixture user password"), &Limits::default()),
        Err(DocumentError::Protected)
    );
}

#[test]
fn unreadable_content_array_between_good_pages_is_a_gap() {
    let mut pdf = Pdf::new();
    pdf.text(&one_line("First readable page"), "");
    // Missing references resolve to the PDF null object, which can be a
    // harmless empty entry. An existing integer is not a content stream.
    let broken = pdf.add("42");
    let good = pdf.stream("", one_line("Drawing state went missing").as_bytes());
    pdf.page(&format!("/Contents [{broken} 0 R {good} 0 R]"), "", "");
    pdf.text(&one_line("Last readable page"), "");
    let result = read(&pdf.finish(""), &Limits::default()).unwrap();
    assert!(result.text.contains("First readable page"));
    assert!(result.text.contains("Last readable page"));
    assert!(!result.text.contains("Drawing state went missing"));
    assert_eq!(result.gaps[0].kind, GapKind::UnreadPart);
    assert_eq!(result.gaps[0].place.as_deref(), Some("page 2"));
}

#[test]
fn pdf_limits_disclose_cuts_and_charge_multiple_pages_together() {
    let mut pdf = Pdf::new();
    let info = pdf.add("<< /Title (Microsoft Word - Handout.docx) >>");
    let first = one_line("First readable page");
    pdf.text(&first, "");
    pdf.text(&one_line("Last readable page"), "");
    let bytes = pdf.finish(&format!("/Info {info} 0 R"));
    let limits = Limits {
        unpacked_bytes: first.len() as u64,
        ..Limits::default()
    };
    assert_eq!(
        read(&bytes, &limits),
        Err(DocumentError::UnpacksTooLarge {
            limit: first.len() as u64
        })
    );
    let limits = Limits {
        text_bytes: 49,
        ..Limits::default()
    };
    let result = read(&bytes, &limits).unwrap();
    assert_eq!(result.title, None);
    assert!(
        result.text.contains("First readable page") && !result.text.contains("Last readable page")
    );
    assert_eq!(result.gaps[0].kind, GapKind::TextCut);
    assert!(result.text.len() <= limits.text_bytes);
    let stopped = read_until(&bytes, &Limits::default(), Instant::now()).unwrap();
    assert!(stopped.text.is_empty());
    assert_eq!(stopped.gaps[0].kind, GapKind::TextCut);
}

fn deflate_with_padding(prefix: &[u8], padding_mib: usize) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(prefix).unwrap();
    let block = [b' '; 64 * 1024];
    for _ in 0..padding_mib * 16 {
        encoder.write_all(&block).unwrap();
    }
    encoder.finish().unwrap()
}

pub(crate) fn page_stream_pdf(padding_mib: usize) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let data = deflate_with_padding(one_line("A page of text").as_bytes(), padding_mib);
    let contents = pdf.stream("/Filter /FlateDecode", &data);
    pdf.page(&format!("/Contents {contents} 0 R"), "", "");
    pdf.finish("")
}

pub(crate) fn object_stream_pdf(padding_mib: usize) -> Vec<u8> {
    let mut pdf = Pdf::new();
    // Both the catalog and page dictionary live inside the compressed object
    // stream, so an xref recovery scan cannot instead find a plain page.
    pdf.objects[0].clear();
    let page = pdf.text(&one_line("A page of text"), "");
    let dictionary = String::from_utf8(std::mem::take(&mut pdf.objects[page - 1])).unwrap();
    let index = format!("1 0 {page} {} ", CATALOG.len() + 1);
    let data = deflate_with_padding(
        format!("{index}{CATALOG} {dictionary}").as_bytes(),
        padding_mib,
    );
    let compressed = pdf.stream(
        &format!(
            "/Type /ObjStm /N 2 /First {} /Filter /FlateDecode",
            index.len()
        ),
        &data,
    );
    let (mut bytes, offsets) = pdf.header();
    let xref = bytes.len();
    let mut entries = Vec::new();
    for (number, &offset) in offsets.iter().chain(std::iter::once(&xref)).enumerate() {
        let (kind, offset, gen) = match number {
            0 => (0, 0, u16::MAX),
            1 => (2, compressed as u32, 0),
            id if id == page => (2, compressed as u32, 1),
            _ => (1, offset as u32, 0),
        };
        entries.push(kind);
        entries.extend_from_slice(&offset.to_be_bytes());
        entries.extend_from_slice(&gen.to_be_bytes());
    }
    writeln!(bytes, "{} 0 obj", offsets.len()).unwrap();
    bytes.extend_from_slice(&stream(
        &format!(
            "/Type /XRef /Size {} /Root 1 0 R /W [1 4 2]",
            offsets.len() + 1
        ),
        &entries,
    ));
    writeln!(bytes, "\nendobj\nstartxref\n{xref}\n%%EOF").unwrap();
    bytes
}
