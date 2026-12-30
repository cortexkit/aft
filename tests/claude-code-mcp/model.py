"""Loopback-only Anthropic Messages stand-in for the real Claude Code executable."""

import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from scenario import Scenario


def model_message(model, block):
    is_tool = block["type"] == "tool_use"
    # Claude Code merges replies that have the same message ID.
    return {
        "id": f"msg_cortexkit_{block['id']}" if is_tool else "msg_cortexkit_done",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [block],
        "stop_reason": "tool_use" if is_tool else "end_turn",
        "stop_sequence": None,
        "usage": {"input_tokens": 30, "output_tokens": 20},
    }


def stream_events(message):
    block = message["content"][0]
    if block["type"] == "tool_use":
        start = {**block, "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
    else:
        start = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": block["text"]}
    yield "message_start", {"message": {**message, "content": [], "stop_reason": None}}
    yield "content_block_start", {"index": 0, "content_block": start}
    yield "content_block_delta", {"index": 0, "delta": delta}
    yield "content_block_stop", {"index": 0}
    yield "message_delta", {
        "delta": {"stop_reason": message["stop_reason"], "stop_sequence": None},
        "usage": {"output_tokens": message["usage"]["output_tokens"]},
    }
    yield "message_stop", {}


class ModelHandler(BaseHTTPRequestHandler):
    def respond(self, status, content_type, payload):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def respond_json(self, status, body):
        self.respond(status, "application/json", json.dumps(body).encode())

    def do_POST(self):
        try:
            if not isinstance(self.server, ModelServer):
                raise ValueError("missing smoke-test server state")
            target = urlsplit(self.path)
            if target.netloc or target.scheme:
                raise ValueError(f"external request refused: {self.path}")
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            with self.server.requests.open("a", encoding="utf-8") as log:
                print(json.dumps({"path": self.path, "body": request}), file=log)
            path = target.path
            if path == "/v1/messages/count_tokens":
                self.respond_json(200, {"input_tokens": 100})
                return
            if path != "/v1/messages":
                raise ValueError(f"unexpected Anthropic endpoint: {self.path}")
            if self.headers.get("x-api-key") != "not-a-real-api-key":
                raise ValueError("Claude Code did not use the test API key")
            block = self.server.scenario.reply(request)
        except (ValueError, KeyError) as error:
            print(f"FAIL model exchange: {error}", file=sys.stderr, flush=True)
            self.respond_json(400, {"type": "error", "error": {
                "type": "invalid_request_error", "message": str(error),
            }})
            return

        message = model_message(request["model"], block)
        if request.get("stream"):
            payload = "".join(
                f"event: {event}\ndata: {json.dumps({'type': event, **data})}\n\n"
                for event, data in stream_events(message)
            ).encode()
            self.respond(200, "text/event-stream", payload)
        else:
            self.respond_json(200, message)


class ModelServer(HTTPServer):
    def __init__(self, run_dir):
        super().__init__(("127.0.0.1", 0), ModelHandler)
        self.requests = run_dir / "model-requests.jsonl"
        self.scenario = Scenario(run_dir)


if __name__ == "__main__":
    run_dir = Path(sys.argv[1])
    with ModelServer(run_dir) as server:
        (run_dir / "model-url").write_text(f"http://127.0.0.1:{server.server_port}\n")
        server.serve_forever()
