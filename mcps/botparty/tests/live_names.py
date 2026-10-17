"""Check native Codex renames with a synthetic session, without calling a model."""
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
    home = Path(os.environ.get("CODEX_HOME", str(Path.home() / ".codex")))
    native = Codex(home / "app-server-control/app-server-control.sock", include_ephemeral=True)
    session = None
    try:
        session = native.rpc.call("thread/start", {"ephemeral": False})["thread"]["id"]
        call = native.rpc.call

        # The test reads only the synthetic session, even on a shared app-server.
        def only_test_session(method, params):
            if method == "thread/loaded/list":
                return {"data": [session]}
            return call(method, params)
        native.rpc.call = only_test_session
        with tempfile.TemporaryDirectory(prefix="botparty-name-test-") as directory:
            env = dict(os.environ, XDG_RUNTIME_DIR=directory, XDG_DATA_HOME=directory,
                       CODEX_HOME=str(Path(directory) / "codex"))
            binary = Path(__file__).resolve().parents[3] / "target/debug/botpartyd"
            daemon = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL)
            party = page = None
            try:
                for _ in range(50):
                    if Path(directory, "mcp-botparty-admin.sock").exists(): break
                    time.sleep(0.1)
                party = Party(Path(directory, "mcp-botparty-delivery.sock"))
                page = Party(Path(directory, "mcp-botparty-admin.sock"))
                bridge = Bridge(party, native)
                bridge.poll()
                assert not bridge.seats, "Empty native session must not join"
                # Admission metadata has its own fixture test; this test sends no model prompt.
                native.admitted.add(session)
                seat = None
                for name in ["Synthetic original name", "Synthetic renamed session"]:
                    native.rpc.call("thread/name/set", {"threadId": session, "name": name})
                    bridge.poll()
                    result = page.rpc.call("resources/read", {"uri": "mcp://party", "_meta": page.meta})
                    here = json.loads(result["contents"][0]["text"])["here"]
                    assert len(here) == 1 and here[0]["name"] == name, here
                    seat = here[0]["seat"] if seat is None else seat
                    assert here[0]["seat"] == seat
                    print(f"Codex: {name!r}; Botparty seat {seat}: {here[0]['name']!r}", flush=True)
            finally:
                if party: party.close()
                if page: page.close()
                daemon.terminate()
                daemon.wait(timeout=5)
    finally:
        if session:
            native.rpc.call("thread/unsubscribe", {"threadId": session})
            native.rpc.call("thread/delete", {"threadId": session})
        native.close()


if __name__ == "__main__":
    run()
