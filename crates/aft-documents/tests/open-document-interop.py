#!/usr/bin/env python3
"""Prepare made-up OpenDocument packages by saving flat source in LibreOffice.

Pass the output folder as AFT_ODF_INTEROP_DIR when running the ignored
odf_libreoffice_interop test. This script never runs AFT or Cargo.
"""

import argparse
import subprocess
from pathlib import Path
from zipfile import ZipFile


NS = '''xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
 xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
 xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
 xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
 xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
 xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
 xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
 xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"'''
MIME = "application/vnd.oasis.opendocument."

WRITER = """<office:text>
 <text:h text:outline-level="2">Lantern ledger</text:h>
 <text:p>Three<text:s text:c="3"/>spaces and<text:tab/>a tab.<text:line-break/>Next line.</text:p>
 <text:p>The keeper recorded it.<text:note text:id="ftn1" text:note-class="footnote">
  <text:note-citation>1</text:note-citation><text:note-body><text:p>Keeper's note</text:p></text:note-body>
 </text:note></text:p>
 <table:table table:name="Supplies"><table:table-column/>
  <table:table-row><table:table-cell office:value-type="string"><text:p>Paper cell</text:p></table:table-cell></table:table-row>
 </table:table>
 <text:p>Beside it: <draw:custom-shape text:anchor-type="as-char" svg:width="4cm" svg:height="1cm"><text:p>Shape words</text:p>
  <draw:enhanced-geometry svg:viewBox="0 0 21600 21600" draw:type="rectangle" draw:enhanced-path="M 0 0 L 21600 0 21600 21600 0 21600 0 0 Z N"/></draw:custom-shape></text:p>
 <text:bibliography text:name="Sources"><text:bibliography-source/><text:index-body><text:p>Vale, M.: Lantern keeping</text:p></text:index-body></text:bibliography>
 <text:section text:name="Private" text:display="none"><text:p>Hidden inventory</text:p></text:section>
</office:text>"""

IMPRESS = """<office:presentation>
 <draw:page draw:name="Winter survey" draw:master-page-name="Default">
  <draw:frame presentation:class="title" svg:x="1cm" svg:y="1cm" svg:width="24cm" svg:height="2cm">
   <draw:text-box><text:p>Winter survey</text:p></draw:text-box>
  </draw:frame>
  <draw:frame svg:x="1cm" svg:y="5cm" svg:width="24cm" svg:height="4cm">
   <draw:text-box><text:p>Copper sextant</text:p></draw:text-box>
  </draw:frame>
  <presentation:notes>
   <draw:frame presentation:class="notes" svg:x="1cm" svg:y="10cm" svg:width="15cm" svg:height="2cm">
    <draw:text-box><text:p>Speaker note</text:p></draw:text-box>
   </draw:frame>
  </presentation:notes>
 </draw:page>
 <draw:page draw:name="Appendix" draw:style-name="Hidden" draw:master-page-name="Default">
  <draw:frame svg:x="1cm" svg:y="2cm" svg:width="24cm" svg:height="3cm">
   <draw:text-box><text:p>Unshown figures</text:p></draw:text-box>
  </draw:frame>
 </draw:page>
</office:presentation>"""


def flat(kind, body):
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<office:document {NS} office:version="1.3" office:mimetype="{MIME}{kind}">
 <office:automatic-styles>
  <style:page-layout style:name="Layout"><style:page-layout-properties fo:page-width="28cm" fo:page-height="21cm"/></style:page-layout>
  <style:style style:name="Hidden" style:family="drawing-page"><style:drawing-page-properties presentation:visibility="hidden"/></style:style>
 </office:automatic-styles>
 <office:master-styles><style:master-page style:name="Default" style:page-layout-name="Layout"/></office:master-styles>
 <office:body>{body}</office:body>
</office:document>"""


def save(soffice, output, source, ending, filter_name, kind):
    target = output / f"interop.{ending}"
    target.unlink(missing_ok=True)
    profile = (output / "lo-profile").as_uri()
    completed = subprocess.run(
        [soffice, f"-env:UserInstallation={profile}", "--headless", "--convert-to",
         f"{ending}:{filter_name}", "--outdir", str(output), str(source)],
        check=True, capture_output=True, text=True, timeout=90,
    )
    if not target.is_file():
        raise RuntimeError(f"LibreOffice did not save {target}: {completed.stdout}{completed.stderr}")
    with ZipFile(target) as package:
        if package.read("mimetype").decode("ascii") != MIME + kind:
            raise RuntimeError(f"LibreOffice saved an unexpected file type: {target}")
    print(target)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--soffice", default="soffice", help="path to LibreOffice's soffice")
    parser.add_argument("output", type=Path, help="directory for the four generated fixtures")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    writer = output / "interop.fodt"
    slides = output / "interop.fodp"
    writer.write_text(flat("text", WRITER), encoding="utf-8")
    slides.write_text(flat("presentation", IMPRESS), encoding="utf-8")
    save(args.soffice, output, writer, "odt", "writer8", "text")
    save(args.soffice, output, writer, "ott", "writer8_template", "text-template")
    save(args.soffice, output, slides, "odp", "impress8", "presentation")
    save(args.soffice, output, slides, "otp", "impress8_template", "presentation-template")


if __name__ == "__main__":
    main()
