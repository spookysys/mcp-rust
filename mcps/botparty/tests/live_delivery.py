"""Optional live Codex test with a synthetic receiver and an isolated Botparty daemon."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "integrations"))
from delivery import Bridge, Codex, Party


def run():
    path = Path.home() / ".codex/app-server-control/app-server-control.sock"
    native = Codex(path, include_ephemeral=True)
    receiver = Codex(path, include_ephemeral=True)
    session = receiver.rpc.call("thread/start", {
        "ephemeral": False,
        "developerInstructions": (
            "This is a synthetic delivery test. Do not call tools. "
            "Reply in this conversation with the received public BP_NATIVE test phrase."
        ),
        "config": {"mcp_servers.botparty.enabled": False},
    })["thread"]["id"]
    received = []
    receive = receiver.rpc.receive

    def observe():
        data = receive()
        value = json.loads(data)
        if value.get("params", {}).get("threadId") == session:
            received.append(value)
        return data

    receiver.rpc.receive = observe
    with tempfile.TemporaryDirectory(prefix="botparty-delivery-test-") as directory:
        env = dict(os.environ, XDG_RUNTIME_DIR=directory, XDG_DATA_HOME=directory)
        binary = Path(__file__).resolve().parents[3] / "target/debug/botpartyd"
        daemon = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL)
        party = sender = None
        try:
            for _ in range(50):
                if Path(directory, "mcp-botparty-delivery.sock").exists():
                    break
                time.sleep(0.1)
            party = Party(Path(directory, "mcp-botparty-delivery.sock"))
            sessions = native.sessions
            native.sessions = lambda: {key: value for key, value in sessions().items() if key == session}
            bridge = Bridge(party, native)
            bridge.poll()
            sender = Party(Path(directory, "mcp-botparty.sock"))
            sender.tool("join", harness="test", session_id="synthetic-sender")
            receiver.rpc.call("turn/start", {
                "threadId": session,
                "input": [{"type": "text", "text": "Write 200 numbered lines counting from 1 to 200. Do not call tools."}],
            })
            deadline = time.monotonic() + 10
            while session not in bridge.seats and time.monotonic() < deadline:
                bridge.poll()
                time.sleep(0.1)
            assert session in bridge.seats, "user task did not admit receiver"
            for priority, phrase in [("normal", "BP_NATIVE_NORMAL"), ("urgent", "BP_NATIVE_URGENT")]:
                params = {"name": "say", "arguments": {
                    "text": f"Public test phrase {phrase}. Reply with that phrase only.",
                    "priority": priority,
                }}
                if sender.meta:
                    params["_meta"] = sender.meta
                result = sender.rpc.call("tools/call", params)
                assert not result.get("isError"), "synthetic send failed"
            bridge.poll()
            remaining = party.tool("pending", me=bridge.seats[session])["events"]
            assert [event["priority"] for event in remaining] == ["normal"]
            print("Urgent admitted during the active turn; Normal remains queued", flush=True)
            deadline = time.monotonic() + 70
            while time.monotonic() < deadline:
                state = receiver.rpc.call("thread/read", {"threadId": session, "includeTurns": False})["thread"]["status"]
                if state["type"] == "idle":
                    text = "".join(
                        event["params"].get("delta", "") for event in received
                        if event.get("method") == "item/agentMessage/delta"
                    )
                    assert "BP_NATIVE_URGENT" in text
                    assert "BP_NATIVE_NORMAL" not in text
                    bridge.poll()
                    assert not party.tool("pending", me=bridge.seats[session])["events"]
                    print("Receiver replied to Urgent; Normal admitted after the turn finished", flush=True)
                    break
                time.sleep(1)
            else:
                raise TimeoutError("synthetic receiver did not finish")
        finally:
            try:
                receiver.rpc.call("thread/unsubscribe", {"threadId": session})
                receiver.rpc.call("thread/delete", {"threadId": session})
            finally:
                if party:
                    party.close()
                if sender:
                    sender.close()
                native.close()
                receiver.close()
                daemon.terminate()
                daemon.wait(timeout=3)


if __name__ == "__main__":
    run()
