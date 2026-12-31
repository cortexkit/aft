"""Exercise the local push preflight without a network or a real push."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "gated-push.sh"


class GatedPushTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.tools = self.root / "bin"
        self.tools.mkdir()
        self.stub("git", """\
case "$*" in
  'rev-parse --show-toplevel') printf '%s\\n' "$PWD" ;;
  'rev-parse --git-dir') printf '%s\\n' .git ;;
  'push origin main'|'fetch -q origin main') printf '%s\\n' "$*" >> git-calls ;;
  'rev-list --count origin/main..main') printf '0\\n' ;;
  *) exit 99 ;;
esac
""")
        self.stub("cargo", """\
[ "$*" = 'fmt --all -- --check' ] || exit 99
printf '%s\\n' "$*" > cargo-calls
exit "$FMT_STATUS"
""")
        self.stub("bunx", "echo 'unexpected Bun command' >&2\nexit 99\n")

    def stub(self, name, body):
        path = self.tools / name
        path.write_text("#!/bin/sh\n" + body)
        path.chmod(0o755)

    def run_gate(self, *, fmt_status=0, gate_status=0):
        return subprocess.run(
            ["bash", SCRIPT, "--", "sh", "-c", f"exit {gate_status}"],
            cwd=self.root, capture_output=True, text=True, timeout=15,
            env={**os.environ, "PATH": f"{self.tools}{os.pathsep}{os.environ['PATH']}",
                 "AFT_GATE_DEMOTED": "1", "AFT_GATE_LOG": str(self.root / "gate.log"),
                 "FMT_STATUS": str(fmt_status)},
        )

    def test_pushes_and_verifies_without_bun(self):
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.root / "cargo-calls").read_text(), "fmt --all -- --check\n")
        self.assertEqual((self.root / "git-calls").read_text(), "push origin main\nfetch -q origin main\n")
        self.assertIn("push verified", result.stdout)

    def test_refuses_to_push_on_cargo_format_drift(self):
        result = self.run_gate(fmt_status=1)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("cargo fmt drift", result.stderr)
        self.assertFalse((self.root / "git-calls").exists())

    def test_preserves_gate_failure_without_running_preflight(self):
        result = self.run_gate(gate_status=17)
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        self.assertFalse((self.root / "cargo-calls").exists())
        self.assertFalse((self.root / "git-calls").exists())


if __name__ == "__main__":
    unittest.main()
