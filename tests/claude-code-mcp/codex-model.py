"""Loopback Responses endpoint for an account-free Codex MCP smoke test."""

import json
import sys
from http.server import HTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from model import ModelHandler
from scenario import TOOLS, require


CALL_ID = "call_cortexkit_search"
DONE = "CortexKit MCP smoke test complete: codex"


def catalog(request):
    offered = {}
    native = set()
    for tool in request["tools"]:
        name = tool.get("name", "")
        if tool["type"] == "namespace" and name == "mcp__ck":
            offered.update({fn["name"]: {"namespace": name, "name": fn["name"]}
                            for fn in tool["tools"] if fn["name"].startswith("aft_")})
        elif name.startswith("mcp__ck__aft_"):
            offered[name.removeprefix("mcp__ck__")] = {"name": name}
        else:
            native.add(name)
    expected = {f"aft_{tool}" for tool in TOOLS}
    require(offered.keys() == expected,
            f"Codex advertised {sorted(offered)}; expected {sorted(expected)}")
    require("exec_command" in native, f"missing Codex's built-in exec_command: {sorted(native)}")
    return offered["aft_search"]


def reply(request):
    outputs = [item for item in request["input"]
               if item["type"] == "function_call_output" and item["call_id"] == CALL_ID]
    if outputs:
        require(len(outputs) == 1 and "cerulean-quartz-beacon" in json.dumps(outputs[0]),
                f"Codex did not return the fixture source line: {outputs!r}")
        return {"type": "message", "role": "assistant", "id": "msg_cortexkit",
                "content": [{"type": "output_text", "text": DONE}]}
    search = catalog(request)
    return {"type": "function_call", "id": "fc_cortexkit", "call_id": CALL_ID,
            **search, "arguments": json.dumps({"pattern": "cerulean-quartz"})}


class ResponsesHandler(ModelHandler):
    def do_POST(self):
        try:
            require(urlsplit(self.path).path == self.path == "/v1/responses",
                    f"unexpected Responses endpoint: {self.path}")
            require(self.headers.get("Authorization") == "Bearer not-a-real-api-key",
                    "Codex did not use the test API key")
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            item = reply(request)
        except (ValueError, KeyError) as error:
            print(f"FAIL Codex model exchange: {error}", file=sys.stderr, flush=True)
            self.respond_json(400, {"error": {"message": str(error)}})
            return

        response_id = "resp_cortexkit_" + item["id"]
        events = [
            {"type": "response.created", "response": {"id": response_id}},
            {"type": "response.output_item.done", "item": item},
            {"type": "response.completed", "response": {"id": response_id, "output": [item]}},
        ]
        payload = "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n"
                          for event in events).encode()
        self.respond(200, "text/event-stream", payload)


if __name__ == "__main__":
    run_dir = Path(sys.argv[1])
    with HTTPServer(("127.0.0.1", 0), ResponsesHandler) as server:
        (run_dir / "codex-model-url").write_text(f"http://127.0.0.1:{server.server_port}\n")
        server.serve_forever()
