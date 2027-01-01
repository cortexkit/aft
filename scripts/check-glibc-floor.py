#!/usr/bin/env python3
"""Check the versioned glibc imports of Linux aft binaries."""

import argparse
from pathlib import Path
import re
import subprocess
import sys


# Both GNU release targets use the cross 0.2.5 build images.
FLOOR = (2, 23)
FLOOR_TEXT = ".".join(map(str, FLOOR))

# The native Tests build links against a newer sysroot than the release build.
# Match by binding as well as by symbol and version, so a new strong
# reference cannot hide behind an existing weak reference from Rust std.
# The release audit never uses these exceptions.
NATIVE_CI_IMPORTS = {
    "GLOBAL": {
        # C headers, startup objects, and math functions on the newer sysroot.
        "__isoc23_sscanf@GLIBC_2.38",
        "__isoc23_strtol@GLIBC_2.38",
        "__libc_start_main@GLIBC_2.34",
        "exp@GLIBC_2.29",
        "expf@GLIBC_2.27",
        "fcntl64@GLIBC_2.28",
        "fstat@GLIBC_2.33",
        "fstat64@GLIBC_2.33",
        "fstatat@GLIBC_2.33",
        "fstatat64@GLIBC_2.33",
        "hypot@GLIBC_2.35",
        "hypotf@GLIBC_2.35",
        "log@GLIBC_2.29",
        "log2@GLIBC_2.29",
        "logf@GLIBC_2.27",
        "lstat64@GLIBC_2.33",
        "pow@GLIBC_2.29",
        "powf@GLIBC_2.27",
        "stat@GLIBC_2.33",
        "stat64@GLIBC_2.33",
        # Libdl, libutil and libpthread functions with newer default versions.
        "dladdr@GLIBC_2.34",
        "dlclose@GLIBC_2.34",
        "dlerror@GLIBC_2.34",
        "dlopen@GLIBC_2.34",
        "dlsym@GLIBC_2.34",
        "openpty@GLIBC_2.34",
        "pthread_attr_getguardsize@GLIBC_2.34",
        "pthread_attr_getstack@GLIBC_2.34",
        "pthread_attr_setstacksize@GLIBC_2.34",
        "pthread_create@GLIBC_2.34",
        "pthread_detach@GLIBC_2.34",
        "pthread_getattr_np@GLIBC_2.32",
        "pthread_getname_np@GLIBC_2.34",
        "pthread_getspecific@GLIBC_2.34",
        "pthread_join@GLIBC_2.34",
        "pthread_key_create@GLIBC_2.34",
        "pthread_key_delete@GLIBC_2.34",
        "pthread_mutex_trylock@GLIBC_2.34",
        "pthread_mutexattr_destroy@GLIBC_2.34",
        "pthread_mutexattr_init@GLIBC_2.34",
        "pthread_mutexattr_settype@GLIBC_2.34",
        "pthread_once@GLIBC_2.34",
        "pthread_rwlock_destroy@GLIBC_2.34",
        "pthread_rwlock_init@GLIBC_2.34",
        "pthread_rwlock_rdlock@GLIBC_2.34",
        "pthread_rwlock_unlock@GLIBC_2.34",
        "pthread_rwlock_wrlock@GLIBC_2.34",
        "pthread_setname_np@GLIBC_2.34",
        "pthread_setspecific@GLIBC_2.34",
        "pthread_sigmask@GLIBC_2.32",
        # The native debug build links this reference from subc-os. Do not
        # exempt it from the audit of the shipped release builds.
        "getrandom@GLIBC_2.25",
    },
    "WEAK": {
        # Rust std probes for newer glibc wrappers and has fallbacks if absent.
        "copy_file_range@GLIBC_2.27",
        "getrandom@GLIBC_2.25",
        "gettid@GLIBC_2.30",
        "pidfd_getpid@GLIBC_2.39",
        "pidfd_spawnp@GLIBC_2.39",
        "posix_spawn_file_actions_addchdir_np@GLIBC_2.29",
        "statx@GLIBC_2.28",
    },
}

GLIBC_VERSION = re.compile(r"[0-9]+(?:\.[0-9]+)+")


def check(binary: Path, *, native_ci: bool) -> bool:
    try:
        symbols = subprocess.check_output(
            ["readelf", "--dyn-syms", "--wide", str(binary)], text=True
        )
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"{binary}: cannot inspect dynamic symbols: {error}", file=sys.stderr)
        return False

    required = set()
    for line in symbols.splitlines():
        # readelf columns: Num Value Size Type Bind Vis Ndx Name
        fields = line.split()
        if len(fields) >= 8 and fields[6] == "UND":
            name, marker, version = fields[7].partition("@GLIBC_")
            if marker:
                required.add((fields[4], name, version))
    if not required:
        print(f"{binary}: no required GLIBC versions found", file=sys.stderr)
        return False

    offenders = set()
    exceptions = 0
    for binding, symbol, version in required:
        if GLIBC_VERSION.fullmatch(version) and tuple(map(int, version.split("."))) <= FLOOR:
            continue
        requirement = f"{symbol}@GLIBC_{version}"
        if native_ci and requirement in NATIVE_CI_IMPORTS.get(binding, ()):
            exceptions += 1
        else:
            offenders.add(requirement)

    if offenders:
        print(f"{binary}: imports above the glibc {FLOOR_TEXT} floor:", file=sys.stderr)
        for requirement in sorted(offenders):
            print(f"  {requirement}", file=sys.stderr)
        print(
            "Use a raw syscall with appropriate fallback for kernel APIs, "
            "or deliberately raise the release floor.",
            file=sys.stderr,
        )
        return False

    versions = sorted(
        {version for _, _, version in required}, key=lambda v: tuple(map(int, v.split(".")))
    )
    result = f"glibc {FLOOR_TEXT} floor passed"
    if native_ci:
        result = f"no unreviewed imports above glibc {FLOOR_TEXT} ({exceptions} native CI imports exempted)"
    print(f"{binary}: required GLIBC versions {', '.join(versions)}; {result}")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--native-ci", action="store_true", help="allow exact imports from the native CI sysroot"
    )
    parser.add_argument("binary", type=Path, nargs="+")
    args = parser.parse_args()
    results = [check(binary, native_ci=args.native_ci) for binary in args.binary]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
