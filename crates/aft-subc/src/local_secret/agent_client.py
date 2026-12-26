"""Asks AFT's SSH agent for signatures from inside a call, without being ssh.

`other` asks as itself. `exec` connects, leaves the connections to a child, and
becomes ssh, which then never talks to the server. The agent sees ssh at the other
end of what the child sends. The child makes a real key exchange with the server, so
its requests are as valid as those of ssh.
"""

import hashlib
import os
import socket
import struct
import sys
import time


def text(value):
    return struct.pack(">I", len(value)) + value


def fields(data):
    """The strings of which `data` consists."""
    found = []
    while data:
        end = 4 + struct.unpack(">I", data[:4])[0]
        found.append(data[4:end])
        data = data[end:]
    return found


def exactly(connection, count):
    data = b""
    while len(data) < count:
        part = connection.recv(count - len(data))
        if not part:
            raise EOFError
        data += part
    return data


P = 2**255 - 19


def x25519(scalar, point):
    """The curve of `curve25519-sha256`, as RFC 7748 writes it down."""
    number = int.from_bytes(scalar, "little") & ((1 << 255) - 8) | 1 << 254
    x1 = int.from_bytes(point, "little") & ((1 << 255) - 1)
    x2, z2, x3, z3, swap = 1, 0, x1, 1, 0
    for step in reversed(range(255)):
        bit = number >> step & 1
        if swap ^ bit:
            x2, z2, x3, z3 = x3, z3, x2, z2
        swap = bit
        a, b, c, d = x2 + z2, x2 - z2, x3 + z3, x3 - z3
        x3, z3 = (d * a + c * b) ** 2 % P, x1 * (d * a - c * b) ** 2 % P
        e = a * a - b * b
        x2, z2 = a * a * b * b % P, e * (a * a + 121665 * e) % P
    if swap:
        x2, z2 = x3, z3
    return (x2 * pow(z2, P - 2, P) % P).to_bytes(32, "little")


def key_exchange(port):
    """The server's key, the session, and the server's signature of that session."""
    server = socket.create_connection(("127.0.0.1", port), timeout=10)
    own_version = b"SSH-2.0-notssh"
    server.sendall(own_version + b"\r\n")
    version = b""
    while not version.endswith(b"\n"):
        version += exactly(server, 1)

    def send(payload):
        pad = 16 - (5 + len(payload)) % 8
        server.sendall(struct.pack(">IB", 1 + len(payload) + pad, pad) + payload + bytes(pad))

    def receive():
        size, pad = struct.unpack(">IB", exactly(server, 5))
        return exactly(server, size - 1)[: size - 1 - pad]

    kinds = [b"curve25519-sha256", b"ssh-ed25519"]
    kinds += [b"aes128-ctr"] * 2 + [b"hmac-sha2-256"] * 2 + [b"none"] * 2 + [b""] * 2
    own_offer = b"\x14" + os.urandom(16) + b"".join(map(text, kinds)) + bytes(5)
    send(own_offer)
    offer = receive()
    secret = os.urandom(32)
    public = x25519(secret, (9).to_bytes(32, "little"))
    send(b"\x1e" + text(public))
    answer = receive()
    assert answer[0] == 31, answer
    host_key, server_public, signature = fields(answer[1:])
    shared = x25519(secret, server_public).lstrip(b"\0")
    if shared[0] & 0x80:
        shared = b"\0" + shared
    said = [own_version, version.rstrip(), own_offer, offer, host_key, public, server_public]
    session = hashlib.sha256(b"".join(map(text, said + [shared]))).digest()
    server.close()
    return host_key, session, signature


def ask(connection, packet):
    """The kind of the answer, or `closed` if the agent gives none."""
    try:
        connection.sendall(text(packet))
        size = struct.unpack(">I", exactly(connection, 4))[0]
        answer = exactly(connection, size)
        return str(answer[0]), answer[1:]
    except (OSError, EOFError):
        return "closed", b""


def connect():
    connection = socket.socket(socket.AF_UNIX)
    connection.connect(os.environ["SSH_AUTH_SOCK"])
    connection.settimeout(20)
    return connection


def requests(connections, user, port):
    host_key, session, signature = key_exchange(port)
    bind = b"\x1b" + b"".join(
        map(text, [b"session-bind@openssh.com", host_key, session, signature])
    )

    def request(name, connection, bound, user, data=None):
        kind, answer = ask(connection, b"\x0b")
        if kind != "12":
            return print(name, "no keys", flush=True)
        key = fields(answer[4:])[0]
        if bound:
            kind, _ = ask(connection, bind + b"\0")
            if kind != "6":
                return print(name, "unknown server", flush=True)
        login = text(session) + b"\x32" + text(user) + text(b"ssh-connection")
        login += text(b"publickey") + b"\x01" + text(b"ssh-ed25519") + text(key)
        kind, _ = ask(connection, b"\x0d" + text(key) + text(data or login) + bytes(4))
        print(name, "signed" if kind == "14" else "refused", flush=True)

    request("NO SERVER", connections[0], False, user)
    request("OTHER USER", connections[1], True, b"somebody-else")
    request("OTHER DATA", connections[2], True, user, b"any data")
    request("LOGIN", connections[3], True, user)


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
mode, user, port = sys.argv[1:]
connections = [connect() for _ in range(4)]
if mode == "other":
    requests(connections, user.encode(), int(port))
else:
    parent = os.getpid()
    if os.fork() == 0:
        while os.path.basename(os.readlink(f"/proc/{parent}/exe")) != "ssh":
            time.sleep(0.01)
        requests(connections, user.encode(), int(port))
        os.kill(parent, 9)
        os._exit(0)
    # This ssh waits for a program that never says anything.
    options = ["-o", "BatchMode=yes", "-o", "ProxyCommand=/bin/sleep 60"]
    os.execv("/usr/bin/ssh", ["ssh", *options, "-p", port, f"{user}@127.0.0.1"])
