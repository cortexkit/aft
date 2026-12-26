#!/usr/bin/env python3
"""Tests of scripts/lib/rust_test_shards.py."""

import json
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest
import unittest.mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rust_test_shards as shards  # noqa: E402


def program(kind: str, binary: str, *tests: str, package: str = "aft") -> dict:
    return {"kind": kind, "package-name": package, "binary-name": binary, "testcases": {name: {} for name in tests}}


class RustTestShardsTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)

    def inventory(self, *programs: dict, name: str = "list.json") -> Path:
        path = self.folder / name
        path.write_text(json.dumps({"rust-suites": {str(number): item for number, item in enumerate(programs)}}))
        return path

    def test_every_test_is_in_exactly_one_shard(self):
        names = {f"module_{number % 7}::test_{number}" for number in range(500)}
        seconds = {f"module_{number % 7}::test_{number}": float(number) for number in range(20, 60)}
        for count in (1, 3, 8, 9):
            parts = shards.split(names, count, seconds)
            self.assertEqual(len(parts), count)
            self.assertEqual(sum(map(len, parts)), len(names))
            self.assertEqual(set().union(*parts), names)

    def test_long_tests_go_to_the_shard_with_the_least_work(self):
        seconds = {"a": 100.0, "b": 90.0, "c": 45.0, "d": 40.0, "e": 30.0, "gone": 500.0}
        parts = shards.split(set("abcde"), 2, seconds)
        # A time without a test takes no room: "gone" is not counted.
        self.assertEqual(parts, [{"a", "d"}, {"b", "c", "e"}])

    def test_the_split_does_not_depend_on_the_order_or_on_other_tests(self):
        names = {f"test_{number}" for number in range(100)}
        one, more = shards.split(names, 3, {}), shards.split(names | {"new_test"}, 3, {})
        for before, after in zip(one, more):
            self.assertLessEqual(before, after)

    def test_suites_follow_the_filters_of_the_gate(self):
        path = self.inventory(program("lib", "aft", "lib_test"), program("bin", "aft", "bin_test"),
                              program("test", "integration", "integration_test"),
                              program("test", "watcher_integration", "watcher_test"),
                              program("test", "consent", "consent_test", package="aft-subc"),
                              program("example", "tool", "example_test"))
        with unittest.mock.patch.dict(os.environ, {"AFT_NEXTEST_SUBC_SPLIT_IN_UNIT_SHARDS": "0"}):
            self.assertEqual(shards.suite_tests("unit", [path]), {"lib_test", "bin_test"})
            self.assertEqual(shards.suite_tests("integration", [path]), {"integration_test", "consent_test"})
        with unittest.mock.patch.dict(os.environ, {"AFT_NEXTEST_SUBC_SPLIT_IN_UNIT_SHARDS": "1"}):
            self.assertEqual(shards.suite_tests("unit", [path]), {"lib_test", "bin_test", "consent_test"})
            self.assertEqual(shards.suite_tests("integration", [path]), {"integration_test"})

    def test_an_empty_suite_and_an_unusual_name_are_refused(self):
        with self.assertRaisesRegex(ValueError, "no integration tests"):
            shards.suite_tests("integration", [self.inventory(program("lib", "aft", "lib_test"))])
        with self.assertRaisesRegex(ValueError, "needs escaping"):
            shards.suite_tests("unit", [self.inventory(program("lib", "aft", "a) | all("))])

    def test_the_configuration_keeps_the_repositorys_settings_and_adds_the_shard(self):
        base = shards.CONFIG.read_text(encoding="utf-8")
        text = shards.shard_config({"slow", "slower", "quick"}, {"slow": 12.0, "slower": 240.0}, base)
        chosen = re.search(r"\[profile\.gate\]\ndefault-filter = '(.*)'\n", text)
        self.assertEqual(set(re.findall(r"test\(=(\w+)\)", chosen[1])), {"slow", "slower", "quick"})
        # The filter for other platforms replaces the profile's there, so it must
        # choose the same tests and still leave the source guards out.
        platform = re.findall(r"^default-filter = '\((.*)\) and \((.*)\)'$", text, re.MULTILINE)
        self.assertEqual(platform, [(chosen[1], "not test(/source_guard/)")])
        for line in base.splitlines():
            if not line.startswith("default-filter"):
                self.assertIn(line, text)
        # nextest takes the first matching override, so the added ones come last.
        added = text[text.rindex("terminate-after"):]
        self.assertIn("filter = 'test(=slower)'\npriority = 80", added)
        self.assertIn("filter = 'test(=slow)'\npriority = 60", added)
        self.assertNotIn("quick", added)

    def test_a_default_filter_that_would_replace_the_shard_is_refused(self):
        with self.assertRaisesRegex(ValueError, "only in an override"):
            shards.shard_config({"one"}, {}, "[profile.gate]\n[profile.other]\ndefault-filter = 'all()'\n")

    def test_a_long_list_stays_shallow(self):
        text = shards.any_of({f"test_{number}" for number in range(5000)})
        depth = deepest = 0
        for character in re.sub(r"test\(=\w+\)", "", text):
            depth += {"(": 1, ")": -1}.get(character, 0)
            deepest = max(deepest, depth)
        self.assertLess(deepest, 20)
        self.assertEqual(text.count("test(="), 5000)

    def test_shard_names_are_checked(self):
        self.assertEqual(shards.parse_shard("time:2/9"), (2, 9))
        for value in ("time:0/9", "time:10/9", "hash:1/9", "2/9", ""):
            with self.subTest(value=value), self.assertRaises(ValueError):
                shards.parse_shard(value)

    def test_times_are_read_from_job_logs(self):
        log = self.folder / "log"
        log.write_text("2026-12-25T10:00:00Z \x1b[32;1m        PASS\x1b[0m [  40.000s] ( 12/345) aft-db db::slow\n"
                       "2026-12-25T10:00:00Z         PASS [  20.000s] aft-db db::slow\n"
                       "2026-12-25T10:00:00Z         PASS [   0.100s] aft-db db::quick\n"
                       "2026-12-25T10:00:00Z         FAIL [ 100.000s] aft-db db::red\n")
        self.assertEqual(shards.measure([f"linux={log}"]), {"db::slow": {"linux": 30.0}})
        with self.assertRaises(ValueError):
            shards.measure([str(log)])

    def test_the_stored_times_are_usable_on_every_platform(self):
        for system in shards.PLATFORMS:
            seconds = shards.measured(system)
            self.assertGreater(len(seconds), 50, system)
            self.assertGreaterEqual(min(seconds.values()), shards.WORTH_LISTING)


if __name__ == "__main__":
    unittest.main()
