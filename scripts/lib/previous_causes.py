#!/usr/bin/env python3
"""Read the AFT cause catalog from the last public release in this history."""

import argparse
from http.client import HTTPException
from pathlib import Path
import subprocess
import sys

from previous_public_release import list_releases, previous_release

ASSET = "causes-aft.json"
EMPTY_LIST = b'{"schema":"cortexkit.causes/v1","owner":"aft","causes":[]}\n'


def git(*args: str) -> bytes:
    return subprocess.check_output(["git", *args])


def previous_tag(releases: list, refs: dict[bytes, bytes], ancestors: set[bytes]) -> str:
    remaining = list(releases)
    while True:
        # A development checkout can still name the last published version.
        # Only commit ancestry, not the package version, excludes a public tag.
        release = previous_release(remaining, "")
        tag = release["tag_name"]
        ref = f"refs/tags/{tag}".encode()
        commit = refs.get(ref + b"^{}", refs.get(ref))
        if commit is None:
            raise ValueError(f"public release {tag} has no Git tag")
        if commit in ancestors:
            return tag
        remaining.remove(release)


def catalog_at(tag: str) -> bytes:
    tree = f"refs/tags/{tag}^{{commit}}"
    # A missing path is expected for old tags. An unreadable tag or blob is not.
    if not git("ls-tree", tree, "--", ASSET):
        return EMPTY_LIST
    return git("show", f"{tree}:{ASSET}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    try:
        if git("rev-parse", "--is-shallow-repository").strip() == b"true":
            git("fetch", "--unshallow", "--no-tags", "origin", git("rev-parse", "HEAD").decode().strip())
        refs = {ref: oid for oid, ref in (line.split() for line in git("ls-remote", "--tags", "origin").splitlines())}
        tag = previous_tag(list(list_releases()), refs, set(git("rev-list", "HEAD").splitlines()))
        ref = f"refs/tags/{tag}"
        git("fetch", "--no-tags", "origin", f"{ref}:{ref}")
        git("merge-base", "--is-ancestor", f"{ref}^{{commit}}", "HEAD")
        args.destination.write_bytes(catalog_at(tag))
        print(f"Read the cause catalog for public release {tag}")
        return 0
    except (OSError, HTTPException, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"cause compatibility: couldn't look: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
