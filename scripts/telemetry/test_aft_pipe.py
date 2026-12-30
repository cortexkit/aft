import os
from pathlib import Path
import unittest
from unittest.mock import patch

import aft_pipe


class MeasurementBuildTests(unittest.TestCase):
    def test_build_selects_only_the_pipe_with_release_and_measurement_features(self):
        with patch.object(aft_pipe.os, "name", "posix"):
            self.assertEqual(aft_pipe.build_command(), [
                "cargo", "build", "--profile", "release", "-p", "agent-file-tools",
                "--bin", "aft-pipe", "--features", "wasm-grammars,stdin-loop",
            ])
            census = aft_pipe.build_command("ci-storm", ("callgraph-shape-census",))
        self.assertIn("ci-storm", census)
        self.assertEqual(census[-1], "wasm-grammars,stdin-loop,callgraph-shape-census")

    def test_a_missing_override_does_not_build_or_fall_back(self):
        with patch.object(aft_pipe.subprocess, "run") as build:
            with self.assertRaisesRegex(RuntimeError, r"aft-pipe.*missing-aft.*--bin aft-pipe"):
                aft_pipe.ensure_binary(Path.cwd(), "./missing-aft")
        build.assert_not_called()

    def test_default_path_respects_cargo_target_and_profile(self):
        with patch.dict(os.environ, {"CARGO_TARGET_DIR": "unstaged-target"}):
            path = aft_pipe.binary_path(Path.cwd(), "ci-storm")
        self.assertEqual(path.parent, Path.cwd() / "unstaged-target/ci-storm")
        self.assertEqual(path.stem, "aft-pipe")

    def test_default_build_requests_the_features_even_for_an_existing_path(self):
        root = Path.cwd()
        with patch.object(aft_pipe.subprocess, "run") as build, \
                patch.object(Path, "is_file", return_value=True), \
                patch.object(os, "access", return_value=True), \
                patch.object(aft_pipe, "require_binary", side_effect=lambda path, *_: path):
            path = aft_pipe.ensure_binary(root)
        self.assertEqual(path, aft_pipe.binary_path(root))
        build.assert_called_once_with(aft_pipe.build_command(), cwd=root, check=True)


if __name__ == "__main__":
    unittest.main()
