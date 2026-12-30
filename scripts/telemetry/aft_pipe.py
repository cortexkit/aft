"""Build identity for measurements that use the test-only stdin program."""

import os
from pathlib import Path
import subprocess


def features(*extra):
    native = ("built-in-windows-launcher",) if os.name == "nt" else ()
    return ("wasm-grammars", *native, "stdin-loop", *extra)


def binary_path(repo, profile="release", target=None):
    target = Path(target or os.environ.get("CARGO_TARGET_DIR") or "target")
    name = "aft-pipe.exe" if os.name == "nt" else "aft-pipe"
    return repo / target / profile / name


def build_command(profile="release", extra=()):
    return ["cargo", "build", "--profile", profile, "-p", "agent-file-tools",
            "--bin", "aft-pipe", "--features", ",".join(features(*extra))]


def require_binary(path, profile="release", extra=()):
    path = Path(path).expanduser().absolute()
    if not path.is_file() or not os.access(path, os.X_OK):
        raise RuntimeError(f"aft-pipe measurement binary is not executable: {path}. "
                           f"Build it with: {' '.join(build_command(profile, extra))}. "
                           "Pass an explicit binary to measure an older revision's aft.")
    return path


def ensure_binary(repo, override=None, profile="release", extra=()):
    if override:
        return require_binary(override, profile, extra)
    path = binary_path(repo, profile)
    subprocess.run(build_command(profile, extra), cwd=repo, check=True)
    return require_binary(path, profile, extra)


def identity(binary, profile, enabled_features):
    return {"program": Path(binary).name, "profile": profile or "unknown",
            "features": list(enabled_features) if enabled_features is not None else None,
            "published_artifact_evidence": False}
