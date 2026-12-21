#!/usr/bin/env python3
"""Reject Visual C++ Redistributable imports in shipped Windows executables."""

import argparse
from pathlib import Path
import re
import subprocess
import sys


DLL_NAME = re.compile(r"^[ \t]*Name:[ \t]+([^\r\n]+?\.dll)[ \t]*$", re.IGNORECASE | re.MULTILINE)


# Visual C++ runtime DLLs that a clean Windows install doesn't carry. The
# Universal CRT (ucrtbase.dll, api-ms-win-crt-*) ships with Windows 10+;
# its debug build (ucrtbased.dll) does not, and neither do the debug ("d")
# builds of the VC++ runtime.
VC_RUNTIME = re.compile(
    r"^(vcruntime\d+(_\d+)?d?|msvcp\d+d?(_\w+?)?d?|msvcr\d+d?|concrt\d+d?|vcomp\d+d?|vccorlib\d+d?|ucrtbased)\.dll$",
    re.IGNORECASE,
)


def is_vc_runtime(name: str) -> bool:
    return bool(VC_RUNTIME.match(name))


def check(binary: Path, readobj: Path) -> bool:
    try:
        imports = subprocess.check_output([readobj, "--coff-imports", binary], text=True)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"{binary}: cannot inspect DLL imports: {error}", file=sys.stderr)
        return False

    dlls = sorted(set(DLL_NAME.findall(imports)), key=str.lower)
    if not dlls:
        print(f"{binary}: no DLL imports found; expected a Windows executable", file=sys.stderr)
        return False

    # llvm-readobj reports names from both the ordinary and delay-load tables.
    print(f"{binary}: DLL imports: {', '.join(dlls)}", flush=True)
    offenders = [name for name in dlls if is_vc_runtime(name)]
    if offenders:
        print(f"{binary}: imports the Visual C++ Redistributable: {', '.join(offenders)}", file=sys.stderr)
        return False
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="+")
    args = parser.parse_args()
    try:
        libdir = subprocess.check_output(["rustc", "--print", "target-libdir"], text=True).strip()
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"cannot locate Rust's llvm-tools component: {error}", file=sys.stderr)
        return 1
    tool = "llvm-readobj.exe" if sys.platform == "win32" else "llvm-readobj"
    readobj = Path(libdir).parent / "bin" / tool
    results = [check(binary, readobj) for binary in args.binary]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
