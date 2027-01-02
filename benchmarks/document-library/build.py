#!/usr/bin/env python3
"""Build a reproducible, non-Git library for the AFT document benchmark."""

import argparse
import base64
from collections import defaultdict
from contextlib import nullcontext
import json
import os
from pathlib import Path
import random
import re
import subprocess
import tarfile
from textwrap import wrap
import time
from xml.sax.saxutils import escape
import zipfile


COUNTS = {"eml": 70_000, "pdf": 12_000, "docx": 8_000, "xlsx": 4_000,
          "pptx": 1_000, "epub": 500, "md": 2_500, "txt": 2_500}
FREQUENT = "librarycommonword"
RARE = "libraryrareword"
CHANGE = "librarychangedword"
ADDED = "libraryaddedword"
ORIGIN = 1_760_000_000
OFFICE = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
RELS = "http://schemas.openxmlformats.org/package/2006/relationships"
TYPES = "http://schemas.openxmlformats.org/package/2006/content-types"
TOPICS = (
    ("orchard irrigation", "The growers checked the valves and recorded rainfall before watering the trees."),
    ("harbor conservation", "The survey mapped eelgrass and counted small fish in the sheltered cove."),
    ("district heating", "The building team compared insulation costs and tested the heat pumps."),
    ("railway schedules", "The station manager coordinated the timetable with the morning commuter routes."),
    ("museum collections", "The curator documented the arrival of the ceramic vessels and prepared display labels."),
    ("watershed restoration", "The volunteers replanted the riverbank to reduce erosion and shade the stream."),
    ("school gardens", "The class marked the seed rows and tracked the growth of each vegetable."),
    ("weather observatories", "The forecaster calibrated the wind gauges and compared the readings with the archive."),
)


def paragraphs(index, extra=""):
    rng = random.Random(index)
    topic, summary = rng.choice(TOPICS)
    first = f"Record {index:07d}: {topic}. {FREQUENT}."
    if index % 251 == 0:
        first += f" {RARE}."
    if extra:
        first += f" {extra}."
    rows = [first, summary]
    for _ in range(rng.choice((0, 1, 2, 4, 8, 24))):
        subject, detail = rng.choice(TOPICS)
        rows.append(f"Follow-up on {subject}, reference {rng.randrange(100_000)}. {detail}")
    return rows


def email(index, original=None, extra=""):
    rows = "\n\n".join(paragraphs(index, extra)).encode()
    if original:
        # Retain the source mail, but prefix the body with a unique, searchable
        # benchmark record even for identical copies in different user folders.
        parts = re.split(rb"\r?\n\r?\n", original, maxsplit=1)
        if len(parts) == 2:
            return parts[0] + b"\n\n" + rows + b"\n\n" + parts[1]
    return (f"From: Field Office <mail@example.invalid>\n"
            f"To: Dispatch <dispatch@example.invalid>\n"
            f"Subject: Field report {index:07d}\n"
            "Date: Mon, 02 Feb 2026 12:00:00 +0000\n"
            "MIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\n\n").encode() + rows + b"\n"


def zip_file(path, entries):
    with zipfile.ZipFile(path, "w") as archive:
        for name, body in entries:
            info = zipfile.ZipInfo(name)  # fixed timestamp; no generator clock in the file
            info.compress_type = zipfile.ZIP_STORED if name == "mimetype" else zipfile.ZIP_DEFLATED
            archive.writestr(info, body)


def rels(*links):
    parts = "".join(f'<Relationship Id="{key}" Type="{OFFICE}/{kind}" Target="{part}"/>'
                    for key, kind, part in links)
    return f'<Relationships xmlns="{RELS}">{parts}</Relationships>'


def office(path, main, mime, body, parts=()):
    entries = [(main, mime, body), *parts]
    types = "".join(f'<Override PartName="/{entry}" ContentType="application/vnd.openxmlformats-officedocument.{kind}+xml"/>'
                    for entry, kind, _ in entries if kind)
    zip_file(path, [("_rels/.rels", rels(("main", "officeDocument", main))),
                    ("[Content_Types].xml", f'<Types xmlns="{TYPES}">{types}</Types>'),
                    *((entry, data) for entry, _, data in entries)])


def word(path, index):
    body = "".join(f"<w:p><w:r><w:t>{escape(row)}</w:t></w:r></w:p>" for row in paragraphs(index))
    office(path, "word/document.xml", "wordprocessingml.document.main",
           f'<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
           f'<w:body>{body}</w:body></w:document>')


def pdf(path, index, pages=1):
    rows = paragraphs(index)
    # Keep the text visible on the page rather than writing one long PDF line.
    lines = [line for row in rows for line in wrap(row, 87)]
    kids = " ".join(f"{4 + i * 2} 0 R" for i in range(pages))
    objects = [b"<< /Type /Catalog /Pages 2 0 R >>",
               f"<< /Type /Pages /Kids [{kids}] /Count {pages} >>".encode(),
               b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    for i in range(pages):
        text = lines[:36] if pages == 1 else [f"Page {i + 1} of record {index}", *lines[:10]]
        commands = " T* ".join(f"({line}) Tj" for line in text)
        stream = f"BT /F1 11 Tf 14 TL 36 730 Td {commands} ET\n".encode()
        objects.extend([
            ("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
             f"/Resources << /Font << /F1 3 0 R >> >> /Contents {5 + i * 2} 0 R >>").encode(),
            f"<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"endstream",
        ])
    with path.open("wb") as handle:
        handle.write(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
        offsets = []
        for number, item in enumerate(objects, 1):
            offsets.append(handle.tell())
            handle.write(f"{number} 0 obj\n".encode() + item + b"\nendobj\n")
        xref = handle.tell()
        handle.write(f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode())
        for offset in offsets:
            handle.write(f"{offset:010} 00000 n \n".encode())
        handle.write(f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())


def sheet(path, index, large=False):
    ns = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    workbook = (f'<workbook xmlns="{ns}" xmlns:r="{OFFICE}"><sheets>'
                '<sheet name="Records" sheetId="1" r:id="rows"/></sheets></workbook>')
    cells = []
    for i, row in enumerate(paragraphs(index), 1):
        cells.append(f'<row r="{i}"><c r="A{i}" t="inlineStr"><is><t>{escape(row)}</t></is></c>'
                     f'<c r="B{i}"><v>{index}</v></c></row>')
    if large:
        cells = []
        for i in range(1, 10_001):
            data = (f'<c r="{col}{i}"><v>{(index + i) * ord(col)}</v></c>'
                    for col in "ABCDEFGHIJKLMNOPQRST")
            cells.append(f'<row r="{i}">{"".join(data)}</row>')
    rows = f'<worksheet xmlns="{ns}"><sheetData>{"".join(cells)}</sheetData></worksheet>'
    office(path, "xl/workbook.xml", "spreadsheetml.sheet.main", workbook, [
        ("xl/_rels/workbook.xml.rels", None, rels(("rows", "worksheet", "worksheets/sheet.xml"))),
        ("xl/worksheets/sheet.xml", "spreadsheetml.worksheet", rows),
    ])


def slides(path, index):
    ns = "http://schemas.openxmlformats.org/presentationml/2006/main"
    drawing = "http://schemas.openxmlformats.org/drawingml/2006/main"
    main = (f'<p:presentation xmlns:p="{ns}" xmlns:r="{OFFICE}"><p:sldIdLst>'
            '<p:sldId id="256" r:id="slide"/></p:sldIdLst></p:presentation>')
    body = "".join(f"<a:p><a:r><a:t>{escape(row)}</a:t></a:r></a:p>" for row in paragraphs(index))
    slide = (f'<p:sld xmlns:p="{ns}" xmlns:a="{drawing}"><p:cSld><p:spTree>'
             f'<p:sp><p:txBody>{body}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>')
    office(path, "ppt/presentation.xml", "presentationml.presentation.main", main, [
        ("ppt/_rels/presentation.xml.rels", None, rels(("slide", "slide", "slides/slide.xml"))),
        ("ppt/slides/slide.xml", "presentationml.slide", slide),
    ])


def book(path, index, protected=False):
    body = "".join(f"<p>{escape(row)}</p>" for row in paragraphs(index))
    chapter = f'<html xmlns="http://www.w3.org/1999/xhtml"><body>{body}</body></html>'
    parts = []
    if protected:
        # A fixed key and IV make this disposable test fixture reproducible.
        iv = bytes(16)
        chapter = iv + subprocess.run(
            ["openssl", "enc", "-aes-128-cbc", "-K", "01" * 16, "-iv", iv.hex()],
            input=chapter.encode(), capture_output=True, check=True,
        ).stdout
        parts.append(("META-INF/encryption.xml", """<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container"
          xmlns:e="http://www.w3.org/2001/04/xmlenc#"><e:EncryptedData>
          <e:EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc"/>
          <e:CipherData><e:CipherReference URI="chapter.xhtml"/></e:CipherData>
          </e:EncryptedData></encryption>"""))
    zip_file(path, [
        ("mimetype", "application/epub+zip"),
        ("META-INF/container.xml", """<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
         <rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"""),
        ("book.opf", f"""<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
         <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Record {index}</dc:title>
         <dc:identifier id="id">record-{index}</dc:identifier><dc:language>en</dc:language></metadata>
         <manifest><item id="one" href="chapter.xhtml" media-type="application/xhtml+xml"/></manifest>
         <spine><itemref idref="one"/></spine></package>"""),
        ("chapter.xhtml", chapter), *parts,
    ])


def note(path, index):
    path.write_text("\n\n".join(paragraphs(index)) + "\n", encoding="utf-8")


def original_mail(archive):
    if archive is None:
        return
    for member in archive:
        if member.isfile() and 0 < member.size <= 2 * 1024**2:
            with archive.extractfile(member) as handle:
                raw = handle.read()
            if b"\n\n" in raw or b"\r\n\r\n" in raw:
                yield raw


def target_dir(root, suffix, i):
    if suffix == "eml" and i < 20_000:
        return root / "mail" / "inbox"
    if suffix == "eml" and i < 30_000:
        return root / "mail" / "rename-me"
    # A rotating set of uneven buckets keeps common and rare topics spread over
    # a mix of deep small folders, along with the two large flat mail folders.
    n = i * 8191 % 50021
    return root / suffix / f"archive-{n % 11:02d}" / f"group-{n % 127:03d}" / f"box-{(n % 5) ** 2:02d}"


def build(root, enron=None, divisor=1, edges=True, documents=None):
    root = root.resolve()
    if root.parent == root:
        raise ValueError("library needs its own directory")
    if subprocess.run(["git", "-C", str(root.parent), "rev-parse", "--is-inside-work-tree"],
                      capture_output=True, check=False).returncode == 0:
        raise ValueError("put the library outside every Git checkout")
    root.mkdir()
    counts = defaultdict(lambda: {"files": 0, "bytes": 0})
    writers = {"pdf": pdf, "docx": word, "xlsx": sheet, "pptx": slides, "epub": book, "md": note, "txt": note}
    folders = set()
    enron_count = 0
    sentinels = {}
    stamp = lambda index: ORIGIN + (index * 7919) % 1_000_003
    counts_by_format = {suffix: max(1, count // divisor) for suffix, count in COUNTS.items()}
    if documents is not None:
        others = sum(counts_by_format[suffix] for suffix in writers if suffix not in ("md", "txt"))
        counts_by_format["eml"] = documents - others - (6 if edges else 0)
        if not 0 < counts_by_format["eml"] <= 100_000:
            raise ValueError("choose a document count that leaves 1 to 100,000 emails")

    def account(path, index, kind):
        os.utime(path, (stamp(index), stamp(index)))
        counts[kind]["files"] += 1
        counts[kind]["bytes"] += path.stat().st_size

    with tarfile.open(enron, "r|gz") if enron else nullcontext() as archive:
        mail = original_mail(archive)
        for format_no, (suffix, count) in enumerate(counts_by_format.items()):
            for i in range(count):
                index = format_no * 100_000 + i
                folder = target_dir(root, suffix, i)
                if folder not in folders:
                    folder.mkdir(parents=True, exist_ok=True)
                    folders.add(folder)
                path = folder / f"record-{index:07d}.{suffix}"
                if suffix == "eml":
                    raw = next(mail, None)
                    enron_count += raw is not None
                    path.write_bytes(email(index, raw))
                else:
                    writers[suffix](path, index)
                account(path, index, suffix)
                if i == 0 or (suffix == "eml" and i == 20_000):
                    sentinels[suffix if i == 0 else "rename"] = str(path.relative_to(root))
            print(f"wrote {counts[suffix]['files']:,} {suffix} files", flush=True)
    code = root / "probe.rs"
    code.write_text("fn libraryprobe() {}\n", encoding="utf-8")
    account(code, 1_000_001, "rs")
    if edges:
        edge = root / "edge"
        edge.mkdir()
        (edge / "broken.pdf").write_bytes(b"%PDF-1.4\nbroken object references\n")
        (edge / "broken.docx").write_bytes(b"PK\x03\x04broken archive directory\n")
        book(edge / "protected.epub", 900_001, protected=True)
        pdf(edge / "300-pages.pdf", 900_002, pages=300)
        sheet(edge / "200k-cells.xlsx", 900_003, large=True)
        with (edge / "80MiB.mbox").open("wb") as handle:
            index = 2_000_000
            while handle.tell() < 80 * 1024**2:
                handle.write(b"From mail@example.invalid Mon Feb  2 12:00:00 2026\n")
                handle.write(email(index) + b"\n")
                index += 1
        for path in sorted(edge.iterdir()):
            account(path, 1_000_000, "edge:" + path.name)
    return {"formats": counts, "total_files": sum(c["files"] for c in counts.values()),
            "total_bytes": sum(c["bytes"] for c in counts.values()), "enron_files": enron_count,
            "sentinels": sentinels}


def build_pressure(root, files):
    root.mkdir()
    size = 0
    for i in range(files):
        path = root / f"pressure-{i:04d}.eml"
        content = base64.encodebytes(random.Random(i).randbytes(8 * 1024**2))
        with path.open("wb") as handle:
            handle.write(email(5_000_000 + i, extra="librarypressureword"))
            handle.write(content)
        os.utime(path, (ORIGIN + i, ORIGIN + i))
        size += path.stat().st_size
        if (i + 1) % 25 == 0:
            print(f"wrote {i + 1} of {files} pressure files", flush=True)
    return {"formats": {"eml": {"files": files, "bytes": size}}, "total_files": files,
            "total_bytes": size, "enron_files": 0, "sentinels": {}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="new directory, outside Git")
    parser.add_argument("--manifest", type=Path, required=True, help="output JSON, outside the library")
    parser.add_argument("--enron", type=Path, help="optional CMU enron_mail_20150507.tar.gz")
    parser.add_argument("--divisor", type=int, default=1, help="divide each format count for a smaller sample")
    parser.add_argument("--documents", type=int, help="adjust email count to reach this many document candidates")
    parser.add_argument("--skip-edges", action="store_true", help="omit the six special cases for a smoke run")
    parser.add_argument("--pressure-files", type=int, default=0, help="instead build this many high-entropy 11 MiB emails")
    args = parser.parse_args()
    if args.divisor < 1:
        parser.error("--divisor must be positive")
    if args.manifest.resolve().is_relative_to(args.root.resolve()):
        parser.error("--manifest must be outside the library")
    started = time.monotonic()
    root = args.root.resolve()
    if args.pressure_files < 0:
        parser.error("--pressure-files cannot be negative")
    if args.pressure_files:
        if subprocess.run(["git", "-C", str(root.parent), "rev-parse", "--is-inside-work-tree"],
                          capture_output=True, check=False).returncode == 0:
            parser.error("put the library outside every Git checkout")
        result = build_pressure(root, args.pressure_files)
    else:
        result = build(root, args.enron, args.divisor, not args.skip_edges, args.documents)
    result["generation_ms"] = round((time.monotonic() - started) * 1000)
    args.manifest.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(result), flush=True)


if __name__ == "__main__":
    main()
