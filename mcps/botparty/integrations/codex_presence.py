#!/usr/bin/env python3
"""Run stock Codex through a local connection that records session presence only."""
import asyncio
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

from websockets.asyncio.client import unix_connect
from websockets.asyncio.server import unix_serve


def process_start(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
    except (OSError, IndexError):
        return None


def presence_root():
    return Path(os.environ["XDG_RUNTIME_DIR"]) / "botparty-codex"


def attached_threads(native_path, root=None):
    """Require a live owner, a recent protocol round trip, and the same native server."""
    result = set()
    for path in (root or presence_root()).glob("*/presence.json"):
        try:
            metadata = path.lstat()
            if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid() or path.parent.is_symlink():
                continue
            value = json.loads(path.read_text())
            age = time.monotonic() - value["checked"]
            if not 0 <= age < 90 or value["native"] != str(Path(native_path).resolve()):
                continue
            if not isinstance(value["start"], str) or process_start(value["pid"]) != value["start"]:
                continue
            result.update(x for x in value["threads"] if isinstance(x, str))
        except (OSError, ValueError, KeyError, TypeError):
            continue
    return result


class Sessions:
    """Observe lifecycle fields. Never retain request bodies or conversation content."""
    def __init__(self):
        self.pending = {}
        self.threads = set()

    def request(self, raw):
        try:
            data = json.loads(raw)
            method = data.get("method")
            if method in ("thread/start", "thread/resume", "thread/fork", "thread/unsubscribe") and "id" in data:
                self.pending[data["id"]] = (method, data.get("params", {}).get("threadId"))
        except (ValueError, TypeError, AttributeError):
            pass

    def response(self, raw):
        try:
            data = json.loads(raw)
            if ("result" not in data and "error" not in data) or "id" not in data or data["id"] not in self.pending:
                return
            method, thread_id = self.pending.pop(data["id"])
            if "error" in data:
                return
            result = data.get("result", {})
            if method == "thread/unsubscribe":
                self.threads.discard(thread_id)
                return
            thread = result.get("thread", {})
            source = thread.get("source")
            if thread.get("ephemeral") or isinstance(source, dict) and "subAgent" in source:
                return
            if isinstance(thread.get("id"), str):
                self.threads.add(thread["id"])
        except (ValueError, TypeError, AttributeError):
            pass


class Lease:
    def __init__(self, directory, native):
        self.path = directory / "presence.json"
        self.native = str(Path(native).resolve())
        self.pid = os.getpid()
        self.start = process_start(self.pid)
        self.checked = 0

    def write(self, sessions):
        value = {"pid": self.pid, "start": self.start, "native": self.native,
                 "checked": self.checked, "threads": sorted(sessions.threads)}
        temporary = self.path.with_suffix(".tmp")
        temporary.write_text(json.dumps(value))
        temporary.replace(self.path)

    def remove(self):
        self.path.unlink(missing_ok=True)


async def relay(frontend, native, directory):
    sessions = Sessions()
    lease = Lease(directory, native)
    try:
        async with unix_connect(str(native), uri="ws://localhost/", max_size=None,
                                compression=None, ping_interval=30, ping_timeout=90) as upstream:
            async def forward(source, destination, observe):
                async for raw in source:
                    observe(raw)
                    lease.write(sessions)
                    await destination.send(raw)

            async def health():
                while True:
                    # Both peers must answer. An idle model still answers protocol pings.
                    replies = await asyncio.gather(frontend.ping(), upstream.ping())
                    await asyncio.wait_for(asyncio.gather(*replies), timeout=85)
                    lease.checked = time.monotonic()
                    lease.write(sessions)
                    await asyncio.sleep(30)

            tasks = [asyncio.create_task(forward(frontend, upstream, sessions.request)),
                     asyncio.create_task(forward(upstream, frontend, sessions.response)),
                     asyncio.create_task(health())]
            try:
                await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
    except Exception:
        # Protocol payloads can contain private content. Do not print exception details.
        print("Botparty: the Codex connection closed.", file=sys.stderr)
    finally:
        lease.remove()
        await frontend.close()


async def launch(binary, arguments, native):
    root = presence_root()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="p-", dir=root) as name:
        directory = Path(name)
        endpoint = directory / "c.sock"
        # One TUI owns this endpoint. Reconnects must not share or overwrite its lease.
        lock = asyncio.Lock()
        async def connected(frontend):
            async with lock:
                await relay(frontend, native, directory)
        async with unix_serve(connected, str(endpoint), max_size=None, compression=None,
                              ping_interval=30, ping_timeout=90):
            child = await asyncio.create_subprocess_exec(binary, "--remote", "unix://" + str(endpoint), *arguments)
            loop = asyncio.get_running_loop()
            for sig in (signal.SIGTERM, signal.SIGHUP):
                loop.add_signal_handler(sig, lambda s=sig: child.send_signal(s) if child.returncode is None else None)
            try:
                return await child.wait()
            finally:
                if child.returncode is None:
                    child.terminate()
                    try:
                        await asyncio.wait_for(child.wait(), 5)
                    except asyncio.TimeoutError:
                        child.kill()
                        await child.wait()


def main():
    arguments = sys.argv[1:]
    if any(x == "--no-daemon" or x == "--remote" or x.startswith("--remote=") for x in arguments):
        raise SystemExit("botparty-codex uses the local shared server; omit --remote and --no-daemon.")
    binary = os.environ.get("BOTPARTY_CODEX_BINARY") or shutil.which("codex")
    if not binary:
        raise SystemExit("Install Codex before you run botparty-codex.")
    home = Path(os.environ.get("CODEX_HOME", str(Path.home() / ".codex")))
    native = home / "app-server-control/app-server-control.sock"
    # Use the stock daemon manager. It handles existing instances and socket ownership.
    subprocess.run([binary, "app-server", "daemon", "start"], check=True, timeout=30,
                   stdout=subprocess.DEVNULL)
    try:
        return asyncio.run(launch(binary, arguments, native))
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())
