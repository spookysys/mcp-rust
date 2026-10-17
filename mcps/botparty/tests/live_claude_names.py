"""Check Claude /rename in an isolated terminal without calling a model.

Requires Claude Code, ncat, and an installed Botparty daemon. All session files are temporary.
"""
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

repo = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(repo / "mcps/botparty/integrations"))
from delivery import Party


def run():
    claude = shutil.which("claude")
    relay = shutil.which("ncat")
    binary = Path.home() / ".local/libexec/mcp/botpartyd"
    assert claude and relay and binary.exists(), "Install Claude Code, ncat, and Botparty first"
    with tempfile.TemporaryDirectory(prefix="botparty-claude-name-") as directory:
        root = Path(directory)
        config = root / "config"
        config.mkdir()
        (config / ".claude.json").write_text(json.dumps({
            "hasCompletedOnboarding": True, "theme": "dark",
            "projects": {directory: {"hasTrustDialogAccepted": True}},
        }))
        hook = repo / "mcps/botparty/integrations/claude.py"
        settings = {"hooks": {event: [{"hooks": [{"type": "command",
            "command": f'python3 "{hook}"'}]}]
            for event in ["SessionStart", "SessionEnd", "Stop", "UserPromptSubmit"]}}
        (root / "settings.json").write_text(json.dumps(settings))
        (root / "mcp.json").write_text(json.dumps({"mcpServers": {"botparty": {
            "command": relay, "args": ["-U", str(root / "mcp-botparty.sock")],
        }}}))
        env = dict(os.environ, CLAUDE_CONFIG_DIR=str(config), CODEX_HOME=str(root / "codex"),
                   XDG_RUNTIME_DIR=directory, XDG_DATA_HOME=directory,
                   ANTHROPIC_API_KEY="synthetic-unusable", ANTHROPIC_BASE_URL="http://127.0.0.1:1",
                   DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1", TERM="xterm-256color")
        daemon = subprocess.Popen([str(binary)], env=env, stdout=subprocess.DEVNULL, start_new_session=True)
        master, slave = pty.openpty()
        terminal = admin = None
        try:
            terminal = subprocess.Popen([claude, "--strict-mcp-config", "--mcp-config", str(root / "mcp.json"),
                "--settings", str(root / "settings.json"), "--dangerously-load-development-channels",
                "server:botparty", "--name", "Synthetic original Claude"], cwd=root, env=env,
                stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
            os.close(slave)

            def drain():
                while terminal.poll() is None:
                    if select.select([master], [], [], 0.2)[0]:
                        try:
                            os.read(master, 65536)
                        except OSError:
                            break
            threading.Thread(target=drain, daemon=True).start()
            # The default answer rejects the unusable test key. No model prompt is submitted.
            time.sleep(3)
            os.write(master, b"\r")
            admin = Party(root / "mcp-botparty-admin.sock")

            def await_name(name):
                for _ in range(60):
                    result = admin.rpc.call("resources/read", {"uri": "mcp://party", "_meta": admin.meta})
                    seats = json.loads(result["contents"][0]["text"])["here"]
                    assert all(seat["harness"] == "claude-code" for seat in seats), "Unexpected native session"
                    if len(seats) == 1 and seats[0]["name"] == name:
                        return seats[0]
                    time.sleep(0.25)
                raise AssertionError(f"Claude did not publish {name!r}")

            original = await_name("Synthetic original Claude")
            os.write(master, b"/rename Synthetic renamed Claude\r")
            renamed = await_name("Synthetic renamed Claude")
            assert renamed["seat"] == original["seat"]
            assert renamed["session_id"] == original["session_id"]
            print(f"Claude /rename: {original['name']} -> {renamed['name']}; Botparty seat {renamed['seat']} unchanged")
        finally:
            if admin:
                admin.close()
            for process in [terminal, daemon]:
                if process and process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    process.wait(timeout=5)
            os.close(master)


if __name__ == "__main__":
    run()
