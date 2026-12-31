"""Test-only endpoint for one local AFT module; never a release payload."""

from __future__ import annotations

from contextlib import ExitStack
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import select
import socket
import struct
import subprocess
import time
from typing import Any


# The subc envelope and authentication layouts are defined by subc-protocol
# and subc-transport. CI starts a real AFT to check that this peer still agrees.
WIRE_VERSION = 2
HEADER = struct.Struct("<IBBBHIQ")
LENGTH = struct.Struct("<I")
REQUEST, RESPONSE, PUSH, ERROR, PING, PONG, HELLO, HELLO_ACK, GOODBYE = (0, 1, 2, 5, 7, 8, 9, 10, 11)
DAEMON_VERSION = "shipped-aft-test"


class BrokerError(RuntimeError):
    pass


class Refused(BrokerError):
    def __init__(self, operation, code, message):
        super().__init__(f"{operation}: {code}: {message}")
        self.code, self.message = code, message


def require(condition, reason):
    if not condition:
        raise BrokerError(reason)


def fields(body, label, required, optional=()):
    require(isinstance(body, dict), f"{label}: expected a JSON object")
    missing = set(required) - body.keys()
    extra = body.keys() - set(required) - set(optional)
    require(not missing and not extra, f"{label}: missing {sorted(missing)}, unknown {sorted(extra)}")


def json_object(raw) -> dict[str, Any]:
    def unique(pairs):
        body = dict(pairs)
        require(len(body) == len(pairs), "duplicate field in AFT JSON")
        return body

    def invalid(value):
        raise BrokerError(f"invalid JSON number from AFT: {value}")

    body = json.loads(raw.decode("utf-8"), object_pairs_hook=unique, parse_constant=invalid)
    require(isinstance(body, dict), "AFT sent a non-object JSON body")
    return body


def isolated_env(work):
    keep = {"PATH", "LANG", "LC_ALL", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR", "COMSPEC", "PATHEXT", "OS"}
    env = {key: value for key, value in os.environ.items() if key.upper() in keep}
    homes = {"HOME": "home", "USERPROFILE": "home", "XDG_CONFIG_HOME": "config", "XDG_DATA_HOME": "data",
             "XDG_STATE_HOME": "state", "XDG_CACHE_HOME": "cache", "XDG_RUNTIME_DIR": "run", "APPDATA": "appdata",
             "LOCALAPPDATA": "localappdata", "TMPDIR": "tmp", "TEMP": "tmp", "TMP": "tmp"}
    for key, name in homes.items():
        path = work / name
        path.mkdir(mode=0o700, exist_ok=True)
        env[key] = str(path)
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0",
               GIT_CEILING_DIRECTORIES=str(work), AFT_STORAGE_DIR=str(work / "storage"))
    return env


def private_connection_dir(path):
    # On Windows, Python's special 0700 mode installs explicit administrator
    # access-control entries. Removing inherited entries would leave those in place.
    path.mkdir(mode=0o777 if os.name == "nt" else 0o700)
    if os.name == "nt":
        # Set the directory ACL before a file containing the key can exist.
        system = Path(os.environ["SystemRoot"]) / "System32"
        account = subprocess.check_output([system / "whoami.exe", "/user", "/fo", "csv", "/nh"], timeout=10)
        match = re.search(rb',"(S-[0-9-]+)"\s*$', account)
        if match is None:
            raise BrokerError("whoami did not return the current user's SID")
        grant = f"*{match[1].decode('ascii')}:(OI)(CI)F"
        subprocess.run([system / "icacls.exe", path, "/grant:r", grant, "/inheritance:r"],
                       capture_output=True, check=True, timeout=10)


class SocketPeer:
    def __init__(self, stream):
        self.stream = stream

    def remaining(self, deadline):
        remaining = deadline - time.monotonic()
        require(remaining > 0, "AFT response deadline expired")
        self.stream.settimeout(remaining)

    def read(self, size, deadline):
        result = bytearray()
        while len(result) < size:
            self.remaining(deadline)
            part = self.stream.recv(min(size - len(result), 65536))
            require(part, f"AFT closed the connection after {len(result)} of {size} bytes")
            result.extend(part)
        return result

    def write(self, data, deadline):
        self.remaining(deadline)
        self.stream.sendall(data)

    def authenticate(self, key, daemon_id):
        deadline = time.monotonic() + 5

        def receive():
            size, = LENGTH.unpack(self.read(LENGTH.size, deadline))
            require(0 < size <= 4096, f"invalid authentication message length: {size}")
            return json_object(self.read(size, deadline))

        def fixed_bytes(value, name):
            require(isinstance(value, list) and len(value) == 32
                    and all(type(b) is int and 0 <= b < 256 for b in value), f"invalid {name}")
            return bytes(value)

        hello = receive()
        fields(hello, "ClientHello", ("client_nonce", "role"))
        require(hello["role"] == "client", f"unexpected authentication role {hello['role']!r}")
        client_nonce = fixed_bytes(hello["client_nonce"], "client nonce")
        server_nonce = secrets.token_bytes(32)
        transcript = client_nonce + server_nonce + daemon_id
        proof = hmac.digest(key, b"subc-server-v1" + transcript, "sha256")
        raw = json.dumps(dict(daemon_id=list(daemon_id), server_nonce=list(server_nonce),
                              daemon_ver=DAEMON_VERSION, server_proof=list(proof))).encode()
        self.write(LENGTH.pack(len(raw)) + raw, deadline)
        auth = receive()
        fields(auth, "ClientAuth", ("client_auth",))
        expected = hmac.digest(key, b"subc-client-v1" + transcript, "sha256")
        require(hmac.compare_digest(fixed_bytes(auth["client_auth"], "client proof"), expected),
                "AFT did not prove possession of the connection key")

    def send(self, kind, channel, corr, deadline, body=None):
        raw = b"" if body is None else json.dumps(body, allow_nan=False).encode()
        flags = 2 if kind == REQUEST else 0
        self.write(HEADER.pack(len(raw), WIRE_VERSION, kind, flags, channel, int(channel != 0), corr) + raw,
                   deadline)

    def receive(self, deadline):
        size, version, kind, flags, channel, epoch, corr = HEADER.unpack(self.read(HEADER.size, deadline))
        require(version == WIRE_VERSION, f"unexpected AFT wire version {version}")
        require(kind in (REQUEST, RESPONSE, PUSH, ERROR, PING, PONG, HELLO, GOODBYE),
                f"unexpected AFT frame type {kind}")
        require(not flags & 1 and flags & 6 != 6 and flags & 48 != 48, f"invalid AFT frame flags {flags:#x}")
        require(flags & 48 != 32 or kind == PUSH, "sheddable flag on a non-push reply")
        require(epoch == int(channel != 0), f"unexpected AFT frame epoch {epoch} on channel {channel}")
        require(0 <= size <= 64 * 1024 * 1024, f"invalid AFT frame size {size}")
        if kind in (PING, PONG, GOODBYE):
            require(size == 0, f"AFT frame type {kind} must not carry a body")
            return kind, channel, corr, None
        require(size > 0, f"AFT frame type {kind} requires a JSON body")
        return kind, channel, corr, json_object(self.read(size, deadline))


class Broker:
    def __init__(self, binary, work, env, *, offline=False):
        self.binary, self.work, self.env = binary.resolve(strict=True), work, env
        self.offline = offline
        self.corr = 0
        self.channel = 0
        self.personal_channels = set()
        self.notices = []
        self.log_path = work / "subc-process.log"

    def __enter__(self):
        try:
            with ExitStack() as resources:
                self.resources = resources
                self.start()
                self.resources = resources.pop_all()
        except (BrokerError, OSError, ValueError, subprocess.SubprocessError) as error:
            raise BrokerError(f"cannot start {self.binary} --subc: {error}; see {self.log_path}") from error
        return self

    def start(self):
        key, daemon_id = secrets.token_bytes(32), secrets.token_bytes(16)
        nonce = secrets.token_hex(32)
        credentials = self.work / "subc"
        private_connection_dir(credentials)
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen(1)
            host, port = listener.getsockname()
            connection = credentials / "connection.json"
            fd = os.open(connection, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            self.resources.callback(connection.unlink)
            with os.fdopen(fd, "w", encoding="utf-8") as file:
                json.dump(dict(schema=1, wire_version=WIRE_VERSION, endpoints=[dict(host=host, port=port)],
                               key=list(key), daemon_id=list(daemon_id), pid=os.getpid(), daemon_ver=DAEMON_VERSION), file)
            argv = [str(self.binary), "--subc", str(connection)]
            if self.offline:
                # Only the one socket back to the test peer is allowed. The
                # Luau request must load the stored grammar, not download it.
                # Seatbelt knows no address here, only `*` or `localhost`.
                profile = f'(version 1) (allow default) (deny network*) (allow network-outbound (remote ip "localhost:{port}"))'
                argv = ["sandbox-exec", "-p", profile, *argv]
            with self.log_path.open("xb") as log:
                env = {**self.env, "SUBC_MODULE_ID": "aft", "SUBC_LAUNCH_NONCE": nonce}
                self.process = subprocess.Popen(argv, cwd=self.work, env=env, stdin=subprocess.DEVNULL,
                                                stdout=log, stderr=subprocess.STDOUT)
            self.resources.callback(self.reap)
            deadline = time.monotonic() + 40
            while not select.select([listener], [], [], 0.1)[0]:
                code = self.process.poll()
                require(code is None, f"AFT exited before connecting: {code}")
                require(time.monotonic() < deadline, "AFT never connected")
            stream, _ = listener.accept()
            self.resources.enter_context(stream)
        self.peer = SocketPeer(stream)
        self.peer.authenticate(key, daemon_id)
        deadline = time.monotonic() + 10
        kind, channel, corr, hello = self.peer.receive(deadline)
        if kind != HELLO or channel != 0 or hello is None:
            raise BrokerError("expected AFT ModuleHello on the control channel")
        fields(hello, "ModuleHello", ("manifest", "protocol_ver", "control_ops", "launch_nonce"), ("module_capabilities",))
        require(hello["protocol_ver"] == WIRE_VERSION, "AFT registered with the wrong protocol version")
        require(isinstance(hello["control_ops"], list) and all(isinstance(op, str) for op in hello["control_ops"]),
                "AFT did not register its control operations")
        require(isinstance(hello["launch_nonce"], str) and hmac.compare_digest(hello["launch_nonce"], nonce),
                "AFT registered without its launch nonce")
        manifest = hello["manifest"]
        fields(manifest, "ModuleManifest", ("module_id", "module_version", "protocol_ver", "provides"),
               ("display_name", "module_name", "icon", "hosts_third_party_code", "trust_tier", "ready",
                "registration_channel", "consumes", "bindings", "capabilities", "events", "self_signals",
                "provenance", "operation_delivery", "confirm_operations", "flow_operations", "operation_requires",
                "operation_titles", "provider_declarations", "tool_tags"))
        require(manifest["module_id"] == "aft" and manifest["protocol_ver"] == WIRE_VERSION,
                "expected the AFT module manifest for the current wire version")
        require(isinstance(manifest["module_version"], str) and manifest["module_version"],
                "AFT did not supply its module version")
        require(isinstance(manifest["provides"], list)
                and any(isinstance(role, dict) and role.get("role") == "tool_provider" for role in manifest["provides"]),
                "AFT did not register a tool provider")
        self.version = manifest["module_version"]
        self.peer.send(HELLO_ACK, 0, corr, deadline,
                       dict(negotiated_ver=WIRE_VERSION, subc_ops=[], subc_capabilities=[]))

    def reap(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait(timeout=10)

    def __exit__(self, typ, _exc, _trace):
        try:
            if typ is None:
                self.peer.send(GOODBYE, 0, 0, time.monotonic() + 5)
                code = self.process.wait(timeout=20)
                require(code == 0, f"AFT exited {code} after GOODBYE; see {self.log_path}")
        finally:
            self.resources.close()

    def exchange(self, channel, body, operation, timeout: float = 40):
        self.corr += 1
        deadline = time.monotonic() + timeout
        self.peer.send(REQUEST, channel, self.corr, deadline, body)
        while True:
            kind, received_channel, corr, reply = self.peer.receive(deadline)
            if kind == PING and received_channel == 0:
                self.peer.send(PONG, 0, corr, deadline)
                continue
            if kind == PUSH and corr == 0 and 0 < received_channel <= self.channel:
                self.notice(reply)
                continue
            require((received_channel, corr) == (channel, self.corr),
                    f"{operation}: unexpected AFT frame {kind} on channel {received_channel}, correlation {corr}: {reply!r}")
            if reply is None:
                raise BrokerError(f"{operation}: unexpected empty frame {kind}")
            if kind == ERROR:
                fields(reply, operation, ("code", "message"), ("detail",))
                require(isinstance(reply["code"], str) and isinstance(reply["message"], str),
                        f"{operation}: malformed error: {reply!r}")
                raise Refused(operation, reply["code"], reply["message"])
            require(kind == RESPONSE, f"{operation}: expected a response, got frame {kind}: {reply!r}")
            return reply

    def notice(self, value):
        require(isinstance(value, dict), "AFT sent an empty notice")
        kind = value.get("type")
        if kind == "status_changed":
            fields(value, kind, ("type", "session_id", "snapshot"))
            require(isinstance(value["snapshot"], dict), "status_changed: missing status snapshot")
        elif kind == "configure_warnings":
            fields(value, kind, ("type", "session_id", "project_root", "warnings"))
            require(isinstance(value["project_root"], str) and isinstance(value["warnings"], list),
                    "configure_warnings: expected the project root and its warnings")
        else:
            raise BrokerError(f"unknown notice from AFT: {value!r}")
        require(value["session_id"] is None or isinstance(value["session_id"], str), f"{kind}: bad session id")
        self.notices.append(value)

    def bind(self, project, session, *, personal=False, opencode=False):
        self.channel += 1
        # The runner proof compares machine fields. The personal chat proof
        # uses the rendered result that Thalamus would show the person.
        principal = dict(kind="reserved", module_id="thalamus-harness" if personal else "llm-runner")
        harness = "opencode2" if personal else ("opencode" if opencode else "runner")
        body: dict[str, Any] = dict(op="route.bind", route_channel=self.channel, epoch=1, principal=principal,
                    target=dict(kind="tool_provider", module_id="aft"), role_versions={"tool-provider": "v1"},
                    consumer_capabilities=["tool-result/v1"],
                    identity=dict(harness=harness, session=session, project_root=str(project)))
        if personal:
            body["consumer_capabilities"].append("asks_person/v1")
            body["scope"] = {"kind": "head", "ref": session, "scope_epoch": 1, "owner": principal,
                             "owner_authorized": False, "project_id": "shipped-aft",
                             "attributes": {"personal": True}}
        reply = self.exchange(0, body, "runner bind" if not personal else "OpenCode 2 personal bind")
        require(reply == {"op": "route.bind"}, f"unexpected route bind ACK: {reply!r}")
        if personal:
            self.personal_channels.add(self.channel)
        return self.channel

    def health(self, timeout: float):
        reply = self.exchange(0, {"op": "health.check"}, "health.check", timeout)
        fields(reply, "health.check", ("op", "status", "metrics"), ("detail", "summary", "causes"))
        require(reply["op"] == "health.check" and reply["status"] in ("ok", "degraded", "failing"),
                f"invalid health.check reply: {reply!r}")
        require(isinstance(reply["metrics"], dict), "health.check did not report its metrics")
        return reply["metrics"]

    def tool(self, channel, name, arguments, *, timeout: float = 40, schema_pin=None):
        body = dict(name=name, arguments=arguments, preset="head")
        if schema_pin is not None:
            body["schema_pin"] = schema_pin
        reply = self.exchange(channel, body, name, timeout)
        fields(reply, name, ("content", "isError"), ("structuredContent", "errorCode", "held", "refused"))
        require(isinstance(reply["content"], list), f"{name}: expected content parts")
        for part in reply["content"]:
            fields(part, f"{name} content", ("type", "text"))
            require(part["type"] == "text" and isinstance(part["text"], str), f"{name}: unexpected content {part!r}")
        require("held" not in reply and "refused" not in reply, f"{name}: unexpected deferred reply {reply!r}")
        require(type(reply["isError"]) is bool, f"{name}: invalid isError")
        if reply["isError"]:
            require(isinstance(reply.get("errorCode"), str), f"{name}: missing error code")
            raise Refused(name, reply["errorCode"], "\n".join(part["text"] for part in reply["content"]))
        require("errorCode" not in reply, f"{name}: errorCode on a successful response")
        if channel in self.personal_channels:
            require("structuredContent" not in reply, f"{name}: personal reply exposed structuredContent")
        else:
            require(isinstance(reply.get("structuredContent"), dict), f"{name}: expected structuredContent object")
        return reply
