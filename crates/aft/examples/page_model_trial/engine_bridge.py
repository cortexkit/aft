"""Relay JSON lines to the kit host without Engine.ask's retry loop."""

import contextlib
import importlib
import json
import sys
from pathlib import Path


def send(stream, line):
    # The kit may open the host pipes in text or binary mode.
    try:
        stream.write(line)
    except TypeError:
        stream.write(line.encode("utf-8"))
    stream.flush()


def main(kit, scratch):
    sys.path.insert(0, str(Path(kit).resolve()))
    protocol = sys.stdout
    with contextlib.redirect_stdout(sys.stderr):
        pages = importlib.import_module("pages")
        with pages.Engine(scratch) as engine:
            engine.ready()
            send(protocol, '{"ready":true}\n')
            for line in sys.stdin:
                send(engine.host.stdin, line)
                reply = engine.host.stdout.readline()
                if not reply:
                    raise EOFError("kit host closed without a reply")
                # Check that this is a JSON object and save the host reply as
                # received, including application errors.
                if not isinstance(json.loads(reply), dict):
                    raise ValueError("kit host reply is not a JSON object")
                send(protocol, reply.decode("utf-8") if isinstance(reply, bytes) else reply)


if __name__ == "__main__":
    main(*sys.argv[1:])
