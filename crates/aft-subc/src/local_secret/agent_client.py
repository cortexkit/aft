"""Asks AFT's SSH agent from inside a call, as programs that aren't ssh do.

`other` asks as itself. `exec` connects, leaves the connections to a child, and
becomes ssh, so that the agent sees ssh at the other end of what the child sends.
"""

import os
import socket
import struct
import sys
import time


def text(value):
    return struct.pack(">I", len(value)) + value


def ask(connection, packet):
    """The kind of the answer, or `closed` if the agent gives none."""
    try:
        connection.sendall(text(packet))
        length = connection.recv(4, socket.MSG_WAITALL)
        if len(length) < 4:
            return "closed", b""
        answer = connection.recv(struct.unpack(">I", length)[0], socket.MSG_WAITALL)
        return str(answer[0]), answer[1:]
    except OSError:
        return "closed", b""


def connect():
    connection = socket.socket(socket.AF_UNIX)
    connection.connect(os.environ["SSH_AUTH_SOCK"])
    connection.settimeout(20)
    return connection


def requests(connections, user):
    kind, answer = ask(connections[0], b"\x0b")
    print("LIST", kind, flush=True)
    size = struct.unpack(">I", answer[4:8])[0] if kind == "12" else 0
    key = answer[8 : 8 + size]
    login = (
        text(b"own session")
        + b"\x32"
        + text(user)
        + text(b"ssh-connection")
        + text(b"publickey")
        + b"\x01"
        + text(b"ssh-ed25519")
        + text(key)
    )
    bind = (
        b"\x1b"
        + text(b"session-bind@openssh.com")
        + text(key)
        + text(b"own session")
        + text(text(b"ssh-ed25519") + text(bytes(64)))
        + b"\x00"
    )
    sign = lambda data: b"\x0d" + text(key) + text(data) + struct.pack(">I", 0)
    print("SIGN any", ask(connections[0], sign(b"any data"))[0], flush=True)
    ask(connections[1], b"\x0b")
    print("SIGN login", ask(connections[1], sign(login))[0], flush=True)
    ask(connections[2], b"\x0b")
    print("BIND", ask(connections[2], bind)[0], flush=True)
    print("SIGN bound", ask(connections[2], sign(login))[0], flush=True)


def is_channel(number):
    """Whether this is the kind of socket on which AFT hears who connects."""
    try:
        with socket.socket(fileno=os.dup(number)) as copy:
            return copy.type == socket.SOCK_SEQPACKET
    except OSError:
        return False


# With the channel, this program could name any other one as the one that connects.
if any(is_channel(number) for number in range(3, 64)):
    sys.exit("the command inherited the channel")
mode, user = sys.argv[1], sys.argv[2]
connections = [connect() for _ in range(3)]
if mode == "other":
    requests(connections, user.encode())
else:
    # A server that never speaks keeps ssh alive.
    silent = socket.create_server(("127.0.0.1", 0))
    port = str(silent.getsockname()[1])
    parent = os.getpid()
    if os.fork() == 0:
        while os.path.basename(os.readlink(f"/proc/{parent}/exe")) != "ssh":
            time.sleep(0.01)
        requests(connections, user.encode())
        os.kill(parent, 9)
        os._exit(0)
    os.execv("/usr/bin/ssh", ["ssh", "-o", "BatchMode=yes", "-p", port, f"{user}@127.0.0.1"])
