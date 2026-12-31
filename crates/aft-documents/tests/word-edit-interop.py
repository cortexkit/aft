#!/usr/bin/env python3
"""Prepare or check a folder of made-up Word fixtures using external readers.

Pass --prepare to make the input files; the ignored Rust test on the build
server makes the replacements. The default action only checks the returned
before/after pairs and their plans. Neither action runs AFT or Cargo.
"""

import argparse
import json
import re
import subprocess
import tempfile
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from xml.etree import ElementTree
from zipfile import ZipFile

from docx import Document
from docx.opc.constants import RELATIONSHIP_TYPE
from docx.opc.packuri import PackURI
from docx.opc.part import Part
from docx.oxml import parse_xml


@dataclass(frozen=True)
class Case:
    source: str
    old: str
    new: str
    before: str
    after: str
    edit: str = "replace"
    number_labels: bool = False
    plain_text_body: str | None = None


CASES = {
    "paragraph": Case(
        "<p>The term is <b>thirty</b> days.</p><p>Keep this line.</p>",
        "thirty",
        "fourteen",
        "The term is thirty days. Keep this line.",
        "The term is fourteen days. Keep this line.",
    ),
    "heading": Case(
        "<h2>Old heading</h2><p>Another paragraph.</p>",
        "Old heading",
        "New heading",
        "Old heading Another paragraph.",
        "New heading Another paragraph.",
    ),
    "table": Case(
        "<p>Prices</p><table><tr><td>Item</td><td>Price</td></tr>"
        "<tr><td>Paper</td><td>nine</td></tr></table><p>End</p>",
        "nine",
        "seven",
        "Prices Item Price Paper nine End",
        "Prices Item Price Paper seven End",
    ),
    "paragraph-added": Case(
        "<p>First paragraph.</p><p>Last paragraph.</p>",
        "First paragraph.\n", "First paragraph.\nAdded paragraph.\n",
        "First paragraph. Last paragraph.", "First paragraph. Added paragraph. Last paragraph.",
    ),
    "paragraph-removed": Case(
        "<p>First paragraph.</p><p>Remove this paragraph.</p><p>Last paragraph.</p>",
        "Remove this paragraph.\n", "",
        "First paragraph. Remove this paragraph. Last paragraph.", "First paragraph. Last paragraph.",
    ),
    "list-inserted": Case(
        "<ol><li>First lantern</li><li>Second lantern</li><li>Third lantern</li></ol>",
        "Second lantern", "Inserted lantern",
        "First lantern Second lantern Third lantern",
        "First lantern Inserted lantern Second lantern Third lantern",
        edit="list-before", number_labels=True,
    ),
    "link-label": Case(
        "<p>See <a href='https://example.invalid/map'>the street map</a> today.</p>",
        "street map", "city plan", "See the street map today.", "See the city plan today.",
    ),
    "footnote": Case(
        "python:footnote", "quiet reading", "close reading",
        "Main paragraph. A note on quiet reading.", "Main paragraph. A note on close reading.",
        number_labels=True, plain_text_body="Main paragraph.",
    ),
    "header": Case(
        "python:header", "Original header", "Edited header",
        "Original header Main paragraph.", "Edited header Main paragraph.",
        plain_text_body="Main paragraph.",
    ),
    "row-added": Case(
        "<p>Prices</p><table><tr><td>Item</td><td>Price</td></tr>"
        "<tr><td>Paper</td><td>nine</td></tr></table><p>End</p>",
        "| Paper | nine |\n", "| Paper | nine |\n| Pens | three |\n",
        "Prices Item Price Paper nine End", "Prices Item Price Paper nine Pens three End",
    ),
    "split-runs-python-docx": Case(
        "python:split", "thirty", "fourteen",
        "The term is thirty days.", "The term is fourteen days.",
    ),
    "text-box": Case(
        "python:text-box", "Old address", "New address",
        "Old address Outside the box.", "New address Outside the box.",
        plain_text_body="Outside the box.",
    ),
    "turkish-greek": Case(
        "<p>İstanbul'da yıl sonu. Γεια σου κόσμε.</p>",
        "yıl sonu. Γεια", "yeni yıl. Καλή",
        "İstanbul'da yıl sonu. Γεια σου κόσμε.", "İstanbul'da yeni yıl. Καλή σου κόσμε.",
    ),
}

WORD = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
MC = "http://schemas.openxmlformats.org/markup-compatibility/2006"


def python_fixture(kind, target):
    document = Document()
    if kind == "split":
        paragraph = document.add_paragraph("The term is ")
        paragraph.add_run("th").bold = True
        paragraph.add_run("ir").italic = True
        paragraph.add_run("ty").underline = True
        paragraph.add_run(" days.")
    elif kind == "header":
        document.sections[0].header.paragraphs[0].text = "Original header"
        document.add_paragraph("Main paragraph.")
    elif kind == "terminal-remove":
        # Writer's HTML import gives the last paragraph extra after-spacing.
        # Match the two paragraph formats so rejecting can preserve both looks.
        document.add_paragraph("First paragraph.")
        document.add_paragraph("Remove this paragraph.")
    elif kind == "footnote":
        paragraph = document.add_paragraph("Main paragraph.")
        paragraph.add_run()._r.append(parse_xml(f'<w:footnoteReference xmlns:w="{WORD}" w:id="1"/>'))
        footnotes = f'''<w:footnotes xmlns:w="{WORD}">
          <w:footnote w:id="-1" w:type="separator"><w:p><w:r><w:separator/></w:r></w:p></w:footnote>
          <w:footnote w:id="0" w:type="continuationSeparator"><w:p><w:r><w:continuationSeparator/></w:r></w:p></w:footnote>
          <w:footnote w:id="1"><w:p><w:r><w:footnoteRef/></w:r><w:r><w:t xml:space="preserve"> A note on quiet reading.</w:t></w:r></w:p></w:footnote>
        </w:footnotes>'''
        part = Part(PackURI("/word/footnotes.xml"),
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml",
                    footnotes.encode(), document.part.package)
        document.part.relate_to(part, RELATIONSHIP_TYPE.FOOTNOTES)
    elif kind == "text-box":
        document.add_paragraph().add_run()._r.append(parse_xml(text_box()))
        document.add_paragraph("Outside the box.")
    else:
        raise ValueError(f"Unknown python-docx fixture: {kind}")
    document.save(target)


def text_box():
    return f'''<mc:AlternateContent xmlns:mc="{MC}" xmlns:w="{WORD}"
        xmlns:v="urn:schemas-microsoft-com:vml"
        xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
        xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
        xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
      <mc:Choice Requires="wps"><w:drawing><wp:inline>
        <wp:extent cx="2286000" cy="457200"/><wp:docPr id="1" name="Made-up box"/>
        <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
          <wps:wsp><wps:cNvSpPr txBox="1"/><wps:spPr><a:xfrm><a:off x="0" y="0"/>
          <a:ext cx="2286000" cy="457200"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></wps:spPr>
          <wps:txbx><w:txbxContent><w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Old address</w:t></w:r></w:p></w:txbxContent></wps:txbx>
          <wps:bodyPr/></wps:wsp>
        </a:graphicData></a:graphic>
      </wp:inline></w:drawing></mc:Choice>
      <mc:Fallback><w:pict><v:shape id="MadeUpBox" style="width:180pt;height:36pt" stroked="f" filled="f">
        <v:textbox><w:txbxContent><w:p><w:r><w:rPr><w:i/></w:rPr><w:t xml:space="preserve">Old </w:t></w:r>
        <w:r><w:t>address</w:t></w:r></w:p></w:txbxContent></v:textbox>
      </v:shape></w:pict></mc:Fallback>
    </mc:AlternateContent>'''


def run(*args, **kwargs):
    result = subprocess.run(args, timeout=360, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **kwargs)
    if result.returncode:
        raise RuntimeError(result.stdout.decode(errors="replace"))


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
    pieces = [xml_words(section.header._element) for section in document.sections
              if not section.header.is_linked_to_previous]
    pieces.append(xml_words(document.element.body))
    for relation in document.part.rels.values():
        if relation.reltype == RELATIONSHIP_TYPE.FOOTNOTES:
            root = ElementTree.fromstring(relation.target_part.blob)
            pieces.extend(xml_words(note) for note in root if note.get(f"{{{WORD}}}type") is None)
    return " ".join(pieces)


def xml_words(element):
    if element.tag == f"{{{WORD}}}t":
        return element.text or ""
    if element.tag in (f"{{{WORD}}}tab", f"{{{WORD}}}br"):
        return " "
    if element.tag == f"{{{MC}}}AlternateContent":
        for kind in ("Choice", "Fallback"):
            branch = element.find(f"{{{MC}}}{kind}")
            if branch is not None:
                return xml_words(branch)
        return ""
    words = "".join(xml_words(child) for child in element)
    return words + "\n" if element.tag == f"{{{WORD}}}p" else words


def words(text, number_labels):
    tokens = re.findall(r"\w+", text, flags=re.UNICODE)
    return [word for word in tokens if not (number_labels and word.isdigit())]


TRACKED_CASES = {
    name: CASES[name] for name in (
        "paragraph", "heading", "table", "paragraph-added", "paragraph-removed",
        "list-inserted", "link-label", "row-added", "split-runs-python-docx", "turkish-greek",
    )
} | {
    "paragraph-appended": Case(
        "<p>First paragraph.</p><p>Last paragraph.</p>",
        "Last paragraph.\n", "Last paragraph.\nAdded paragraph.\n",
        "First paragraph. Last paragraph.", "First paragraph. Last paragraph. Added paragraph.",
    ),
    "last-paragraph-removed": Case(
        "python:terminal-remove",
        "Remove this paragraph.\n", "",
        "First paragraph. Remove this paragraph.", "First paragraph.",
    ),
}

# Word checks in the direct suite tolerate layout differences. For tracked
# paragraph edits, also check that the revision really changes the breaks.
TRACKED_PARAGRAPHS = {
    "paragraph-added": (
        ["First paragraph.", "Last paragraph."],
        ["First paragraph.", "Added paragraph.", "Last paragraph."],
    ),
    "paragraph-removed": (
        ["First paragraph.", "Remove this paragraph.", "Last paragraph."],
        ["First paragraph.", "Last paragraph."],
    ),
    "paragraph-appended": (
        ["First paragraph.", "Last paragraph."],
        ["First paragraph.", "Last paragraph.", "Added paragraph."],
    ),
    "last-paragraph-removed": (
        ["First paragraph.", "Remove this paragraph."],
        ["First paragraph."],
    ),
}


def enable_tracking(path, scratch):
    # Keep the producer's other XML parts intact, including namespace bindings.
    rewritten = scratch / path.name
    with ZipFile(path) as source, ZipFile(rewritten, "w") as output:
        for info in source.infolist():
            data = source.read(info)
            if info.filename == "word/settings.xml":
                assert b"</w:settings>" in data and b"<w:trackRevisions" not in data
                # Word settings are ordered. Insert before the next settings element these producers write.
                point = re.search(rb"<w:(?:defaultTabStop|compat|rsids|themeFontLang)\b", data)
                assert point is not None
                at = point.start()
                data = data[:at] + b"<w:trackRevisions/>" + data[at:]
            output.writestr(info, data)
    rewritten.replace(path)


def prepare(folder, tracked=False):
    folder.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="word-edit-inputs-", dir=folder) as tmp:
        scratch = Path(tmp)
        profile = scratch / "profile"
        cases = TRACKED_CASES if tracked else CASES
        for name, case in cases.items():
            before = f"{name}.before.docx"
            if case.source.startswith("python:"):
                python_fixture(case.source.removeprefix("python:"), folder / before)
            else:
                html = scratch / f"{name}.before.html"
                html.write_text(f"<!doctype html><meta charset='utf-8'>{case.source}", encoding="utf-8")
                convert(profile, html, "docx:Office Open XML Text", folder)
            if tracked:
                enable_tracking(folder / before, scratch)
            plan = {
                "before": before,
                "after": f"{name}.after.docx",
                "old": case.old,
                "new": case.new,
                "edit": case.edit,
                "expected_before": case.before,
                "expected_after": case.after,
                "number_labels": case.number_labels,
                "plain_text_body": case.plain_text_body,
                "tracked": tracked,
            }
            (folder / f"{name}.plan.json").write_text(json.dumps(plan, indent=2) + "\n", encoding="utf-8")
            if not (folder / before).is_file():
                raise RuntimeError(f"Fixture writer did not produce {before}")
        print(f"Prepared {len(cases)} handmade input documents and plans in {folder}")


def uno_property(name, value):
    import uno

    prop = uno.createUnoStruct("com.sun.star.beans.PropertyValue")
    prop.Name, prop.Value = name, value
    return prop


@contextmanager
def writer(profile):
    import uno
    from com.sun.star.connection import NoConnectException

    context = uno.getComponentContext()
    resolver = context.ServiceManager.createInstanceWithContext("com.sun.star.bridge.UnoUrlResolver", context)
    pipe = f"pipe,name=aft-{profile.parent.name}"
    process = subprocess.Popen([
        "soffice", f"-env:UserInstallation={profile.as_uri()}", "--headless",
        f"--accept={pipe};urp;StarOffice.ServiceManager",
    ])
    try:
        for _ in range(100):
            try:
                remote = resolver.resolve(f"uno:{pipe};urp;StarOffice.ComponentContext")
                break
            except NoConnectException:
                time.sleep(0.1)
        else:
            raise RuntimeError("could not connect to LibreOffice Writer")
        desktop = remote.ServiceManager.createInstanceWithContext("com.sun.star.frame.Desktop", remote)
        dispatcher = remote.ServiceManager.createInstanceWithContext("com.sun.star.frame.DispatchHelper", remote)
        yield desktop, dispatcher
    finally:
        process.terminate()
        process.wait(timeout=10)


def revision_text(office, source, target, accept):
    desktop, dispatcher = office
    doc = desktop.loadComponentFromURL(source.as_uri(), "_blank", 0, (uno_property("Hidden", True),))
    if doc is None:
        raise RuntimeError(f"Writer could not open {source.name}")
    try:
        if not doc.getRedlines().hasElements():
            raise RuntimeError(f"Writer found no tracked changes in {source.name}")
        command = ".uno:AcceptAllTrackedChanges" if accept else ".uno:RejectAllTrackedChanges"
        dispatcher.executeDispatch(doc.getCurrentController().getFrame(), command, "", 0, ())
        if doc.getRedlines().hasElements():
            raise RuntimeError(f"{command} left tracked changes in {source.name}")
        doc.storeToURL(target.as_uri(), (
            uno_property("FilterName", "Text (encoded)"), uno_property("FilterOptions", "UTF8"),
        ))
        return target.read_text(encoding="utf-8-sig")
    finally:
        doc.close(True)


def external_readers(source, profile, scratch):
    convert(profile, source, "txt:Text (encoded):UTF8", scratch)
    convert(profile, source, "pdf:writer_pdf_Export", scratch)
    txt = (scratch / source.with_suffix(".txt").name).read_text(encoding="utf-8-sig")
    pdf = scratch / source.with_suffix(".pdf").name
    extracted = pdf.with_suffix(".pdf.txt")
    run("pdftotext", "-layout", pdf, extracted)
    return [txt, extracted.read_text(encoding="utf-8"), docx_words(source)]


def check(folder):
    plans = sorted(folder.glob("*.plan.json"))
    if not plans:
        raise SystemExit(f"No file plans in {folder}.")
    if all(json.loads(path.read_text(encoding="utf-8")).get("tracked") for path in plans):
        check_tracked(folder, plans)
        return
    with tempfile.TemporaryDirectory(prefix="word-edit-reads-", dir=folder) as tmp:
        scratch = Path(tmp)
        profile = scratch / "profile"
        print("File | LibreOffice text | LibreOffice PDF | python-docx", flush=True)
        print("--- | --- | --- | ---", flush=True)
        failures = []
        for path in plans:
            plan = json.loads(path.read_text(encoding="utf-8"))
            if not {"aft_original", "aft_planned"} <= plan.keys():
                raise SystemExit(f"{path.name} did not come back from the Rust test.")
            statuses = ["matches", "matches", "matches"]
            number_labels = plan.get("number_labels", False)
            for label in ("before", "after"):
                source = folder / plan[label]
                expected = words(plan[f"expected_{label}"], number_labels)
                body = plan.get("plain_text_body")
                for index, text in enumerate(external_readers(source, profile, scratch)):
                    found = words(text, number_labels)
                    if found == expected:
                        continue
                    if index == 0 and body and found == words(body, number_labels):
                        if statuses[index] != "DIFFERS":
                            statuses[index] = "matches body only"
                    else:
                        failures.append(f"{source.name} reader {index + 1}: expected {expected!r}; got {found!r}")
                        statuses[index] = "DIFFERS"
            print(f"{plan['after']} | " + " | ".join(statuses), flush=True)
        if failures:
            raise SystemExit("\n".join(failures))


def check_tracked(folder, plans):
    with tempfile.TemporaryDirectory(prefix="word-revisions-", dir=folder) as tmp:
        scratch = Path(tmp)
        failures = []
        print("File | LibreOffice accept all | LibreOffice reject all", flush=True)
        print("--- | --- | ---", flush=True)
        with writer(scratch / "profile") as office:
            for path in plans:
                plan = json.loads(path.read_text(encoding="utf-8"))
                if not {"aft_original", "aft_planned"} <= plan.keys():
                    raise SystemExit(f"{path.name} did not come back from the Rust test.")
                source = folder / plan["after"]
                statuses = []
                for accept, label in ((True, "after"), (False, "before")):
                    numbered = plan["number_labels"]
                    expected = words(plan[f"expected_{label}"], numbered)
                    target = scratch / f"{source.stem}.{label}.txt"
                    try:
                        text = revision_text(office, source, target, accept)
                        found = words(text, numbered)
                        if found != expected:
                            raise RuntimeError(f"expected {expected!r}; got {found!r}")
                        paragraphs = TRACKED_PARAGRAPHS.get(path.name.removesuffix(".plan.json"))
                        if paragraphs and text.splitlines() != paragraphs[int(accept)]:
                            raise RuntimeError(f"unexpected paragraph breaks in {text!r}")
                        statuses.append("matches")
                    except RuntimeError as error:
                        failures.append(f"{source.name} {label}: {error}")
                        statuses.append("DIFFERS")
                print(f"{source.name} | " + " | ".join(statuses), flush=True)
        if failures:
            raise SystemExit("\n".join(failures))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--prepare", action="store_true", help="export the input Word files from LibreOffice")
    parser.add_argument("--tracked", action="store_true", help="prepare fixtures with Track Changes switched on")
    args = parser.parse_args()
    if args.prepare:
        prepare(args.folder.resolve(), args.tracked)
    else:
        check(args.folder.resolve())


if __name__ == "__main__":
    main()
