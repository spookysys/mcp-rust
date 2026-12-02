#!/usr/bin/env python3
"""Join Claude Code sessions after user work starts and admit urgent messages at hooks."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys


def process(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[1]), fields[19]


def channel_enabled(args):
    if b"-p" in args or b"--print" in args or any(arg.startswith(b"--print=") for arg in args):
        return False
    for index, arg in enumerate(args):
        if arg == b"--dangerously-load-development-channels":
            values = []
            for value in args[index + 1:]:
                if value.startswith(b"-"):
                    break
                values.extend(value.split(b","))
            if b"server:botparty" in values:
                return True
        elif arg.startswith(b"--dangerously-load-development-channels="):
            if b"server:botparty" in arg.split(b"=", 1)[1].split(b","):
                return True
    return False


def parent_session():
    pid = os.getppid()
    for _ in range(12):
        parent, started = process(pid)
        args = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        name = Path(args[0].decode()).name if args else ""
        comm = Path(f"/proc/{pid}/comm").read_text().strip()
        if name == "claude" or comm.startswith("claude"):
            enabled = channel_enabled(args)
            return pid, started, enabled
        if parent in (0, pid):
            break
        pid = parent
    return None


def urgent(session, pid):
    script = Path(__file__).with_name("botparty-delivery.py")
    if not script.exists():
        script = Path(__file__).with_name("delivery.py")
    spec = importlib.util.spec_from_file_location("botparty_native", script)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    party = module.Party(Path(os.environ["XDG_RUNTIME_DIR"]) / "mcp-botparty-delivery.sock", timeout=2)
    try:
        return party.tool("claude_urgent", session_id=session, pid=pid)["text"]
    finally:
        party.close()


def task_started(event):
    if event.get("hook_event_name") != "UserPromptSubmit":
        return False
    prompt = event.get("prompt")
    if not isinstance(prompt, str):
        return False
    prompt = prompt.strip()
    # Native channel inputs have this envelope but no origin field in the hook payload.
    return bool(prompt) and not prompt.startswith('<channel source="')


def eligible(event):
    state = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local/state"))
    key = hashlib.sha256(event["session_id"].encode()).hexdigest()
    path = state / "mcp-botparty" / "claude-started" / key
    if task_started(event):
        path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        path.touch(mode=0o600, exist_ok=True)
    return path.is_file()


def turn_running(path, session, started):
    try:
        marker = json.loads(path.read_text())
    except (OSError, ValueError):
        return False
    return marker.get("session_id") == session and marker.get("started") == started and marker.get("busy") is True


def run(event):
    parent = parent_session()
    if parent is None:
        return {}
    pid, started, enabled = parent
    directory = Path(os.environ["XDG_RUNTIME_DIR"]) / "botparty-claude"
    directory.mkdir(mode=0o700, exist_ok=True)
    path = directory / f"{pid}.json"
    session = event["session_id"]
    kind = event["hook_event_name"]
    if kind == "SessionEnd":
        try:
            if json.loads(path.read_text()).get("session_id") == session:
                path.unlink()
        except FileNotFoundError:
            pass
        return {}
    if not enabled:
        return {}
    # The setup registers no PreToolUse hook. A session that started with an older setup still sends it.
    busy = kind in ("UserPromptSubmit", "PreToolUse", "PostToolUse")
    if kind == "SessionStart" and event.get("source") == "compact":
        # A compaction can occur in the middle of a turn, and that turn continues.
        busy = turn_running(path, session, started)
    # Drain before clearing busy, so the channel poll cannot also deliver these messages.
    text = ""
    if kind in ("PostToolUse", "Stop"):
        try:
            text = urgent(session, pid)
        except (OSError, RuntimeError, ValueError) as error:
            print(f"Botparty Claude delivery: {type(error).__name__}", file=sys.stderr)
    config = Path(os.environ.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude"))
    marker = {"session_id": session, "started": started, "channel": True, "eligible": eligible(event), "busy": busy or bool(text),
              "native_registry": str((config / "sessions" / f"{pid}.json").absolute())}
    temporary = path.with_suffix(f".{os.getpid()}.tmp")
    temporary.write_text(json.dumps(marker))
    temporary.chmod(0o600)
    temporary.replace(path)
    if text:
        if kind == "Stop":
            return {"decision": "block", "reason": text}
        return {"hookSpecificOutput": {"hookEventName": kind, "additionalContext": text}}
    return {}


if __name__ == "__main__":
    try:
        print(json.dumps(run(json.load(sys.stdin))))
    except (OSError, KeyError, ValueError, RuntimeError) as error:
        # A failed integration must not stop the user's tool or change an approval decision.
        print(f"Botparty Claude hook: {type(error).__name__}", file=sys.stderr)
        print("{}")
