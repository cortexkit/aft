"""Wire-level checks for the service used by the shipped AFT smoke tests."""

import base64
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import Mock

from shipped_aft import Broker, BrokerError, Refused, REQUEST, RESPONSE, STREAM_DATA, SUBC_CAPABILITIES, SUBC_OPS


ROOT = Path(__file__).resolve().parents[2]


class ShippedAftTests(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        folder = tempfile.TemporaryDirectory(prefix="shipped-aft-", dir=scratch)
        self.addCleanup(folder.cleanup)
        self.work = Path(folder.name)
        self.broker = Broker(Path(__file__), self.work, {"HOME": str(self.work)})

    def test_service_greeting_matches_rust_requirements(self):
        source = (ROOT / "crates/aft-subc/src/subc/service_requirements/advertisement.rs").read_text(encoding="utf-8")
        for constant, advertised in (("REQUIRED_OPS", SUBC_OPS), ("SETTINGS_CAPABILITIES", SUBC_CAPABILITIES)):
            with self.subTest(constant=constant):
                rust = re.search(rf'\bconst {constant}:\s*&\[&str\]\s*=\s*&\[(.*?)\];', source, re.DOTALL)
                if rust is None:
                    self.fail(f"cannot find Rust service requirements in {constant}")
                self.assertCountEqual(advertised, re.findall(r'"([^"]+)"', rust[1]))

    def test_startup_serves_unstamped_settings_and_both_catalog_updates(self):
        config = self.work / "aft.jsonc"
        config.write_text('/* comment */ {"bash": {"env": {"URL": "https://example.test/a,}",},}, // note\n}',
                          encoding="utf-8")
        self.broker.startup_steps = ["config.declare", "config.get", "catalog.update (not ready)",
                                     "catalog.update (ready)"]
        self.assertEqual(self.broker.control(dict(op="config.declare", user_file=str(config))),
                         (RESPONSE, {"op": "config.declare"}))
        view = {"status": "unstamped", "generation": 0, "effective": {"bash": {"env": {"URL": "https://example.test/a,}"}}},
                "sources": {}, "layers": []}
        self.assertEqual(self.broker.control({"op": "config.get"}), (RESPONSE, {"op": "config.get", "active": view}))
        with self.assertRaisesRegex(BrokerError, r"expected catalog.update \(not ready\)"):
            self.broker.control({"op": "catalog.update", "ready": True})
        for ready in (False, True):
            self.assertEqual(self.broker.control({"op": "catalog.update", "ready": ready}),
                             (RESPONSE, {"op": "catalog.update"}))
        self.assertEqual(self.broker.startup_steps, [])

    def test_startup_waits_for_the_regular_health_handler(self):
        peer = self.broker.peer = Mock()
        peer.receive.side_effect = [
            (REQUEST, 0, 40, dict(op="config.declare", user_file=str(self.work / "aft.jsonc"))),
            (REQUEST, 0, 41, dict(op="config.get")),
            (REQUEST, 0, 42, dict(op="catalog.update", ready=False)),
            (REQUEST, 0, 43, dict(op="catalog.update", ready=True)),
            (RESPONSE, 0, 1, dict(op="health.check", status="degraded", metrics={})),
            (RESPONSE, 0, 2, dict(op="health.check", status="ok", metrics={"root_count": 0})),
        ]
        self.broker.finish_startup(managed=True)
        self.assertEqual(peer.receive.call_count, 6)
        self.assertEqual([call.args[:3] for call in peer.send.call_args_list], [
            (RESPONSE, 0, 40), (RESPONSE, 0, 41), (RESPONSE, 0, 42), (RESPONSE, 0, 43),
            (REQUEST, 0, 1), (REQUEST, 0, 2),
        ])

    def test_calls_are_served_while_waiting_for_a_bind_reply(self):
        user = self.work / "aft.jsonc"
        user.write_text('{"validate_on_edit": "full", "format_on_edit": false}', encoding="utf-8")
        project = self.work / "project"
        (project / ".cortexkit").mkdir(parents=True)
        (project / ".cortexkit/aft.jsonc").write_text('{"validate_on_edit": "syntax"}', encoding="utf-8")
        self.broker.control(dict(op="config.declare", user_file=str(user)))
        for corr, personal in enumerate((False, True), 1):
            with self.subTest(personal=personal):
                self.check_bind(project, corr, personal)

    def check_bind(self, project, corr, personal):
        peer = self.broker.peer = Mock()
        owner = dict(kind="reserved", module_id="thalamus-harness" if personal else "llm-runner")
        scope_ref = {"owner": owner, "ref": "chat"}
        selector = dict(scope_ref=scope_ref, epoch=1)
        project_id = "shipped-aft-1"
        peer.receive.side_effect = [
            (REQUEST, 0, 40, dict(scope_ref, op="scope.describe")),
            (REQUEST, 0, 41, dict(op="scope.watch", scopes=[selector])),
            (REQUEST, 0, 42, dict(op="config.get", project_id=project_id)),
            (REQUEST, 0, 43, dict(op="config.watch", projects=True)),
            (RESPONSE, 0, corr, dict(op="route.bind")),
        ]
        self.assertEqual(self.broker.bind(project, "chat", personal=personal), corr)
        sent = [call.args for call in peer.send.call_args_list]
        self.assertEqual([(kind, channel, call_corr) for kind, channel, call_corr, _, _ in sent],
                         [(REQUEST, 0, corr), (RESPONSE, 0, 40), (RESPONSE, 0, 41), (RESPONSE, 0, 42),
                          (STREAM_DATA, 0, 43)])
        bind, described, watched, settings, config_watch = [args[-1] for args in sent]
        self.assertNotIn("project_root", bind["identity"])
        self.assertEqual(bind["scope"]["workdir"], str(project.resolve()))
        self.assertEqual((described["status"], described["scope"]), ("live", bind["scope"]))
        self.assertEqual(watched, dict(op="scope.watch", scopes=[dict(selector, status="live")]))
        self.assertEqual(settings["active"]["project_id"], project_id)
        self.assertEqual(settings["active"]["effective"], {"validate_on_edit": "syntax", "format_on_edit": False})
        user, project_settings = settings["active"]["layers"]
        self.assertEqual((user["layer"], project_settings["layer"], project_settings["project_id"]),
                         ("user", "project", project_id))
        self.assertEqual(base64.b64decode(user["bytes"]), (self.work / "aft.jsonc").read_bytes())
        self.assertEqual(base64.b64decode(project_settings["bytes"]), (project / ".cortexkit/aft.jsonc").read_bytes())
        self.assertEqual((config_watch["event"], config_watch["stamped"]), ("resync", False))

    def test_unknown_control_request_fails_by_name(self):
        peer = self.broker.peer = Mock()
        peer.receive.return_value = (REQUEST, 0, 40, {"op": "test.unsupported"})
        with self.assertRaisesRegex(BrokerError, "unknown AFT control operation 'test.unsupported'"):
            self.broker.exchange(0, {"op": "health.check"}, "health.check")

    def test_refused_tool_reports_its_permission_asks(self):
        data = {"asks": [{"kind": "bash", "patterns": ["Write-Output"]}]}
        self.broker.peer = Mock()
        self.broker.peer.receive.return_value = (RESPONSE, 1, 1, {
            "isError": True, "errorCode": "permission_required", "structuredContent": data,
            "content": [{"type": "text", "text": "bash command requires permission"}],
        })
        with self.assertRaisesRegex(Refused, r'"asks": \[\{"kind": "bash", "patterns": \["Write-Output"\]') as caught:
            self.broker.tool(1, "powershell", {"command": "Write-Output fixture"})
        self.assertEqual(caught.exception.data, data)
