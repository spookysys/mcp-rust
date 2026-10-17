"""Exercise task admission and idle delivery through a real OpenCode terminal and an isolated Botparty daemon.

This optional test calls the configured OpenCode model, unless --names-only is set.
It deletes its synthetic session.
"""
import json
import os
import pty
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
repo = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(repo / 'mcps/botparty/integrations'))
from delivery import Party
root = tempfile.TemporaryDirectory(prefix='botparty-tui-live-')
with socket.socket() as reservation:
    reservation.bind(('127.0.0.1', 0))
    port = reservation.getsockname()[1]
url = f'http://127.0.0.1:{port}'
env = dict(os.environ, OPENCODE_PASSWORD=secrets.token_hex(24), OPENCODE_CONFIG_CONTENT=json.dumps({'plugins': [str(repo / 'mcps/botparty/integrations/opencode')]}), XDG_RUNTIME_DIR=root.name, CODEX_HOME=str(Path(root.name) / 'codex'), OPENCODE_CLI_CONFIG_CONTENT=json.dumps({'plugins': [str(repo / 'mcps/botparty/integrations/opencode')]}))
daemon = subprocess.Popen([str(repo / 'target/debug/botpartyd')], env=dict(env, XDG_DATA_HOME=root.name), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
server = subprocess.Popen(['opencode', 'serve', '--hostname', '127.0.0.1', '--port', str(port)], env=env, cwd=root.name, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

def api(method, data=None, session=None):
    args = ['opencode', 'api', '--server', url] + (method if isinstance(method, list) else [method])
    if data is not None:
        args += ['--data', json.dumps(data)]
    if session:
        args += ['--param', 'sessionID=' + session]
    q = subprocess.run(args, env=env, capture_output=True, text=True, timeout=10)
    if q.returncode:
        raise RuntimeError(q.stderr[:150])
    return json.loads(q.stdout) if q.stdout.strip() else {}
sid = None
p = None
admin = None
try:
    for _ in range(20):
        try:
            sid = api('session.create', {'title': 'Synthetic Botparty terminal test', 'permissions': [{'action': '*', 'resource': '*', 'effect': 'deny'}]})['data']['id']
            break
        except RuntimeError as e:
            last_error = str(e)
            time.sleep(0.5)
    assert sid, last_error
    master, slave = pty.openpty()
    p = subprocess.Popen(['opencode', '--server', url, '--session', sid, root.name], env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)

    def drain():
        while p.poll() is None:
            if select.select([master], [], [], 0.2)[0]:
                try:
                    os.read(master, 65536)
                except OSError:
                    break
    threading.Thread(target=drain, daemon=True).start()
    admin = Party(Path(root.name) / 'mcp-botparty-admin.sock')

    def roster():
        result = admin.rpc.call('resources/read', {'uri': 'mcp://party', '_meta': admin.meta})
        data = json.loads(result['contents'][0]['text'])
        return data['here']
    time.sleep(3)
    assert not any(s.get('session_id') == sid for s in roster()), 'Empty terminal joined'
    print('Empty terminal stays outside Botparty', flush=True)
    p.terminate()
    p.wait(timeout=5)
    # Import a synthetic completed user task through the native API. No model call is required.
    snapshot = api(['GET', '/api/experimental/session/' + sid + '/export'])['data']
    api('session.remove', session=sid)
    snapshot['messages'] = [{'id': 'msg_synthetic_botparty_task', 'type': 'user',
                             'time': {'created': int(time.time() * 1000)}, 'text': 'Synthetic completed task'}]
    api(['POST', '/api/experimental/session/import'], snapshot)
    master, slave = pty.openpty()
    p = subprocess.Popen(['opencode', '--server', url, '--session', sid, root.name], env=env,
                         stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)
    threading.Thread(target=drain, daemon=True).start()
    for _ in range(20):
        seats = roster()
        if any((s.get('session_id') == sid for s in seats)):
            break
        time.sleep(1)
    else:
        raise RuntimeError('Started idle terminal did not join')
    print('Completed user task joins while idle', flush=True)
    if '--names-only' in sys.argv:
        seat = next(s for s in roster() if s.get('session_id') == sid)
        assert seat['name'] == 'Synthetic Botparty terminal test', seat
        api('session.update', {'title': 'Synthetic renamed terminal'}, session=sid)
        for _ in range(15):
            renamed = next((s for s in roster() if s.get('session_id') == sid), None)
            if renamed and renamed['name'] == 'Synthetic renamed terminal':
                break
            time.sleep(1)
        assert renamed['name'] == 'Synthetic renamed terminal', renamed
        assert renamed['seat'] == seat['seat']
        print('OpenCode: Synthetic renamed terminal; Botparty: Synthetic renamed terminal; same seat', flush=True)
    else:
        result = admin.rpc.call('tools/call', {'_meta': admin.meta, 'name': 'human_say', 'arguments': {'text': 'Synthetic integration test. Reply with BP_TERMINAL_942 in this conversation. Do not call tools.'}})
        if result.get('isError'):
            raise RuntimeError(result['content'][0]['text'])
        for _ in range(60):
            time.sleep(1)
            messages = api('session.context', session=sid).get('data', [])
            if any((m.get('type') == 'assistant' and any((c.get('type') == 'text' and 'BP_TERMINAL_942' in c.get('text', '') for c in m.get('content', []))) for m in messages)):
                break
        else:
            raise RuntimeError('Model did not receive message')
        print('Idle model received the message and replied', flush=True)
    p.terminate()
    p.wait(timeout=5)
    time.sleep(1)
    assert not any((s.get('session_id') == sid for s in roster())), 'Seat remains after terminal exit'
    print('Terminal exit removed its seat', flush=True)
finally:
    if p and p.poll() is None:
        p.terminate()
        p.wait(timeout=5)
    if p:
        os.close(master)
    if admin:
        admin.rpc.close()
    try:
        if sid:
            api('session.remove', session=sid)
    finally:
        server.terminate()
        server.wait(timeout=5)
        daemon.terminate()
        daemon.wait(timeout=5)
        root.cleanup()
