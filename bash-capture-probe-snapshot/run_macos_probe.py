import os
import subprocess
import sys
import time
from pathlib import Path


def run(argv, *, timeout=60, **kwargs):
    print(f"Starting {' '.join(argv)} (limit {timeout}s)", flush=True)
    try:
        return subprocess.run(argv, timeout=timeout, **kwargs)
    except subprocess.TimeoutExpired:
        sys.exit(f"Timed out: {' '.join(argv)}")


def repeatedly_test(label):
    command = ["cargo", "test", "-p", "aft-shell", "--lib", "--"]
    test = "bash_background::process::tests::file_pipeline_capture_preserves_shell_pipeline_semantics"
    rounds = 200
    passed = 0
    for iteration in range(1, rounds + 1):
        argv = [*command, test, "--exact"]
        if iteration == 1:
            print(f"{label}: starting {' '.join(argv)} (first iteration limit 1800s)", flush=True)
        started = time.monotonic()
        with subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as cargo:
            while True:
                try:
                    stdout, stderr = cargo.communicate(timeout=45)
                    break
                except subprocess.TimeoutExpired:
                    elapsed = round(time.monotonic() - started)
                    if elapsed >= (1800 if iteration == 1 else 120):
                        cargo.kill()
                        sys.exit(f"{label} cargo iteration {iteration}/{rounds} timed out after {elapsed}s")
                    print(f"{label} cargo iteration {iteration}/{rounds} active after {elapsed}s", flush=True)
        if cargo.returncode == 0 and b"1 passed; 0 failed" in stdout:
            passed += 1
        elif b"1 failed" not in stdout:
            sys.exit(f"{label} cargo iteration {iteration}/{rounds} build or filter failed:\n"
                     f"{stderr.decode(errors='replace')}{stdout.decode(errors='replace')}")
        if iteration == 1 or (cargo.returncode and iteration - passed <= 3):
            print(f"{label} cargo iteration {iteration}: {stderr.decode(errors='replace')}"
                  f"{stdout.decode(errors='replace')}", flush=True)
        if iteration % 20 == 0:
            print(f"{label} cargo default threads {iteration}/{rounds}: {passed} passed {iteration - passed} failed", flush=True)
    print(f"{label} cargo default threads total: {passed}/{rounds} passed; {rounds - passed} failed", flush=True)
    result = run([*command, "bash_background", "--test-threads=16"], timeout=300)
    print(f"{label} cargo parallel (16 threads) exit={result.returncode}", flush=True)


root = Path(__file__).resolve().parent
scratch = Path("target/scratch/bash-capture-probe").resolve()
scratch.mkdir(parents=True, exist_ok=True)
env_names = sorted(name for name in os.environ if "BASH" in name or "ENV" in name)
print(f"Runner BASH/ENV variable names: {env_names}", flush=True)
run(["sw_vers"], check=True)
run(["/bin/bash", "--version"], check=True)
run(["ls", "-l", "/bin/sh", "/bin/bash"], check=True)
run(["file", "/bin/sh", "/bin/bash"], check=True)
run(["rustc", "--version"], check=True)

def stress(label):
    run([sys.executable, str(root / "wrapper_probe.py"), label, str(scratch), "2000"],
        timeout=1200, check=True)
    repeatedly_test(label)


stress("current")
reversal_patch = str(root / "baseline-to-head.patch")
run(["git", "apply", "--reverse", reversal_patch], check=True)
try:
    stress("baseline-3650a74af8")
finally:
    run(["git", "apply", reversal_patch], check=True)
run([sys.executable, "scripts/check-file-sizes.py"], check=True)
