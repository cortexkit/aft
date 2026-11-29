#!/usr/bin/env python3
"""Reject tracked .gitattributes rules that no longer match a tracked file."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from typing import NamedTuple


ROOT = Path(__file__).resolve().parents[1]
PATTERN = re.compile(rb'("(?:[^"\\]|\\.)*"|[^"\s][^\s]*)(?=\s|$)')


class Rule(NamedTuple):
    source: Path
    line: int
    pattern: bytes


def git(repo, *args, input=None, env=None):
    return subprocess.run(
        ["git", "-C", str(repo), *args], input=input, env=env, check=True,
        stdout=subprocess.PIPE,
    ).stdout


def clean_git_env():
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    return dict(env, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_ATTR_NOSYSTEM="1")


def rules_in(repo, source):
    for number, raw in enumerate((repo / source).read_bytes().removeprefix(b"\xef\xbb\xbf").splitlines(), 1):
        line = raw.lstrip()
        if not line or line.startswith(b"#"):
            continue
        match = PATTERN.match(line)
        if not match:
            raise ValueError(f"{source}:{number}: cannot read .gitattributes pattern")
        pattern = match[1]
        if not pattern.removeprefix(b'"').startswith(b"[attr]"):
            yield Rule(source, number, pattern)


def unmatched_rules(repo, scratch):
    inventory = git(repo, "ls-files", "-z", "--cached")
    sources = [Path(os.fsdecode(name)) for name in inventory.split(b"\0") if name]
    rules = {}
    env = clean_git_env()
    with tempfile.TemporaryDirectory(prefix="aft-attributes-", dir=scratch) as temporary:
        probe = Path(temporary)
        git(probe, "init", "--quiet", "--template=", env=env)
        for source in dict.fromkeys(sources):
            if source.name != ".gitattributes":
                continue
            if (repo / source).is_symlink():
                raise ValueError(f"{source}: .gitattributes must not be a symlink")
            destination = probe / source
            destination.parent.mkdir(parents=True, exist_ok=True)
            lines = []
            for rule in rules_in(repo, source):
                # A distinct marker per row keeps overlapping or overridden
                # patterns observable without interpreting Git's glob syntax.
                marker = f"aft-attribute-rule-{len(rules)}".encode()
                rules[marker] = rule
                lines.append(rule.pattern + b" " + marker + b"\n")
            destination.write_bytes(b"".join(lines))
        result = git(probe, "-c", f"core.attributesFile={os.devnull}",
                     "check-attr", "--all", "--stdin", "-z", input=inventory, env=env)
    matched = set(result.split(b"\0")[1::3])
    return len(rules), [rule for marker, rule in rules.items() if marker not in matched]


class AttributeTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(dir=scratch_dir())
        self.addCleanup(self.temporary.cleanup)
        self.repo = Path(self.temporary.name)
        git(self.repo, "init", "--quiet", "--template=", env=clean_git_env())

    def write(self, path, data, tracked=True):
        destination = self.repo / path
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_bytes(data)
        if tracked:
            git(self.repo, "add", "--", path, env=clean_git_env())

    def test_moved_rule_does_not_match_an_untracked_file(self):
        self.write(".gitattributes", b"old/**/*.json -text\nnew/**/*.json -text\n")
        self.write("old/sub/vector.json", b"{}\n", tracked=False)
        self.write("new/sub/vector.json", b"{}\n")
        self.assertEqual(unmatched_rules(self.repo, self.repo), (
            2, [Rule(Path(".gitattributes"), 1, b"old/**/*.json")],
        ))

    def test_git_matches_overlapping_and_nested_rules_independently(self):
        self.write(".gitattributes", b'# root\n[attr]opaque -text\n*.json opaque\n"/folder/space name.json" text eol=lf\n')
        self.write("folder/.gitattributes", b"/one/*.json -text\n*.json binary\nsibling/*.json -text\n")
        self.write("folder/space name.json", b"{}\n")
        self.write("folder/one/file.json", b"{}\n")
        self.write("sibling/file.json", b"{}\n")
        self.assertEqual(unmatched_rules(self.repo, self.repo), (
            5, [Rule(Path("folder/.gitattributes"), 3, b"sibling/*.json")],
        ))


def scratch_dir():
    directory = ROOT / "target" / "scratch"
    directory.mkdir(parents=True, exist_ok=True)
    return directory


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    if parser.parse_args().self_test:
        unittest.main(argv=[sys.argv[0]], verbosity=2)
    try:
        count, unmatched = unmatched_rules(ROOT, scratch_dir())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
    for source, number, pattern in unmatched:
        print(f"{source}:{number}: .gitattributes pattern matches no tracked file: {os.fsdecode(pattern)}", file=sys.stderr)
    if unmatched:
        return 1
    print(f"Attribute paths: {count} patterns match tracked files")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
