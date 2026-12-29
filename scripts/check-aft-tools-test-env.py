#!/usr/bin/env python3
"""Keep storage and checkout environment overrides out of the aft-tools test process."""

import re
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / "crates/aft-tools/src"
KEY = (
    r"(?:AFT_STORAGE_DIR|AFT_CACHE_DIR|ORT_DYLIB_PATH|FASTEMBED_CACHE_DIR|"
    r"HOME|USERPROFILE|APPDATA|LOCALAPPDATA|XDG_[A-Z_]+|TMPDIR|TEMP|TMP|PATH)"
)
MUTATION = re.compile(
    r"\b(?:set_var|remove_var|\w*Env\w*::(?:set|remove))\s*\(\s*"
    rf'(?:"{KEY}"|(?:\w+::)*ORT_DYLIB_PATH_ENV\b)'
    r"|\bwithout_storage_override\s*\("
)


def main() -> int:
    violations = []
    checked = 0
    for path in sorted(TOOLS.rglob("*.rs")):
        source = path.read_text(encoding="utf-8")
        checked += 1
        for match in MUTATION.finditer(source):
            if (
                path == TOOLS / "cli/warmup.rs"
                and '"FASTEMBED_CACHE_DIR"' in match.group()
                and match.start() < source.index("#[cfg(test)]\nmod tests")
            ):
                # The CLI exports its cache before starting workers. Tests
                # that run the CLI startup do so in their own test process.
                continue
            if (
                path == TOOLS / "cli/sandbox_launch/guarded_search.rs"
                and match.group() == 'set_var("PATH"'
            ):
                # The guarded search sets it right before this process becomes
                # the search program, so no other code runs with it. Its tests
                # start it as a process of its own.
                continue
            line = source.count("\n", 0, match.start()) + 1
            violations.append(f"{path.relative_to(ROOT)}:{line}: {match.group().split()[0]}")
    if violations:
        print("Use config or Command::env/env_remove for storage-related test overrides:")
        print("\n".join(violations))
        return 1
    print(f"aft-tools test environment check passed ({checked} Rust files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
