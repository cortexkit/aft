"""Tests for scripts/generate-module-page.py, which writes the Settings part of AFT's page."""

import importlib.util
import json
import re
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("generate_module_page", ROOT / "scripts/generate-module-page.py")
assert SPEC is not None and SPEC.loader is not None
module_page = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(module_page)


def leaves(node: dict, path: str = "") -> set[str]:
    """Settings that need a heading, read as CortexKit reads them.

    The names that a person chooses and the entries of a list add no path step.
    """
    if node.get("x-ck-kind") == "json":
        return {path}
    found = set()
    for name, child in node.get("properties", {}).items():
        found |= leaves(child, f"{path}/{name}")
    for child in (node.get("items"), *node.get("patternProperties", {}).values()):
        if child:
            found |= {leaf for leaf in leaves(child, path) if leaf != path}
    return found or {path}


class ModulePageTests(unittest.TestCase):
    def setUp(self) -> None:
        self.schema = json.loads(module_page.SCHEMA.read_text(encoding="utf-8"))
        self.notes = json.loads(module_page.NOTES.read_text(encoding="utf-8"))

    def render(self) -> str:
        return module_page.Generator(self.schema, self.notes).run()

    def assert_refused(self, message: str) -> None:
        with self.assertRaisesRegex(module_page.PageError, message):
            self.render()

    def test_page_is_current_and_covers_each_setting_once(self) -> None:
        page = module_page.PAGE.read_text(encoding="utf-8")
        self.assertEqual(module_page.splice(page, self.render()), page)
        settings = page.split("\n## Settings\n")[1].split("\n## ")[0]
        active, legacy = settings.split("\n### Settings kept for AFT 0.x\n")
        headings = re.findall(r"^### `(/[^`]*)`$", active, re.MULTILINE)
        legacy_paths = re.findall(r"^- `(/[^`]*)`$", legacy, re.MULTILINE)
        self.assertEqual(set(legacy_paths), {path for path, note in self.notes.items() if note.get("legacy")})
        self.assertEqual(len(legacy_paths), len(set(legacy_paths)))
        self.assertEqual(legacy_paths.count("/auto_update"), 1)
        self.assertNotIn("**Default:**", legacy)
        self.assertNotIn("### `/harnesses/", settings)
        wanted = leaves(self.schema)
        self.assertIn("/lsp/servers/binary", wanted)
        covered_as_groups = ["/harnesses", *legacy_paths]
        wanted = {
            path for path in wanted
            if not any(path == group or path.startswith(group + "/") for group in covered_as_groups)
        }
        self.assertLessEqual(wanted, set(headings))
        self.assertEqual(len(headings), len(set(headings)))
        for path in ("/disabled_tools", "/bash/detach_on_user_message", "/bash/filters"):
            self.assertIn(path, headings)
            setting = active.split(f"### `{path}`\n", 1)[1].split("\n### ", 1)[0]
            self.assertIn("**Default:**", setting)

    def test_visible_setting_cannot_be_listed_as_legacy(self) -> None:
        self.notes["/bash/compress"] = {"legacy": True}
        self.assert_refused("/bash/compress: a legacy setting must be hidden in the schema")

    def test_format_on_edit_does_not_promise_a_fixed_delay(self) -> None:
        setting = self.render().split("### `/format_on_edit`\n", 1)[1].split("\n### ", 1)[0]
        self.assertNotIn("90 seconds", setting)

    def test_new_setting_without_the_facts_it_needs_is_refused(self) -> None:
        setting = {
            "type": "integer",
            "title": "New limit",
            "description": "Limit something new.",
            "minimum": 0,
            "x-ck-layers": ["user"],
            "x-ck-apply": "live",
        }
        self.schema["properties"]["bash"]["properties"]["new_limit"] = setting
        self.assert_refused("/bash/new_limit: the schema has no usable range")
        self.notes["/bash/new_limit"] = {"values": "a whole number"}
        self.assert_refused("/bash/new_limit: the schema has no default")
        self.notes["/bash/new_limit"]["default"] = "not set"
        self.assertIn(
            "### `/bash/new_limit`\n\n**New limit.** Limit something new.\n\n"
            "- **Values:** a whole number\n- **Default:** not set\n"
            "- **Set in:** your user settings only\n- **Applies:** at once\n",
            self.render(),
        )
        setting["x-ck-apply"] = "later"
        self.assert_refused("/bash/new_limit: unknown x-ck-apply 'later'")

    def test_note_that_no_setting_uses_is_refused(self) -> None:
        self.notes["/bash/gone"] = {"note": "Old."}
        self.assert_refused("no setting uses /bash/gone")

    def test_note_cannot_hide_a_default_of_the_schema(self) -> None:
        self.notes["/bash/compress"] = {"default": "off"}
        self.assert_refused("/bash/compress: the schema already has a default")

    def test_inherited_description_and_missing_place_are_refused(self) -> None:
        roots = self.schema["properties"]["index"]["properties"]["roots"]
        path = roots["items"]["properties"]["path"]
        own, path["description"] = path["description"], roots["description"]
        self.assert_refused("/index/roots/path: no description of its own")
        path["description"] = own
        del self.schema["properties"]["memory"]["x-ck-order"]
        self.assert_refused("/memory: visible, but has no place on the Settings page")

    def test_words_and_markup_that_a_reader_cannot_use_are_refused(self) -> None:
        for text, message in (("Ask the daemon.", "'daemon' means nothing"), ("Use <this>.", "code span")):
            with self.subTest(text=text):
                self.notes["/bash/compress"] = {"note": text}
                self.assert_refused(message)


if __name__ == "__main__":
    unittest.main()
