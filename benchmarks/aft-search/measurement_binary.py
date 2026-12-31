"""Select the stdin executable for search benchmarks."""

import json
import os
import subprocess
import sys
from pathlib import Path

from search_quality_lib import InputFault

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/telemetry"))
import aft_pipe  # pyright: ignore[reportMissingImports]  # noqa: E402


DEFAULT_BINARY = os.environ.get("AFT_BINARY_PATH") or str(aft_pipe.binary_path(ROOT))


def ensure_binary(binary: Path) -> None:
    local_default = not os.environ.get("AFT_BINARY_PATH") and binary == aft_pipe.binary_path(ROOT).resolve()
    try:
        if local_default and not binary.is_file():
            aft_pipe.ensure_binary(ROOT)
        else:
            aft_pipe.require_binary(binary)
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        raise InputFault(str(error)) from error
    identity = aft_pipe.identity(binary, "release" if local_default else None,
                                 aft_pipe.features() if local_default else None)
    print(f"measurement_binary:{json.dumps(identity, sort_keys=True)}", flush=True)
