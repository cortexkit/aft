#!/usr/bin/env python3
"""Write the Settings part of docs/module/aft.md from AFT's settings schema.

The schema, assets/aft.settings.json, is what AFT tells CortexKit about its
settings: approved titles and descriptions, defaults, choices, order and
sections. A Rust test keeps that file equal to the program's own output.
scripts/module-page-settings.json adds what the schema can't say, such as the
real range of a number or a default that depends on the computer. A setting that
needs an entry there and has none is an error, and so is an entry that no
setting uses.

Usage:
  python3 scripts/generate-module-page.py            rewrite the Settings part
  python3 scripts/generate-module-page.py --check    fail if it would change
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
PAGE = ROOT / "docs/module/aft.md"
SCHEMA = ROOT / "assets/aft.settings.json"
NOTES = ROOT / "scripts/module-page-settings.json"
# These are link definitions that nothing uses. They show nowhere, while the
# documentation site prints HTML comments as text.
BEGIN = "[//]: # (settings:begin)"
END = "[//]: # (settings:end)"

# "only" replaces everything under a heading, for settings nobody should use.
NOTE_KEYS = {"applies", "default", "description", "note", "only", "set_in", "title", "values"}
# The schema marks settings that wait for a new session only with this sentence.
NEXT_SESSION = " Applies to chats that start after the change."
APPLIES = {
    "live": "at once",
    "next_session": "to new chats",
    "new_sessions": "when a chat next opens in the project",
    "module_restart": "after AFT restarts",
}
PLUGINS_ONLY = "only AFT's plugins for coding apps, not agents that run in CortexKit"
SAFETY_LEVELS = ("open", "balanced", "careful", "locked")
# Angle brackets and braces outside code spans could be read as markup.
CODE_SPANS = re.compile(r"\{(?:vault|env):[^}]*\}|Name <[^>]+>")
FORBIDDEN = re.compile(r"\bdaemon\b|\baft_\w+|\bsubc\b|\bSynapse\b|\bstamped\b", re.IGNORECASE)


class PageError(ValueError):
    """The schema, the notes and the page don't fit together."""


def code(value: object) -> str:
    text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)
    return f"`{text}`"


def prose(text: str) -> str:
    parts = re.split(r"(`[^`]*`)", text.strip())
    return "".join(
        part if part.startswith("`") else CODE_SPANS.sub(lambda m: f"`{m.group()}`", part) for part in parts
    )


def single(node: dict, field: str, path: str) -> dict | None:
    """The one schema of a map's values or a list's entries."""
    value = node.get(field)
    if field == "patternProperties" and value is not None:
        if len(value) != 1:
            raise PageError(f"{path}: expected one pattern, found {len(value)}")
        [value] = value.values()
    return value


def is_group(node: dict) -> bool:
    return bool(node.get("properties")) and node.get("x-ck-kind") != "json"


def singleton_in_section(path: str, node: dict) -> tuple[str, dict] | None:
    """The object retains its JSON path without becoming its own page section."""
    if node.get("x-ck-section") and is_group(node) and not node.get("description"):
        members = children(path, node)
        if len(members) == 1:
            return members[0]
    return None


def children(path: str, node: dict) -> list[tuple[str, dict]]:
    """Settings below a node. A list entry or a name you choose adds no path step."""
    if node.get("x-ck-kind") == "json":
        return []
    found = [(f"{path}/{name}", child) for name, child in node.get("properties", {}).items()]
    for field in ("items", "patternProperties"):
        entry = single(node, field, path)
        if entry is not None and entry.get("type") == "object" and entry.get("properties"):
            found += [(f"{path}/{name}", child) for name, child in entry["properties"].items()]
    return found


def choices(node: dict) -> list[str]:
    if node.get("x-ck-kind") == "json":
        return []
    if "oneOf" in node:
        return [
            code(choice["const"]) + ("" if choice["title"].lower() == choice["const"] else f" ({choice['title']})")
            for choice in node["oneOf"]
        ]
    return [code(value) for value in node.get("enum", [])]


def values_text(path: str, node: dict, note: dict) -> str:
    if "values" in note:
        return note["values"]
    if options := choices(node):
        return ", ".join(options)
    kind = node.get("type")
    if kind == "boolean":
        return "`true` or `false`"
    if kind == "integer":
        # The schema gives every whole number a minimum of 0 because of how the
        # program stores it, so 0 alone doesn't say what the setting accepts.
        if node.get("minimum") and "maximum" in node:
            return f"a whole number from {node['minimum']} to {node['maximum']}"
        raise PageError(f"{path}: the schema has no usable range; add \"values\" to {NOTES.name}")
    entry = single(node, "items", path) or single(node, "patternProperties", path)
    if entry is not None:
        shape = "a list" if kind == "array" else "one entry for each name you choose"
        if options := choices(entry):
            return f"{shape}, using {', '.join(options)}"
        if entry.get("type") == "object" and entry.get("properties"):
            return f"{shape}, with the settings below"
        if entry.get("type") == "string":
            return "a list of texts" if kind == "array" else "a text for each name you choose"
    if kind == "string":
        return "text"
    raise PageError(f"{path}: can't describe its values; add \"values\" to {NOTES.name}")


def default_text(path: str, node: dict, note: dict) -> str:
    if "default" in note:
        if "default" in node:
            raise PageError(f"{path}: the schema already has a default; remove it from {NOTES.name}")
        return note["default"]
    if "default" not in node:
        raise PageError(f"{path}: the schema has no default; add \"default\" to {NOTES.name}")
    value = node["default"]
    if value in ([], {}):
        return "empty"
    if isinstance(value, list) and all(isinstance(item, str) for item in value):
        return ", ".join(code(item) for item in value)
    return code(value)


def set_in_text(path: str, node: dict, note: dict) -> str:
    if "set_in" in note:
        return note["set_in"]
    layers = node.get("x-ck-layers")
    if layers == ["user"]:
        return "your user settings only"
    if layers != ["user", "workspace", "project"]:
        raise PageError(f"{path}: unknown settings layers {layers!r}")
    bound = node.get("x-ck-bound")
    if bound is None:
        return "user or project settings"
    if bound not in ("raise_only", "lower_only"):
        raise PageError(f"{path}: unknown bound {bound!r}")
    kind = node.get("type")
    if kind == "boolean":
        limit = "turn it on" if bound == "raise_only" else "turn it off"
    elif kind == "integer":
        limit = "raise it" if bound == "raise_only" else "lower it"
    else:
        limit = "choose a stricter value"
    return f"user or project settings; a project can only {limit}"


def applies_text(path: str, node: dict, note: dict, next_session: bool) -> str:
    if "applies" in note:
        return note["applies"]
    apply = "next_session" if next_session else node.get("x-ck-apply")
    if apply not in APPLIES:
        raise PageError(f"{path}: unknown x-ck-apply {apply!r}")
    return APPLIES[apply]


class Generator:
    def __init__(self, schema: dict, notes: dict) -> None:
        self.schema = schema
        self.notes = notes
        self.used: set[str] = set()
        self.blocks: list[str] = []
        for path, note in notes.items():
            if not isinstance(note, dict) or not note or note.keys() - NOTE_KEYS:
                raise PageError(f"{NOTES.name}: {path} may have only {', '.join(sorted(NOTE_KEYS))}")

    def note(self, path: str) -> dict:
        self.used.add(path)
        return self.notes.get(path, {})

    def setting(self, path: str, node: dict, inherited: str, plugins_only: bool) -> None:
        if singleton := singleton_in_section(path, node):
            self.setting(*singleton, inherited, plugins_only)
            return
        note = self.note(path)
        if "only" in note:
            self.blocks.append(f"### {code(path)}\n\n{prose(note['only'])}")
            for child_path, child in children(path, node):
                self.setting(child_path, child, "", True)
            return
        plugins_only = plugins_only or node.get("x-ck-hidden") is True
        text = node.get("description", "").removesuffix(NEXT_SESSION)
        next_session = text != node.get("description", "")
        if "description" in note:
            text = note["description"]
        elif not text or text == inherited:
            raise PageError(f"{path}: no description of its own; add \"description\" to {NOTES.name}")
        title = note.get("title", node.get("title"))
        if not title:
            raise PageError(f"{path}: the schema has no title")
        sentences = [f"**{title}.** {prose(text)}"]
        if "note" in note:
            sentences.append(prose(note["note"]))
        lines = [f"### {code(path)}", "", " ".join(sentences)]
        if not is_group(node):
            lines += [
                "",
                f"- **Values:** {values_text(path, node, note)}",
                f"- **Default:** {default_text(path, node, note)}",
                f"- **Set in:** {set_in_text(path, node, note)}",
                f"- **Applies:** {applies_text(path, node, note, next_session)}",
            ]
            lines += [f"- **Works on:** {self.platforms(path, node)} only"] if "x-ck-platforms" in node else []
            lines += [f"- **Used by:** {PLUGINS_ONLY}"] if plugins_only else []
        elif plugins_only:
            lines[-1] += f" Used by {PLUGINS_ONLY}."
        self.blocks.append("\n".join(lines))
        for child_path, child in children(path, node):
            self.setting(child_path, child, node.get("description", ""), plugins_only)

    def platforms(self, path: str, node: dict) -> str:
        names = {"macos": "macOS", "linux": "Linux", "windows": "Windows"}
        try:
            return " and ".join(names[name] for name in node["x-ck-platforms"])
        except KeyError as error:
            raise PageError(f"{path}: unknown platform {error}") from None

    def overrides(self, node: dict) -> None:
        """One line for each setting that can have its own value for one coding app."""
        def walk(path: str, child: dict) -> None:
            if not is_group(child):
                self.blocks.append(f"### {code('/harnesses' + path)}\n\nAs {code(path)}, for one coding app only.")
            for item in children(path, child):
                walk(*item)

        [entry] = node["patternProperties"].values()
        for name, child in entry["properties"].items():
            walk(f"/{name}", child)

    def sections(self, visible: list[tuple[str, dict]]) -> str:
        grouped: dict[str, list[str]] = {}
        for name, node in visible:
            path = f"/{name}"
            singleton = singleton_in_section(path, node)
            grouped.setdefault(node.get("x-ck-section") or node["title"], []).append(code(singleton[0] if singleton else path))
        lines = ["The Settings page in the Alfonso apps shows these settings in the same order:", ""]
        return "\n".join(lines + [f"- **{title}:** {', '.join(keys)}" for title, keys in grouped.items()])

    def safety_levels(self) -> str:
        """What each CortexKit safety level writes, from the marks in the schema."""
        rows: dict[str, dict] = {}
        def walk(path: str, node: dict) -> None:
            if "x-ck-safety" in node:
                rows[path] = node["x-ck-safety"]
            for name, child in node.get("properties", {}).items():
                walk(f"{path}/{name}", child)

        walk("", self.schema)
        lines = [
            "A CortexKit safety level sets these AFT settings:",
            "",
            f"| Setting | {' | '.join(level.title() for level in SAFETY_LEVELS)} |",
            f"| --- |{' --- |' * len(SAFETY_LEVELS)}",
        ]
        for path, levels in rows.items():
            if tuple(levels) != SAFETY_LEVELS:
                raise PageError(f"{path}: expected the safety levels {', '.join(SAFETY_LEVELS)}")
            lines.append(f"| {code(path)} | {' | '.join(code(mark['value']) for mark in levels.values())} |")
        return "\n".join(lines)

    def run(self) -> str:
        properties = self.schema["properties"]
        visible = [item for item in properties.items() if not item[1].get("x-ck-hidden")]
        for name, node in visible:
            if "x-ck-order" not in node:
                raise PageError(f"/{name}: visible, but has no place on the Settings page")
        visible.sort(key=lambda item: item[1]["x-ck-order"])
        hidden = [item for item in properties.items() if item[1].get("x-ck-hidden") and item[0] != "harnesses"]
        self.blocks += [self.sections(visible), self.safety_levels()]
        for name, node in visible + hidden:
            self.setting(f"/{name}", node, self.schema.get("description", ""), False)
        note = self.note("/harnesses")
        if "description" not in note:
            raise PageError(f"/harnesses: add \"description\" to {NOTES.name}")
        self.blocks.append(f"### `/harnesses`\n\n**{properties['harnesses']['title']}.** {prose(note['description'])}")
        self.overrides(properties["harnesses"])
        if unused := sorted(self.notes.keys() - self.used):
            raise PageError(f"{NOTES.name}: no setting uses {', '.join(unused)}")
        text = "\n\n".join(self.blocks) + "\n"
        check_text(text)
        return text


def check_text(text: str) -> None:
    """Refuse words and markup that a reader of the page would trip over."""
    headings = re.findall(r"^### (.*)$", text, re.MULTILINE)
    if repeated := sorted({heading for heading in headings if headings.count(heading) > 1}):
        raise PageError(f"repeated headings: {', '.join(repeated)}")
    for line in text.splitlines():
        outside = re.sub(r"`[^`]*`", "", line)
        if re.search(r"[<{]", outside):
            raise PageError(f"put angle brackets and braces in a code span: {line}")
        if match := FORBIDDEN.search(outside):
            raise PageError(f"{match.group()!r} means nothing to a reader: {line}")


def splice(page: str, settings: str) -> str:
    if page.count(BEGIN) != 1 or page.count(END) != 1 or page.index(BEGIN) > page.index(END):
        raise PageError(f"{PAGE.name} needs exactly one {BEGIN} before one {END}")
    before, rest = page.split(BEGIN)
    return f"{before}{BEGIN}\n\n{settings}\n{END}{rest.split(END)[1]}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="change nothing; fail if the page is out of date")
    args = parser.parse_args()
    try:
        settings = Generator(
            json.loads(SCHEMA.read_text(encoding="utf-8")),
            json.loads(NOTES.read_text(encoding="utf-8")),
        ).run()
        page = PAGE.read_text(encoding="utf-8")
        wanted = splice(page, settings)
    except (OSError, ValueError) as error:
        print(f"module page: {error}", file=sys.stderr)
        return 1
    count = settings.count("\n### ")
    if wanted == page:
        print(f"Module page is current: {count} settings")
        return 0
    if args.check:
        print("module page: the Settings part is out of date; run python3 scripts/generate-module-page.py", file=sys.stderr)
        return 1
    PAGE.write_text(wanted, encoding="utf-8")
    print(f"Wrote {count} settings to {PAGE.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
