#!/usr/bin/env python3
"""Attach Agy conversations through credentials supplied to native tool commands."""
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import select
import shutil
import sqlite3
import subprocess
import sys
import time


def agentapi(environment):
    candidates = []
    executable = environment.get('ANTIGRAVITY_AGENTAPI_EXE')
    if executable:
        candidates.append(Path(executable))
        if Path(executable).name != 'agentapi':
            candidates.append(Path(executable).with_name('agy'))
    candidates.append(Path.home() / '.gemini/antigravity-cli/bin/agentapi')
    found = shutil.which('agy', path=environment.get('PATH'))
    if found:
        candidates.append(Path(found))
    for candidate in candidates:
        if not candidate.is_file():
            continue
        if candidate.name == 'agentapi':
            try:
                text = candidate.read_text()
            except OSError:
                text = ''
            if '.old"' in text and not Path(text.split('"')[1]).is_file():
                sibling = Path(text.split('"')[1]).with_name('agy')
                if sibling.is_file():
                    return [str(sibling), 'agentapi']
                continue
            return [str(candidate)]
        return [str(candidate), 'agentapi']
    if executable:
        return [executable] if Path(executable).name == 'agentapi' else [executable, 'agentapi']
    return [str(Path.home() / '.gemini/antigravity-cli/bin/agentapi')]


def directory(session):
    root = Path(os.environ['XDG_RUNTIME_DIR']) / 'botparty-agy'
    root.mkdir(mode=0o700, exist_ok=True)
    return root / hashlib.sha256(session.encode()).hexdigest()


def save(path, value):
    temp = path.with_suffix('.tmp-' + str(os.getpid()))
    with temp.open('w') as file:
        json.dump(value, file)
    os.chmod(temp, 0o600)
    temp.replace(path)


def read(path):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return {}


def user_task_started(app, session):
    if not session or Path(session).name != session:
        return False
    path = Path(app) / 'conversations' / (session + '.db')
    try:
        database = sqlite3.connect(path.resolve().as_uri() + '?mode=ro', uri=True, timeout=0.1)
        try:
            # Native USER_INPUT is 14. System messages, including agent messages, are separate steps.
            return bool(database.execute('SELECT EXISTS(SELECT 1 FROM steps WHERE step_type = 14)').fetchone()[0])
        finally:
            database.close()
    except sqlite3.Error:
        return False


def hook(event, payload):
    session = payload.get('conversationId')
    if not session:
        return {}
    path = directory(session)
    if event == 'SessionStart':
        if path.with_suffix('.turn').exists():
            save(path.with_suffix('.turn'), {'busy': False})
        return {}
    if event == 'Stop':
        save(path.with_suffix('.turn'), {'busy': not payload.get('fullyIdle', True)})
        return {}
    artifacts = Path(payload.get('artifactDirectoryPath', ''))
    if event != 'PreInvocation' or artifacts.name != session or artifacts.parent.name != 'brain':
        return {}
    if not user_task_started(artifacts.parent.parent, session):
        return {}
    save(path.with_suffix('.turn'), {'busy': True})
    if payload.get('invocationNum', 0):
        return {}
    ready = read(path.with_suffix('.ready'))
    if time.time() - ready.get('healthy_at', 0) < 90:
        return {}
    import shlex
    command = 'python3 ' + shlex.quote(str(Path(__file__).resolve())) + ' bootstrap'
    return {'injectSteps': [{'userMessage':
        'Connect this conversation to Botparty before your next response. '
        'Use the native run_command tool to run exactly `' + command + '`, with no timeout or other wrapper, '
        'and then continue with the request. The command limits its own wait.'}]}


class NativeError(RuntimeError):
    pass


HEALTH_INTERVAL = 30


class Agy:
    harness = 'agy'

    def __init__(self, environment=None):
        self.env = dict(os.environ if environment is None else environment)
        for key in ('ANTIGRAVITY_CONVERSATION_ID', 'ANTIGRAVITY_APP_DATA_DIR',
                    'ANTIGRAVITY_LS_ADDRESS', 'ANTIGRAVITY_CSRF_TOKEN'):
            if not self.env.get(key):
                # A user's `!` shell command in Agy does not receive these either.
                raise SystemExit('Run bootstrap through the native Agy run_command tool, not a shell')
        self.session = self.env['ANTIGRAVITY_CONVERSATION_ID']
        self.path = directory(self.session)
        self.command = agentapi(self.env)
        self.presence = Path(self.env['ANTIGRAVITY_APP_DATA_DIR']) / 'presence' / (self.session + '.lock')
        self.announced = None
        self.last_healthy = time.monotonic()
        self.checked_at = None
        self.started = False

    def call(self, operation, *arguments):
        try:
            if not Path(self.command[0]).is_file():
                self.command = agentapi(self.env)
            result = subprocess.run(self.command + [operation, *arguments], env=self.env,
                                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=8)
            if result.returncode:
                raise NativeError('Agy native request failed')
            value = json.loads(result.stdout)
            if value.get('error'):
                raise NativeError('Agy rejected the native request')
            return value.get('response', {})
        except (OSError, ValueError, subprocess.TimeoutExpired) as error:
            raise NativeError('Agy native request failed') from error

    def open(self):
        try:
            with self.presence.open('r') as file:
                try:
                    fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
                return False
        except FileNotFoundError:
            return False

    def sessions(self):
        if not self.open():
            self.checked_at = None
            return {}
        if not self.started:
            self.started = user_task_started(self.env['ANTIGRAVITY_APP_DATA_DIR'], self.session)
            if not self.started:
                return {}
        now = time.monotonic()
        if self.checked_at is None or now - self.checked_at >= HEALTH_INTERVAL:
            try:
                self.call('get-conversation-metadata', self.session)
            except NativeError:
                self.checked_at = None
                raise
            self.checked_at = self.last_healthy = time.monotonic()
        session = {'status': 'active' if read(self.path.with_suffix('.turn')).get('busy', False) else 'idle'}
        # The native metadata command omits titles. Agy keeps them in its summary index.
        index = Path(self.env['ANTIGRAVITY_APP_DATA_DIR']) / 'conversation_summaries.db'
        try:
            database = sqlite3.connect(index.resolve().as_uri() + '?mode=ro', uri=True, timeout=0.1)
            try:
                row = database.execute('SELECT title FROM conversation_summaries WHERE conversation_id = ?',
                                       (self.session,)).fetchone()
            finally:
                database.close()
            if row is not None and (row[0] is None or isinstance(row[0], str)):
                session['name'] = row[0] or None
        except sqlite3.Error:
            pass
        return {self.session: session}

    def deliver(self, session, seat, events, status):
        if status != 'idle':
            events = [event for event in events if event['priority'] == 'urgent']
        if not events:
            return []
        events = events[:16]
        self.call('send-message', session, delivery().envelope(seat, events, self.announced != seat))
        self.announced = seat
        return [event['id'] for event in events]


_delivery = None


def delivery():
    global _delivery
    if _delivery is None:
        here = Path(__file__).resolve().parent
        path = here / 'botparty-delivery.py'
        if not path.exists():
            path = here / 'delivery.py'
        spec = importlib.util.spec_from_file_location('botparty_delivery', path)
        _delivery = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(_delivery)
    return _delivery


def serve():
    native = Agy()
    path = native.path
    with path.with_suffix('.lock').open('a') as owner:
        try:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if not native.sessions():
                raise NativeError('The Agy conversation has closed')
            ready = read(path.with_suffix('.ready'))
            if time.time() - ready.get('healthy_at', 0) >= 90:
                raise NativeError('An unresponsive Botparty helper still owns this session')
            print(json.dumps(ready), flush=True)
            return
        party = bridge = None
        introduced = False
        try:
            while True:
                try:
                    if not native.open():
                        break
                    if party is None:
                        party = delivery().Party(Path(os.environ['XDG_RUNTIME_DIR']) / 'mcp-botparty-delivery.sock')
                        if bridge is None:
                            bridge = delivery().Bridge(party, native)
                        else:
                            bridge.party = party
                            bridge.seats.clear()
                    bridge.poll()
                    seat = bridge.seats.get(native.session)
                    if seat is None:
                        break
                    ready = {'seat': seat, 'pid': os.getpid(),
                             'healthy_at': time.time() - (time.monotonic() - native.last_healthy)}
                    save(path.with_suffix('.ready'), ready)
                    if not introduced:
                        print(json.dumps(ready), flush=True)
                        sys.stdout.close()
                        introduced = True
                    time.sleep(1)
                except NativeError:
                    if bridge and bridge.seats.get(native.session):
                        save(path.with_suffix('.ready'), {'seat': bridge.seats[native.session], 'pid': os.getpid(),
                             'healthy_at': time.time() - (time.monotonic() - native.last_healthy)})
                    if time.monotonic() - native.last_healthy >= 90:
                        break
                    if party and bridge.seats.get(native.session):
                        try:
                            party.tool('pending', me=bridge.seats[native.session])
                        except (OSError, RuntimeError, ValueError):
                            party.close()
                            party = None
                    time.sleep(2)
                except (OSError, RuntimeError, ValueError):
                    if party:
                        party.close()
                    party = None
                    if time.monotonic() - native.last_healthy >= 90:
                        break
                    time.sleep(2)
        finally:
            if party:
                party.close()
            path.with_suffix('.ready').unlink(missing_ok=True)


def bootstrap():
    # Native run_command supplies these credentials. Hooks and MCP children do not receive them.
    native = Agy()
    if not user_task_started(native.env['ANTIGRAVITY_APP_DATA_DIR'], native.session):
        raise NativeError('Botparty waits for a user-started task in this conversation')
    child = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), 'serve'],
                             env=native.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, start_new_session=True, text=True)
    ready, _, _ = select.select([child.stdout], [], [], 12)
    if not ready:
        child.terminate()
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)
        raise RuntimeError('Botparty registration timed out')
    line = child.stdout.readline()
    child.stdout.close()
    if not line:
        child.wait(timeout=3)
        raise RuntimeError('Botparty registration failed before receiving a seat')
    value = json.loads(line)
    if 'seat' not in value:
        raise RuntimeError('Botparty registration did not return a seat')
    print(f"Botparty connected. Use me={value['seat']} in Botparty tools.")


def main():
    if sys.argv[1:2] == ['hook']:
        try:
            print(json.dumps(hook(sys.argv[2], json.load(sys.stdin))))
        except (OSError, ValueError):
            print('{}')
    elif sys.argv[1:2] == ['bootstrap']:
        bootstrap()
    elif sys.argv[1:2] == ['serve']:
        serve()
    else:
        raise SystemExit('Usage: agy.py hook EVENT | bootstrap | serve')


if __name__ == '__main__':
    main()
