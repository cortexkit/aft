"""Relay the JSON payloads from AFT's test connection to the real CPU engine."""

from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import queue
import socketserver
import subprocess
import sys
import threading
import time


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        request = json.loads(self.rfile.readline())
        engine = self.server.engines.get()
        try:
            answer = engine.ask(request["method"], request["params"])
        except Exception:
            answer = {"error": {"code": "unavailable", "message": "engine fixture unavailable"}}
        finally:
            self.server.engines.put(engine)
        self.wfile.write(json.dumps(answer).encode() + b"\n")


@contextmanager
def local_bridge(program, scratch, engines):
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler) as server:
        server.daemon_threads = True
        server.engines = engines
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        connection = scratch / "connection.json"
        connection.unlink(missing_ok=True)
        port = server.server_address[1]
        with subprocess.Popen([program, connection, f"127.0.0.1:{port}"]) as process:
            try:
                deadline = time.monotonic() + 10
                while not connection.is_file():
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError("AFT's document measurement bridge did not start")
                    time.sleep(0.05)
                yield Path(connection)
            finally:
                process.terminate()
                process.wait(timeout=10)
                server.shutdown()
                thread.join()


@contextmanager
def bridge(program, host_dir, scratch, workers):
    sys.path.insert(0, str(host_dir))
    from engine import BEKKO, Engine

    with ExitStack() as stack:
        engines = queue.Queue()
        for i in range(workers):
            host = stack.enter_context(Engine(str(host_dir / "ckdev-synapse-certify"),
                                              str(host_dir / "assets"), str(scratch / f"engine-{i}")))
            host.download(BEKKO)
            engines.put(host)
        yield stack.enter_context(local_bridge(program, scratch, engines))
