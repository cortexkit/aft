# Synthetic document fixtures

`source.fods` was written by Mason for these tests. It has only invented workshop data. The shaded cells at the end of Budget make Calc save repeat counts for the formatted but empty grid.

The AFT maintainer saved `calc.ods` and `calc.xls` from `source.fods` with LibreOffice Calc 26.8.3.1 (Linux) using `soffice --headless --convert-to ods:calc8` and `soffice --headless --convert-to xls:'MS Excel 97'`.

`two-pages.pdf` is a copy of `crates/aft/tests/fixtures/document-two-pages.pdf`: two pages with invented text, made for AFT.

On macOS, `swift crates/aft-documents/tests/files/make-scans.swift crates/aft-documents/tests/files/scans.pdf` makes nine PDF pages from small bitmaps drawn using the system font: German, Turkish, English, Greek, two columns, tilted by 90°, faint text, a blank image, and a page with native text beside an image. All text and numbers are invented in the script.
