#!/usr/bin/env python3
"""Run from the repo root with LibreOffice, python-docx, and pdftotext installed.

Each input is made for this test: LibreOffice imports the HTML below and
exports it as a new Word file. Only the Rust test writes the edited Word file.
"""

import os
import re
import subprocess
import tempfile
from pathlib import Path

from docx import Document
from docx.table import Table
from docx.text.paragraph import Paragraph


CASES = {
    "paragraph": (
        "<p>The term is <b>thirty</b> days.</p><p>Keep this line.</p>",
        "thirty",
        "fourteen",
        "The term is fourteen days. Keep this line.",
    ),
    "heading": (
        "<h2>Old heading</h2><p>Another paragraph.</p>",
        "Old heading",
        "New heading",
        "New heading Another paragraph.",
    ),
    "table": (
        "<p>Prices</p><table><tr><td>Item</td><td>Price</td></tr>"
        "<tr><td>Paper</td><td>nine</td></tr></table><p>End</p>",
        "nine",
        "seven",
        "Prices Item Price Paper seven End",
    ),
}


def run(*args, **kwargs):
    subprocess.run(args, check=True, timeout=360, **kwargs)


def convert(profile, source, kind, output):
    run(
        "soffice",
        f"-env:UserInstallation={profile.as_uri()}",
        "--headless",
        "--convert-to",
        kind,
        "--outdir",
        output,
        source,
    )


def docx_words(path):
    document = Document(path)
    pieces = []
    for element in document.element.body:
        if element.tag.endswith("}p"):
            pieces.append(Paragraph(element, document).text)
        elif element.tag.endswith("}tbl"):
            for row in Table(element, document).rows:
                pieces.extend(cell.text for cell in row.cells)
    return " ".join(pieces)


def words(text):
    return re.findall(r"\w+", text, flags=re.UNICODE)


def main():
    target = Path("target").resolve()
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="word-edit-interop-", dir=target) as tmp:
        directory = Path(tmp)
        profile = directory / "libreoffice-profile"
        for name, (body, old, new, _) in CASES.items():
            html = directory / f"{name}.html"
            html.write_text(f"<!doctype html><meta charset='utf-8'>{body}", encoding="utf-8")
            convert(profile, html, "docx:Office Open XML Text", directory)
            html.with_suffix(".replace").write_text(f"{old}\n{new}\n", encoding="utf-8")
        run(
            "cargo", "test", "-p", "aft-documents", "--lib", "word_edit_interop_generate",
            "--", "--ignored", "--nocapture",
            env={**os.environ, "AFT_WORD_INTEROP_DIR": str(directory)},
        )
        print("File | LibreOffice text | LibreOffice PDF | python-docx", flush=True)
        print("--- | --- | --- | ---", flush=True)
        for name, (_, _, _, expected) in CASES.items():
            source = directory / f"{name}.edited.docx"
            convert(profile, source, "txt:Text (encoded):UTF8", directory)
            convert(profile, source, "pdf:writer_pdf_Export", directory)
            txt = source.with_suffix(".txt").read_text(encoding="utf-8-sig")
            pdf = source.with_suffix(".pdf")
            extracted = directory / f"{name}.pdf.txt"
            run("pdftotext", "-layout", pdf, extracted)
            result = [words(text) == words(expected) for text in (
                txt, extracted.read_text(encoding="utf-8"), docx_words(source),
            )]
            print(f"{name} | " + " | ".join("matches" if ok else "DIFFERS" for ok in result), flush=True)
            if not all(result):
                raise SystemExit(f"A reader returned different words for {name}.")


if __name__ == "__main__":
    main()
