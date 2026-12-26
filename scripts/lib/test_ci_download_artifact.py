"""Exercise bounded artifact retries against a local Actions API and blob store."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
import zipfile


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ci_download_artifact", ROOT / "scripts/ci-download-artifact.py")
assert SPEC is not None and SPEC.loader is not None
download = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(download)

NAME = "soak-artifact with spaces #1"
ARCHIVE = "test archive.tar.zst"


def make_zip(files):
    body = io.BytesIO()
    with zipfile.ZipFile(body, "w") as archive:
        for name, data in files.items():
            archive.writestr(name, data)
    return body.getvalue()


class ArtifactDownloadTests(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(temporary.cleanup)
        self.dest = Path(temporary.name)
        (self.dest / "unrelated.json").write_text("keep", encoding="ascii")
        self.zip_body = make_zip({"nested/data.txt": b"downloaded"})
        self.lookup_failures = 0
        self.artifacts = [{"id": 11, "name": NAME, "expired": False, "created_at": "2026-12-26T09:27:04Z"}]
        self.stall = False
        self.stall_started = threading.Event()
        self.release = threading.Event()
        self.requests = []
        testcase = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                url = urlsplit(self.path)
                testcase.requests.append((url.path, self.headers.get("Authorization")))
                if url.path == "/repos/owner/repo/actions/runs/7/artifacts":
                    if testcase.lookup_failures:
                        testcase.lookup_failures -= 1
                        self.send_error(429)
                        return
                    if parse_qs(url.query) != {"name": [NAME]}:
                        self.send_error(400)
                        return
                    data = {"artifacts": testcase.artifacts}
                    body = json.dumps(data).encode()
                elif url.path == "/repos/owner/repo/actions/artifacts/11/zip":
                    self.send_response(302)
                    self.send_header("Location", f"{testcase.url}/blob")
                    self.end_headers()
                    return
                elif url.path == "/blob":
                    body = testcase.zip_body
                    if testcase.stall:
                        self.send_response(200)
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body[:16])
                        self.wfile.flush()
                        testcase.stall_started.set()
                        testcase.release.wait(8)
                        return
                else:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        self.url = f"http://127.0.0.1:{server.server_port}"
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.addCleanup(self.release.set)
        self.args = (f"{self.url}/repos/owner/repo", "7", "test-token", NAME, self.dest)

    def assert_no_partial_files(self):
        self.assertEqual(list(self.dest.iterdir()), [self.dest / "unrelated.json"])
        self.assertEqual((self.dest / "unrelated.json").read_text(encoding="ascii"), "keep")

    def test_stalled_body_is_killed_at_deadline_and_removed(self):
        self.stall = True
        started = time.monotonic()
        with self.assertRaisesRegex(download.DownloadError, "Artifact ZIP download: attempt deadline exceeded"):
            download.download_attempt(*self.args, "", 2)
        self.assertTrue(self.stall_started.is_set(), "curl never reached the stalled body")
        self.assertLess(time.monotonic() - started, 5)
        self.assert_no_partial_files()

    def test_429_then_success_retries_without_forwarding_api_token_to_blob(self):
        self.lookup_failures = 1
        with patch.object(download, "sleep") as sleep:
            self.assertEqual(download.retry_download(*self.args, "", 5), 0)
        sleep.assert_called_once_with(60)
        self.assertEqual([auth for _, auth in self.requests], ["Bearer test-token"] * 3 + [None])
        self.assertEqual((self.dest / "nested/data.txt").read_bytes(), b"downloaded")
        self.assertEqual({path.name for path in self.dest.iterdir()}, {"nested", "unrelated.json"})

    def test_the_newest_file_of_a_repeated_job_counts(self):
        # GitHub's ids don't follow the time: the older file can have the higher one.
        older = {"id": 12, "name": NAME, "expired": False, "created_at": "2026-12-26T08:39:35Z"}
        gone = {"id": 13, "name": NAME, "expired": True, "created_at": "2026-12-26T10:00:00Z"}
        for artifacts in ([*self.artifacts, older, gone], [gone, older, *self.artifacts]):
            self.artifacts = artifacts
            download.download_attempt(*self.args, "", 5)
        self.assertEqual({path for path, _ in self.requests if path.endswith("/zip")},
                         {"/repos/owner/repo/actions/artifacts/11/zip"})
        self.artifacts = [gone]
        with self.assertRaisesRegex(download.DownloadError, "No unexpired artifact"):
            download.download_attempt(*self.args, "", 5)

    def test_corrupt_zip_fails_closed_after_three_attempts(self):
        self.zip_body = b"not a zip file"
        with patch.object(download, "sleep") as sleep:
            self.assertEqual(download.retry_download(*self.args, "", 5), 1)
        self.assertEqual([call.args for call in sleep.call_args_list], [(60,), (120,)])
        self.assertEqual(sum(path == "/blob" for path, _ in self.requests), 3)
        self.assert_no_partial_files()

    def test_zstd_requires_the_producer_size_and_an_intact_frame(self):
        compressed = subprocess.run(["zstd", "-q", "-c"], input=b"test executable" * 1000,
                                    capture_output=True, check=True).stdout
        for data, size, error in (
            (compressed, None, "Missing archive or producer size record"),
            (compressed, len(compressed) + 1, "Archive size mismatch"),
            (compressed[:-1], len(compressed) - 1, "zstd verification failed"),
        ):
            with self.subTest(error=error):
                files = {ARCHIVE: data}
                if size is not None:
                    files[ARCHIVE + ".size"] = str(size).encode("ascii")
                self.zip_body = make_zip(files)
                with self.assertRaisesRegex(download.DownloadError, error):
                    download.download_attempt(*self.args, ARCHIVE, 5)
                self.assert_no_partial_files()
        self.zip_body = make_zip({ARCHIVE: compressed, ARCHIVE + ".size": str(len(compressed))})
        download.download_attempt(*self.args, ARCHIVE, 5)
        self.assertEqual((self.dest / ARCHIVE).read_bytes(), compressed)
        self.assertEqual((self.dest / (ARCHIVE + ".size")).read_text(), str(len(compressed)))
