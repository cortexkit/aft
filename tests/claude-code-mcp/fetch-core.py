"""Install the Linux x64 service and project resolver from the public index."""

import hashlib
import io
import json
import subprocess
import sys
from pathlib import Path
from zipfile import ZipFile


INDEX = "https://cortexkit.io/releases/v1/index.json"
MIN_CORE = (0, 25, 66)


def download(url):
    return subprocess.check_output([
        "curl", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
        "--proto-redir", "=https", "--connect-timeout", "15", "--max-time", "120", url,
    ])


def verify(data, expected, label):
    if hashlib.sha256(data).hexdigest() != expected:
        raise SystemExit(f"SHA-256 mismatch: {label}")


def install(directory):
    components = json.loads(download(INDEX))["components"]
    core_version = components["core"]["version"]
    if tuple(map(int, core_version.split("-", 1)[0].split("."))) < MIN_CORE:
        raise SystemExit(f"CortexKit core {core_version} is too old: tool tag filtering needs 0.25.66 or newer")
    directory.mkdir()
    for component, names in {"core": ("ck", "ck-subc", "ck-subc-mcp"),
                             "entorhinal": ("ck-entorhinal",)}.items():
        release = components[component]
        assets = release["assets"]["linux-x64"]
        for name in names:
            asset = assets[name]
            archive = download(asset["url"])
            verify(archive, asset["sha256"], name + " archive")
            with ZipFile(io.BytesIO(archive)) as package:
                binary, = [item for item in package.namelist() if item.rsplit("/", 1)[-1] == name]
                executable = package.read(binary)
            verify(executable, asset["executable_sha256"], name + " executable")
            path = directory / name
            path.write_bytes(executable)
            path.chmod(0o700)
        print(f"CortexKit {component} {release['version']} (archive and executable hashes verified)")


if __name__ == "__main__":
    install(Path(sys.argv[1]))
