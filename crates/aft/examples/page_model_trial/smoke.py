"""Check the built trial and real confined AFT child without the engine kit."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def main(trial, aft, work):
    fixture = Path(__file__).resolve().parents[3] / "aft-documents/tests/files/scans.pdf"
    with tempfile.TemporaryDirectory(prefix="page-model-smoke-", dir=work) as directory:
        root = Path(directory).resolve()
        out = root / "out"
        command = [trial, "--fake", "--aft", aft, "--out", str(out), str(fixture)]
        env = {**os.environ, "HOME": str(root / "person")}
        install = Path(env["HOME"]) / ".local/share/cortexkit"
        install.mkdir(parents=True)
        alias = root / "alias"
        alias.symlink_to(install)
        rejected = subprocess.run(
            [*command, "--scratch", str(alias / "not-created")], env=env,
            capture_output=True, text=True, timeout=10,
        )
        if not rejected.returncode or "installed CortexKit folder" not in rejected.stderr or any(install.iterdir()):
            raise RuntimeError(f"trial did not reject a symlink into the installed folder: {rejected.stderr}")
        subprocess.run([*command, "--scratch", str(root / "scratch")], env=env, check=True, timeout=300)
        [report] = out.glob("trial-*/*.md")
        text = report.read_text(encoding="utf-8")
        for marker in ("## Page 1", "First answer:", "Final answer:", "### Read after grep", "TrialMarigold"):
            if marker not in text:
                raise RuntimeError(f"report missing {marker!r}")
        if not re.search(r"Grep matches: [1-9][0-9]*\.", text):
            raise RuntimeError("grep did not find the fake-only table cell")
        for page in (1, 2):
            section = text.split(f"## Page {page}\n", 1)[1].split("\n## ", 1)[0]
            rendered = section.split("### Final read\n", 1)[1]
            if set(re.findall(r"^\s*\d+: .*?\bpage (\d+)\b.*?──", rendered, re.M)) != {str(page)}:
                raise RuntimeError(f"read for page {page} did not select that page alone")
        answers = report.with_suffix(".answers")
        for operation, key in (("models.catalog", "models"), ("page.layout", "blocks"), ("page.read", "text")):
            replies = list(answers.glob(f"*-{operation}.json"))
            if not replies or not all(key in json.loads(file.read_text())["result"] for file in replies):
                raise RuntimeError(f"missing or malformed recorded {operation} answer")
        if any(install.iterdir()):
            raise RuntimeError("trial touched the installed folder")
    print("page_model_trial --fake smoke passed (real AFT child, read, grep, reply files, and isolation)")


if __name__ == "__main__":
    main(*sys.argv[1:])
