# Synthetic spreadsheet fixtures

`source.fods` was written by Mason for these tests. It has only invented workshop data. The shaded cells at the end of Budget make Calc save repeat counts for the formatted but empty grid.

The AFT maintainer saved `calc.ods` and `calc.xls` from `source.fods` with LibreOffice Calc 26.8.3.1 (Linux) using `soffice --headless --convert-to ods:calc8` and `soffice --headless --convert-to xls:'MS Excel 97'`.

`two-pages.pdf` is a copy of `crates/aft/tests/fixtures/document-two-pages.pdf`: two pages with invented text, made for AFT.
