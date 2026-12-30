#!/usr/bin/env python3
"""Compare one platform's Rust test inventories.

Each JSON input has found, ran and skipped lists of test identities. Use names
qualified by crate and target. Include ignored tests in found, and tests that
report SKIP in skipped, even if the harness also reports them as passing.
An optional output map from test identity to captured stdout/stderr can also
record an in-test skip: a line starting with SKIP overrides a passing result.
"""

import argparse
import json
from pathlib import Path
import re


SKIP_LINE = re.compile(r"^\s*SKIP\b", re.MULTILINE)


def inventory(data: dict) -> dict[str, str]:
    keys = {"found", "ran", "skipped"}
    if not isinstance(data, dict) or set(data) - {"output"} != keys:
        raise ValueError("inventory must contain found, ran and skipped lists (and optional output)")
    names = {}
    for key in keys:
        entries = data[key]
        if not isinstance(entries, list) or not all(isinstance(name, str) and name.strip() for name in entries):
            raise ValueError(f"{key} must be a list of non-empty test names")
        names[key] = set(entries)
    if not names["found"]:
        raise ValueError("inventory found no tests")

    output = data.get("output", {})
    if not isinstance(output, dict) or not all(isinstance(text, str) for text in output.values()):
        raise ValueError("output must map test names to their captured output")
    unknown = (names["ran"] | names["skipped"] | output.keys()) - names["found"]
    if unknown:
        raise ValueError(f"results for tests not found: {', '.join(sorted(unknown))}")
    names["skipped"].update(name for name, text in output.items() if SKIP_LINE.search(text))

    results = dict.fromkeys(names["found"], "not_run")
    results.update(dict.fromkeys(names["ran"], "ran"))
    results.update(dict.fromkeys(names["skipped"], "skipped"))
    return results


def compare(before: dict, after: dict, moved: dict) -> dict:
    old, new = inventory(before), inventory(after)
    if not isinstance(moved, dict) or any(
        source not in old or not isinstance(dest, str) or dest not in new or source == dest
        for source, dest in moved.items()
    ):
        raise ValueError("name map must map old names to different names in the new inventory")
    destinations = {source: moved.get(source, source) for source in old}
    if len(set(destinations.values())) != len(destinations):
        raise ValueError("name map must not pair multiple old tests with the same new test")

    return {
        "missing": sorted(source for source, dest in destinations.items() if dest not in new),
        "added": sorted(new.keys() - destinations.values()),
        "moved": dict(sorted(moved.items())),
        "previously_skipped": sorted(name for name, result in old.items() if result == "skipped"),
        "not_run": sorted(name for name, result in new.items() if result == "not_run"),
        "transitions": [
            {"before": source, "after": dest, "from": old[source], "to": new[dest]}
            for source, dest in sorted(destinations.items())
            if dest in new and old[source] != new[dest]
        ],
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Compare one platform's Rust test inventories.")
    parser.add_argument("before", type=Path, help="base inventory JSON")
    parser.add_argument("after", type=Path, help="candidate inventory JSON from the same platform")
    parser.add_argument("--moves", type=Path, help="JSON object mapping old test names to new names")
    args = parser.parse_args()
    try:
        before, after = (json.loads(path.read_text(encoding="utf-8")) for path in (args.before, args.after))
        moved = json.loads(args.moves.read_text(encoding="utf-8")) if args.moves else {}
        report = compare(before, after, moved)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
