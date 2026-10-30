"""Admission and retry tests. Native model tests live in tests/live_delivery.py."""
import unittest
import json
import sqlite3
import tempfile
from pathlib import Path
from delivery import Bridge, Codex


class FakeRpc:
    def __init__(self):
        self.calls = []
        self.state = "idle"
        self.fail = False

    def call(self, method, params):
        self.calls.append((method, params))
        if self.fail:
            raise RuntimeError("unavailable")
        if method == "thread/read":
            return {"thread": {"status": {"type": self.state}}}
        return {"turn": {"id": "turn"}}


def event(id, priority):
    return {"id": id, "priority": priority, "line": f"message {id}"}


class DeliveryTests(unittest.TestCase):
    def setUp(self):
        self.codex = Codex.__new__(Codex)
        self.codex.rpc = FakeRpc()
        self.codex.announced = {}
        self.codex.admitted = set()
        self.codex.user_started = lambda session: True

    def test_only_native_user_tasks_admit_sessions_and_survive_short_turns(self):
        with tempfile.TemporaryDirectory() as root:
            native = Codex.__new__(Codex)
            native.admitted = set()
            native.history = Path(root) / "thread_history_1.sqlite"
            self.assertFalse(native.user_started("empty"))
            with sqlite3.connect(native.history) as db:
                db.execute("CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, item_json TEXT)")
                def add(session, kind, client):
                    db.execute("INSERT INTO thread_items VALUES (?,?,?)", (session, kind, json.dumps({"clientId":client})))
                    db.commit()
                add("bot", "userMessage", "botparty-123")
                add("system", "agentMessage", None)
                self.assertFalse(native.user_started("empty"))
                self.assertFalse(native.user_started("bot"))
                self.assertFalse(native.user_started("system"))
                add("user", "userMessage", "native-user-id")
                self.assertTrue(native.user_started("user"))
                native.admitted.clear()
                self.assertTrue(native.user_started("user"))
                db.execute("DELETE FROM thread_items WHERE thread_id='user'")
                db.commit()
                self.assertTrue(native.user_started("user"))

    def test_internal_agents_do_not_become_chat_participants(self):
        threads = {
            "root": {"source": "vscode", "ephemeral": False},
            "child": {"source": {"subAgent": {"thread_spawn": {"parent_thread_id": "root"}}}, "ephemeral": False},
            "review": {"source": {"subAgent": "review"}, "ephemeral": False},
            "synthetic": {"source": "vscode", "ephemeral": True},
        }
        class DiscoveryRpc:
            def call(self, method, params):
                if method == "thread/loaded/list":
                    return {"data": list(threads), "nextCursor": None}
                assert params["includeTurns"] is False
                return {"thread": dict(threads[params["threadId"]], modelProvider="openai", status={"type": "idle"})}
        self.codex.rpc = DiscoveryRpc()
        self.codex.include_ephemeral = False
        self.assertEqual(self.codex.sessions(), {"root": {"status": "idle", "name": None}})
        self.codex.include_ephemeral = True
        self.assertEqual(self.codex.sessions(), {"root": {"status": "idle", "name": None}, "synthetic": {"status": "idle", "name": None}})

    def test_busy_session_receives_urgent_but_keeps_normal_queued(self):
        accepted = self.codex.deliver("session", 4, [event(1, "normal"), event(2, "urgent")], "active")
        self.assertEqual(accepted, [2])
        method, args = self.codex.rpc.calls[0]
        self.assertEqual(method, "turn/start")
        self.assertNotIn("message 1", args["input"][0]["text"])
        self.assertIn("message 2", args["input"][0]["text"])
        self.assertEqual(set(args), {"threadId", "input", "clientUserMessageId", "turnTrigger"})

    def test_normal_does_not_start_while_busy(self):
        self.assertEqual(self.codex.deliver("session", 4, [event(1, "normal")], "active"), [])
        self.assertEqual(self.codex.rpc.calls, [])

    def test_new_activity_keeps_normal_queued(self):
        self.codex.rpc.state = "active"
        self.assertEqual(self.codex.deliver("session", 4, [event(1, "normal")], "idle"), [])
        self.assertEqual([call[0] for call in self.codex.rpc.calls], ["thread/read"])

    def test_failed_admission_is_not_acknowledged(self):
        self.codex.rpc.fail = True
        with self.assertRaises(RuntimeError):
            self.codex.deliver("session", 4, [event(1, "urgent")], "active")

    def test_instructions_repeat_only_when_seat_changes(self):
        for seat, number in [(4, 1), (4, 2), (5, 3)]:
            self.codex.deliver("session", seat, [event(number, "urgent")], "active")
        texts = [args["input"][0]["text"] for method, args in self.codex.rpc.calls if method == "turn/start"]
        self.assertIn("Use me=4", texts[0])
        self.assertEqual(texts[1], "message 2")
        self.assertIn("Use me=5", texts[2])

    def test_failed_admission_keeps_the_introduction_for_retry(self):
        self.codex.rpc.fail = True
        with self.assertRaises(RuntimeError):
            self.codex.deliver("session", 4, [event(1, "urgent")], "active")
        self.codex.rpc.fail = False
        self.codex.deliver("session", 4, [event(1, "urgent")], "active")
        texts = [args["input"][0]["text"] for method, args in self.codex.rpc.calls if method == "turn/start"]
        self.assertTrue(all("Use me=4" in text for text in texts))

    def test_ack_retry_does_not_deliver_twice(self):
        class Party:
            failures = 1
            def tool(self, name, **args):
                if name == "attach": return {"seat": 4}
                if name == "pending": return {"events": [event(1, "normal")] if self.failures else []}
                if name == "ack" and self.failures:
                    self.failures -= 1
                    raise OSError("lost ack")
                return {"after": 1}
        class Native:
            harness = "codex"
            count = 0
            def sessions(self): return {"session": {"status": "idle"}}
            def deliver(self, *args): self.count += 1; return [1]
        native = Native()
        bridge = Bridge(Party(), native)
        with self.assertRaises(OSError): bridge.poll()
        bridge.poll()
        self.assertEqual(native.count, 1)

    def test_party_tool_accepts_a_native_name_argument(self):
        from delivery import Party
        party = Party.__new__(Party)
        party.meta = None
        class Rpc:
            def call(self, method, params):
                assert method == "tools/call"
                assert params == {"name": "attach", "arguments": {"name": "Native title"}}
                return {"structuredContent": {"seat": 4}}
        party.rpc = Rpc()
        self.assertEqual(party.tool("attach", name="Native title"), {"seat": 4})

    def test_idle_rename_and_clear_refresh_the_same_seat_without_a_model_turn(self):
        class NativeRpc:
            name = "First native name"
            fail = False
            def call(self, method, params):
                if self.fail: raise OSError("offline")
                if method == "thread/loaded/list": return {"data": ["session"]}
                if method == "thread/read":
                    self_params = {"threadId": "session", "includeTurns": False}
                    assert params == self_params
                    return {"thread": {"name": self.name, "source": "cli", "modelProvider": "openai",
                                       "status": {"type": "idle"}}}
                raise AssertionError("Unexpected native operation: " + method)
        class Party:
            names = []
            def tool(self, operation, **args):
                if operation == "attach":
                    self.names.append(args["name"])
                    return {"seat": 4}
                assert operation == "pending"
                return {"events": []}
        self.codex.rpc = native = NativeRpc()
        self.codex.include_ephemeral = False
        party = Party()
        bridge = Bridge(party, self.codex)
        bridge.poll()
        native.name = "Renamed " + "x" * 100
        bridge.poll()
        native.fail = True
        with self.assertRaises(OSError): bridge.poll()
        self.assertEqual(party.names, ["First native name", native.name])
        native.fail = False
        native.name = None
        bridge.poll()
        self.assertEqual(party.names[-1], None)
        self.assertEqual(bridge.seats, {"session": 4})

class ReceiverIsolationTests(unittest.TestCase):
    def test_receiver_failures_do_not_block_healthy_receivers(self):
        for failed_operation in ('attach', 'pending', 'deliver', 'ack'):
            with self.subTest(operation=failed_operation):
                class Party:
                    def tool(self, operation, **args):
                        bad = args.get('session_id') == 'bad' or args.get('me') == 1
                        if bad and operation == failed_operation:
                            raise RuntimeError('receiver failure')
                        if operation == 'attach':
                            return {'seat': 1 if bad else 2}
                        if operation == 'pending':
                            return {'events': [event(args['me'], 'normal')]}
                        return {'after': 2}
                class Native:
                    harness = 'synthetic'
                    attempted = []
                    def sessions(self):
                        return {'bad': {'status': 'idle'}, 'healthy': {'status': 'idle'}}
                    def deliver(self, session, seat, events, status):
                        self.attempted.append(session)
                        if session == 'bad' and failed_operation == 'deliver':
                            raise RuntimeError('receiver failure')
                        return [events[0]['id']]
                native = Native()
                bridge = Bridge(Party(), native)
                for _ in range(3):
                    bridge.poll()
                self.assertEqual(native.attempted.count('healthy'), 3)


if __name__ == "__main__":
    unittest.main()
