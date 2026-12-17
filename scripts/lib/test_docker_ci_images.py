"""Keep CI container images off Docker Hub's anonymous pull endpoint."""

from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[2]


class DockerCiImagesTest(unittest.TestCase):
    def test_external_images_use_mirror(self):
        expected = {
            "tests/docker/Dockerfile.build-linux": ["rust:1-bookworm"],
            "tests/docker/Dockerfile.linux-x64": ["debian:bookworm-slim"],
            "tests/docker/Dockerfile.setup-sandbox": ["debian:bookworm-slim"],
            "tests/docker/opencode2/harness/Dockerfile": [
                "rust:1-bookworm", "node:24-bookworm-slim",
                "node:24-bookworm", "node:24-bookworm-slim",
            ],
        }
        for path, images in expected.items():
            with self.subTest(path=path):
                text = (ROOT / path).read_text()
                refs = re.findall(r"^FROM\s+(?:--platform=\S+\s+)?(\S+)", text, re.MULTILINE)
                refs = [ref for ref in refs if ref != "aft-${AFT_BINARY_SOURCE}"]
                self.assertEqual(refs, [f"mirror.gcr.io/library/{image}" for image in images])
                self.assertNotRegex(text, r"(?m)^#\s*syntax=")

    def test_bind_mount_check_defaults_to_mirror(self):
        text = (ROOT / "tests/docker/check-bind-mount-root.sh").read_text()
        self.assertIn('image="${AFT_BIND_CHECK_IMAGE:-mirror.gcr.io/library/ubuntu:22.04}"', text)


if __name__ == "__main__":
    unittest.main()
