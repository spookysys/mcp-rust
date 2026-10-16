"""Presence follows frontend protocol events, not the native loaded-thread cache."""
import asyncio
import json
import os
from pathlib import Path
import tempfile
import time
import unittest
from websockets.asyncio.client import unix_connect
from websockets.asyncio.server import unix_serve
from codex_presence import Sessions, Lease, attached_threads, relay


class PresenceTests(unittest.TestCase):
    def test_successful_lifecycle_and_failed_resume(self):
        sessions = Sessions()
        def exchange(number, method, params, result):
            sessions.request(json.dumps(dict(id=number, method=method, params=params)))
            sessions.response(json.dumps(dict(id=number, **result)))
        exchange(1, "thread/start", {}, {"result": {"thread": {"id": "one"}}})
        exchange(2, "thread/resume", {"threadId": "two"}, {"error": {"message": "failed"}})
        self.assertEqual(sessions.threads, {"one"})
        exchange(3, "thread/fork", {"threadId": "one"}, {"result": {"thread": {"id": "two"}}})
        exchange(4, "thread/unsubscribe", {"threadId": "one"}, {"result": {"status": "unsubscribed"}})
        self.assertEqual(sessions.threads, {"two"})
        self.assertFalse(sessions.pending)

    def test_server_request_with_same_id_does_not_consume_pending_response(self):
        sessions = Sessions()
        sessions.request('{"id":1,"method":"thread/start"}')
        sessions.response('{"id":1,"method":"item/tool/call","params":{}}')
        self.assertIn(1, sessions.pending)
        sessions.response('{"id":1,"result":{"thread":{"id":"one"}}}')
        self.assertEqual(sessions.threads, {"one"})

    def test_internal_agents_do_not_join(self):
        sessions = Sessions()
        sessions.request('{"id":1,"method":"thread/resume"}')
        sessions.response(json.dumps({"id": 1, "result": {"thread": {
            "id": "child", "source": {"subAgent": "review"}}}}))
        self.assertFalse(sessions.threads)

    def test_stale_dead_and_other_server_leases_are_ignored(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root) / "test"
            directory.mkdir()
            lease = Lease(directory, "/tmp/native-test.sock")
            sessions = Sessions()
            sessions.threads.add("one")
            lease.checked = time.monotonic()
            lease.write(sessions)
            self.assertEqual(attached_threads(lease.native, Path(root)), {"one"})
            self.assertEqual(attached_threads("/tmp/other.sock", Path(root)), set())
            lease.checked -= 91
            lease.write(sessions)
            self.assertFalse(attached_threads(lease.native, Path(root)))
            lease.checked = time.monotonic()
            lease.start = "wrong-process-start"
            lease.write(sessions)
            self.assertFalse(attached_threads(lease.native, Path(root)))


class RelayTests(unittest.IsolatedAsyncioTestCase):
    async def test_round_trip_and_disconnect_remove_presence(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            directory = root / "lease"
            directory.mkdir()
            native = root / "native.sock"
            proxy = root / "proxy.sock"
            async def native_client(ws):
                async for raw in ws:
                    request = json.loads(raw)
                    if request["method"] == "thread/start":
                        await ws.send(json.dumps({"id": request["id"], "result": {"thread": {"id": "synthetic"}}}))
                    else:
                        await ws.send(raw)
            async with unix_serve(native_client, str(native)):
                async with unix_serve(lambda ws: relay(ws, native, directory), str(proxy)):
                    async with unix_connect(str(proxy)) as frontend:
                        await frontend.send('{"id":1,"method":"thread/start","params":{"prompt":"synthetic-private-marker"}}')
                        self.assertEqual(json.loads(await frontend.recv())["result"]["thread"]["id"], "synthetic")
                        for _ in range(100):
                            if attached_threads(native, root) == {"synthetic"}:
                                break
                            await asyncio.sleep(.01)
                        self.assertEqual(attached_threads(native, root), {"synthetic"})
                        self.assertNotIn("synthetic-private-marker", (directory / "presence.json").read_text())
                        original = '{ "id": 2, "method": "synthetic/echo", "params": {"x": 1} }'
                        await frontend.send(original)
                        self.assertEqual(await frontend.recv(), original)
                    for _ in range(100):
                        if not (directory / "presence.json").exists():
                            break
                        await asyncio.sleep(.01)
                    self.assertFalse((directory / "presence.json").exists())


if __name__ == "__main__":
    unittest.main()
