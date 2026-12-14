#!/usr/bin/env python3
"""Hold the first TS diagnostics reply until inspect has retried."""

import json
from pathlib import Path
import sys
import time


def receive():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line == b"\r\n":
            return json.loads(sys.stdin.buffer.read(int(headers[b"content-length"])))
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()


def respond(request, result):
    payload = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(payload)}\r\n\r\n".encode() + payload)
    sys.stdout.buffer.flush()


# Recovery must use this process, not a freshly started server.
Path(".ts-server-started").touch(exist_ok=False)
release = Path(".release-ts-response")
while (request := receive()) is not None:
    method = request.get("method")
    if method == "initialize":
        respond(request, {"capabilities": {"textDocumentSync": 1}})
    elif method == "workspace/executeCommand":
        deadline = time.monotonic() + 30
        while not release.exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("test never released the TypeScript response")
            time.sleep(0.01)
        assert request["params"]["command"] == "typescript.tsserverRequest"
        command = request["params"]["arguments"][0]
        diagnostics = []
        if command == "semanticDiagnosticsSync":
            diagnostics.append({
                "startLocation": {"line": 1, "offset": 1},
                "endLocation": {"line": 1, "offset": 7},
                "message": "gated TypeScript error",
                "category": "error",
                "code": 2322,
            })
        respond(request, {"type": "response", "command": command, "success": True, "body": diagnostics})
    elif method == "shutdown":
        respond(request, None)
    elif method == "exit":
        break
