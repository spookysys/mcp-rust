#!/usr/bin/env python3
"""Verify native Agy renames without model requests.

Requires pexpect and a built Botparty daemon. Agy uses its normal local profile.
The test restores temporary workspace trust and deletes its synthetic session.
Native health and prior user-task admission use fixtures; no native credentials are needed.
"""
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid

import pexpect

REPO = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(REPO / 'mcps/botparty/integrations'))
from agy import Agy, save
from delivery import Bridge, Party


def stop_group(pid):
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        try:
            os.killpg(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.1)
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def main():
    root = Path(tempfile.mkdtemp(prefix='agy-name-test-'))
    runtime = root / 'runtime'
    runtime.mkdir()
    (root / 'codex').mkdir()
    app = Path.home() / '.gemini/antigravity-cli'
    settings = app / 'settings.json'
    index = app / 'conversation_summaries.db'
    first = 'BP_NAME_' + uuid.uuid4().hex
    second = first + '_RENAMED'
    original_env = dict(os.environ)
    agent = daemon = party = observer = None
    session = None

    def drain(seconds):
        output = ''
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            try:
                output += agent.read_nonblocking(100000, timeout=0.2)
            except pexpect.TIMEOUT:
                pass
        return re.sub(r'\x1b\[[0-?]*[ -/]*[@-~]', '', output)

    def find_title(title):
        with sqlite3.connect(index.as_uri() + '?mode=ro', uri=True, timeout=1) as db:
            return db.execute('SELECT conversation_id FROM conversation_summaries WHERE title = ?',
                              (title,)).fetchone()

    def wait_title(title):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            row = find_title(title)
            if row:
                return row[0]
            drain(0.2)
        raise AssertionError('Synthetic native title did not reach the summary index')

    def assert_roster(seat, title):
        params = {'name': 'roster', 'arguments': {'me': seat}}
        if observer.meta:
            params['_meta'] = observer.meta
        result = observer.rpc.call('tools/call', params)
        assert not result.get('isError'), 'Botparty roster failed'
        text = '\n'.join(item.get('text', '') for item in result.get('content', []))
        assert f'seat {seat} (you)  agy  "{title}"' in text, 'Botparty name differs from native title'
        assert len(re.findall(r'^seat \d+', text, re.MULTILINE)) == 1, 'Synthetic room has extra seats'

    try:
        agent = pexpect.spawn('agy', ['--log-file', str(root / 'agy.log')], cwd=str(root), env=original_env,
                              encoding='utf-8', timeout=1, dimensions=(40, 160))
        assert os.getpgid(agent.pid) == agent.pid, 'Synthetic Agy does not own its process group'
        screen = drain(8)
        if 'Do you trust' in screen:
            agent.send('y\r')
            drain(8)
        agent.send('/new\r')
        drain(3)
        agent.send('/rename ' + first + '\r')
        session = wait_title(first)
        uuid.UUID(session)
        print('NATIVE NAME STORED:', first, flush=True)

        os.environ['XDG_RUNTIME_DIR'] = str(runtime)
        native = Agy(dict(original_env, XDG_RUNTIME_DIR=str(runtime),
                          ANTIGRAVITY_APP_DATA_DIR=str(app), ANTIGRAVITY_CONVERSATION_ID=session,
                          ANTIGRAVITY_LS_ADDRESS='synthetic-unused', ANTIGRAVITY_CSRF_TOKEN='synthetic-unused'))
        def health(operation, *args):
            assert operation == 'get-conversation-metadata' and args == (session,)
            return {}
        native.call = health
        save(native.path.with_suffix('.turn'), {'busy': False})
        assert native.sessions() == {}, 'An empty renamed conversation must not join'
        # Admission has separate SQLite fixtures. Keep this native name test free of model requests.
        native.started = True
        assert native.sessions()[session] == {'status': 'idle', 'name': first}
        daemon = subprocess.Popen([str(REPO / 'target/debug/botpartyd')],
                                  env=dict(original_env, XDG_RUNTIME_DIR=str(runtime),
                                           XDG_DATA_HOME=str(root / 'data'), CODEX_HOME=str(root / 'codex')),
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        deadline = time.monotonic() + 10
        while not (runtime / 'mcp-botparty-delivery.sock').exists():
            assert daemon.poll() is None and time.monotonic() < deadline, 'Synthetic daemon did not start'
            time.sleep(0.1)
        party = Party(runtime / 'mcp-botparty-delivery.sock')
        observer = Party(runtime / 'mcp-botparty.sock')
        bridge = Bridge(party, native)
        bridge.poll()
        seat = bridge.seats[session]
        assert_roster(seat, first)
        agent.send('/rename ' + second + '\r')
        assert wait_title(second) == session, 'Rename changed native identity'
        bridge.poll()
        assert bridge.seats[session] == seat, 'Rename changed Botparty identity'
        assert_roster(seat, second)
        print(f'BOTPARTY SEAT {seat}: {first} -> {second}', flush=True)
    finally:
        if observer:
            observer.close()
        if party:
            party.close()
        if agent:
            stop_group(agent.pid)
            agent.close(force=True)
        if daemon:
            stop_group(daemon.pid)
            daemon.wait(timeout=3)
        if session is None:
            for title in (first, second):
                row = find_title(title)
                if row:
                    session = row[0]
                    break
        if session:
            uuid.UUID(session)
            with sqlite3.connect(index, timeout=2) as db:
                db.execute('DELETE FROM conversation_summaries WHERE conversation_id = ?', (session,))
            for path in list(app.rglob(session + '*')):
                if path.name != session and not path.name.startswith(session + '.'):
                    continue
                if path.is_symlink():
                    path.unlink()
                elif path.is_dir():
                    shutil.rmtree(path)
                else:
                    path.unlink(missing_ok=True)
        value = json.loads(settings.read_text())
        trusted = value.get('trustedWorkspaces', [])
        if str(root) in trusted:
            value['trustedWorkspaces'] = [path for path in trusted if path != str(root)]
            save(settings, value)
        if 'XDG_RUNTIME_DIR' in original_env:
            os.environ['XDG_RUNTIME_DIR'] = original_env['XDG_RUNTIME_DIR']
        else:
            os.environ.pop('XDG_RUNTIME_DIR', None)
        shutil.rmtree(root)
        print('SYNTHETIC SESSION AND TEMPORARY TRUST REMOVED', flush=True)


if __name__ == '__main__':
    main()
