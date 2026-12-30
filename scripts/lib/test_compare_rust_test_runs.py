import unittest

from compare_rust_test_runs import compare, inventory


class CompareRustTestRunsTests(unittest.TestCase):
    def test_skip_output_takes_precedence_over_a_pass(self):
        data = {
            "found": ["a", "b", "c", "d"],
            "ran": ["a", "b", "c"],
            "skipped": ["c"],
            "output": {"a": "setup\nSKIP: TypeScript unavailable\n", "b": "SKIPPER: ordinary output"},
        }
        self.assertEqual(inventory(data), {"a": "skipped", "b": "ran", "c": "skipped", "d": "not_run"})

    def test_reports_moved_missing_added_and_status_changes(self):
        before = {"found": ["aft::bin::helper", "removed", "formerly_skipped", "no_result"],
                  "ran": ["aft::bin::helper", "removed"], "skipped": ["formerly_skipped"]}
        after = {"found": ["aft::lib::helper", "added", "formerly_skipped", "no_result"],
                 "ran": ["aft::lib::helper", "added", "formerly_skipped"], "skipped": []}
        self.assertEqual(compare(before, after, {"aft::bin::helper": "aft::lib::helper"}), {
            "missing": ["removed"],
            "added": ["added"],
            "moved": {"aft::bin::helper": "aft::lib::helper"},
            "previously_skipped": ["formerly_skipped"],
            "not_run": ["no_result"],
            "transitions": [{"before": "formerly_skipped", "after": "formerly_skipped", "from": "skipped", "to": "ran"}],
        })

    def test_rejects_empty_inventories_and_unknown_test_results(self):
        with self.assertRaisesRegex(ValueError, "found no tests"):
            inventory({"found": [], "ran": [], "skipped": []})
        with self.assertRaisesRegex(ValueError, "results for tests not found: b"):
            inventory({"found": ["a"], "ran": ["b"], "skipped": []})

    def test_rejects_moves_that_hide_a_second_test(self):
        data = {"found": ["a", "b"], "ran": ["a", "b"], "skipped": []}
        with self.assertRaisesRegex(ValueError, "multiple old tests"):
            compare(data, data, {"a": "b"})
