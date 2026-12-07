import os
import stat
import sys
import tempfile
from collections import Counter
from pathlib import Path


def probe(path, source_fd, expected, rounds, start_read, report):
    os.dup2(source_fd, 19, inheritable=False)
    original = os.fstat(19)
    assert stat.S_IFMT(original.st_mode) == expected
    counts = Counter()
    examples = []
    assert os.read(start_read, 1) == b"s"
    for _ in range(rounds):
        try:
            found = os.stat(path)
        except OSError as error:
            counts[f"errno={error.errno}"] += 1
            continue
        file_type = stat.S_IFMT(found.st_mode)
        counts[oct(file_type)] += 1
        if file_type != expected and len(examples) < 3:
            examples.append((oct(found.st_mode), found.st_ino, found.st_size))
    final = os.fstat(19)
    assert (final.st_mode, final.st_ino, final.st_size) == (original.st_mode, original.st_ino, original.st_size)
    message = (f"expected type={oct(expected)}, st_ino={original.st_ino}, st_size={original.st_size} "
               f"observed={dict(counts)}, wrong-type examples (mode,ino,size)={examples}\n")
    os.write(report, message.encode())


scratch = Path("target/scratch/bash-capture-probe").resolve()
scratch.mkdir(parents=True, exist_ok=True)
rounds = int(sys.argv[1])
path = "/dev/fd/19"
with tempfile.TemporaryFile(dir=scratch) as file:
    file.write(b"test\n")
    file.flush()
    data_read, data_write = os.pipe()
    for population in [[("regular", file.fileno(), stat.S_IFREG)],
                       [("regular", file.fileno(), stat.S_IFREG), ("pipe", data_read, stat.S_IFIFO)]]:
        print(f"FD 19 pathname-vs-fstat probe: {[case[0] for case in population]}, {rounds} iterations per child", flush=True)
        start_read, start_write = os.pipe()
        report_read, report_write = os.pipe()
        pids = []
        for _, source_fd, expected in population:
            pid = os.fork()
            if pid == 0:
                try:
                    probe(path, source_fd, expected, rounds, start_read, report_write)
                except Exception as error:
                    print(repr(error), file=sys.stderr, flush=True)
                    os._exit(1)
                os._exit(0)
            pids.append(pid)
        os.close(start_read)
        os.close(report_write)
        os.write(start_write, b"s" * len(pids))
        os.close(start_write)
        outcomes = [os.waitpid(pid, 0) for pid in pids]
        with os.fdopen(report_read, "rb") as report:
            print(report.read().decode(), end="", flush=True)
        assert all(status == 0 for _, status in outcomes)
    os.close(data_read)
    os.close(data_write)
