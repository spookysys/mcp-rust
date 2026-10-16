"""Admission and retry tests. Native model tests live in tests/live_delivery.py."""
import unittest
from unittest.mock import patch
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
        self.codex.native_path = "/tmp/synthetic-native.sock"
        with patch("codex_presence.attached_threads", return_value={"root", "child", "review"}):
            self.assertEqual(self.codex.sessions(), {"root": "idle"})
        with patch("codex_presence.attached_threads", return_value=set()):
            self.assertEqual(self.codex.sessions(), {})
        self.codex.include_ephemeral = True
        self.assertEqual(self.codex.sessions(), {"root": "idle", "synthetic": "idle"})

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
            def sessions(self): return {"session": "idle"}
            def deliver(self, *args): self.count += 1; return [1]
        native = Native()
        bridge = Bridge(Party(), native)
        with self.assertRaises(OSError): bridge.poll()
        bridge.poll()
        self.assertEqual(native.count, 1)


if __name__ == "__main__":
    unittest.main()
