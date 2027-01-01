use std::collections::HashSet;

use pdf_oxide::rendering::{render_page, RenderOptions};
use pdf_oxide::PdfDocument;

use super::{metadata::Forms, page, recover};
use crate::process::scan::pixels::{Picture, Raster};

pub(crate) fn picture(bytes: Vec<u8>, number: u32, unpacked: u64) -> Picture {
    recover(|| render(bytes, number, unpacked)).unwrap_or(Picture::Unreadable)
}

fn render(bytes: Vec<u8>, number: u32, mut unpacked: u64) -> Picture {
    let Some(index) = number.checked_sub(1).map(|n| n as usize) else {
        return Picture::Unreadable;
    };
    let Ok(doc) = PdfDocument::from_bytes(bytes) else {
        return Picture::Unreadable;
    };
    if doc.is_encrypted() && !doc.is_authenticated() {
        return Picture::Unreadable;
    }
    let forms = Forms::read(&doc);
    match page::read(&doc, index, &forms, &mut unpacked, &mut HashSet::new()) {
        Err(_) => return Picture::Unreadable,
        Ok(page) if !page.without_text => return Picture::Unreadable,
        Ok(_) => {}
    }
    let picture = draw(&doc, index);
    if matches!(picture, Picture::Blank) {
        // A missing font can make text operations produce no pixels. If PDF
        // instructions asked for letters, don't mistake that for blank paper.
        if !matches!(
            doc.get_page_content_data(index)
                .ok()
                .map(|data| page::has_text_operators(&data)),
            Some(Ok(false))
        ) {
            return Picture::Unreadable;
        }
    }
    picture
}

fn draw(doc: &PdfDocument, index: usize) -> Picture {
    // An embedded image may only paint part of a scan, or be rotated, tiled,
    // clipped, or accompanied by vector outlines. Render the visible page so
    // recognition sees its composition, not the source order of its images.
    let mut options = RenderOptions::with_dpi(180).as_raw();
    options.max_output_pixels = Raster::pixel_limit();
    let Ok(image) = render_page(doc, index, &options) else {
        return Picture::Unreadable;
    };
    let Some(count) = Raster::pixel_count(image.width, image.height) else {
        return Picture::Unreadable;
    };
    if image.data.len() != 4 * count {
        return Picture::Unreadable;
    }
    let gray = image
        .data
        .chunks_exact(4)
        .map(|rgba| {
            let [r, g, b, a] = [rgba[0], rgba[1], rgba[2], rgba[3]].map(u16::from);
            // Raw RGBA is premultiplied. Composite over white even when the file
            // leaves part of the picture transparent.
            ((54 * r + 183 * g + 19 * b) / 256 + 255 - a).min(255) as u8
        })
        .collect();
    let raster = Raster {
        width: image.width,
        height: image.height,
        gray,
    };
    if raster.is_blank() {
        Picture::Blank
    } else {
        Picture::Image(raster)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_standard_font_raster_can_be_measured_under_reader_confinement() {
        const MODE: &str = "AFT_TEST_HELVETICA_DRAWING";
        if let Some(mode) = std::env::var_os(MODE) {
            let bytes = super::super::tests::unembedded_helvetica();
            if mode == "confined" {
                // GitHub's runner leaves a socket open in every process it
                // starts. The reader drops such descriptors before this step.
                for file in cortexkit_sandbox::open_files().unwrap() {
                    if file.number > 2 && file.kind == cortexkit_sandbox::OpenFileKind::Socket {
                        unsafe { libc::close(file.number) };
                    }
                }
                cortexkit_sandbox::confine_self_to_open_files().unwrap();
            }
            let doc = PdfDocument::from_bytes(bytes).unwrap();
            let actual = match draw(&doc, 0) {
                Picture::Image(_) => "ink",
                Picture::Blank => "blank",
                Picture::Unreadable => "unreadable",
            };
            println!("unembedded Helvetica: {actual}");
            return;
        }
        let measure = |mode: &str| {
            let run = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "readers::pdf::raster::tests::scan_standard_font_raster_can_be_measured_under_reader_confinement", "--nocapture"])
                .env(MODE, mode).stdin(std::process::Stdio::null()).output().unwrap();
            assert!(
                run.status.success(),
                "{mode} Helvetica measurement did not run: {} {}",
                run.status,
                String::from_utf8_lossy(&run.stderr)
            );
            let output = String::from_utf8_lossy(&run.stdout);
            let result = output
                .lines()
                .find(|line| line.starts_with("unembedded Helvetica: "))
                .unwrap();
            println!("{mode} {result}");
            result.ends_with(": ink")
        };
        assert!(measure("open"), "unembedded Helvetica control must draw");
        let _drew_ink = measure("confined");
    }

    #[test]
    fn scan_raster_sends_visible_pixels_but_not_blank_or_native_pages() {
        let fixture = include_bytes!("../../../tests/files/scans.pdf");
        let draw = |number| {
            picture(
                fixture.to_vec(),
                number,
                crate::Limits::default().unpacked_bytes,
            )
        };
        assert!(
            matches!(draw(7), Picture::Image(_)),
            "faint print must reach the recogniser"
        );
        assert!(
            matches!(draw(8), Picture::Blank),
            "a scan of a blank page has no ink"
        );
        assert!(
            matches!(draw(9), Picture::Unreadable),
            "native text takes precedence over a picture"
        );
    }
}
