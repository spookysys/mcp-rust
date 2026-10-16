#!/usr/bin/env python3
"""Exercise Agy delivery in a synthetic terminal session.

This optional test uses the configured Agy model and requires pexpect.
It permits only its two exact test commands and removes those permissions afterward.
It reports only completion markers. It does not retain model reasoning.
Run after cargo build -p botparty, with a 180-second watchdog.
"""
import os, json, sys, tempfile, subprocess, time, re, shlex
import pexpect
from pathlib import Path
REPO = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(REPO / 'mcps/botparty/integrations'))
from delivery import Party
SOURCE = REPO / 'mcps/botparty/integrations/agy.py'
settings = Path.home() / '.gemini/antigravity-cli/settings.json'
root = Path(tempfile.mkdtemp(prefix='agy-live-'))
(root / '.agents').mkdir()
hooks = {event: [{'type': 'command', 'command': f'python3 {shlex.quote(str(SOURCE))} hook {event}', 'timeout': 10}] for event in ['SessionStart', 'PreInvocation', 'Stop']}
(root / '.agents/hooks.json').write_text(json.dumps({'botparty-test': hooks}))
runtime = root / 'runtime'
runtime.mkdir()
env = dict(os.environ, XDG_RUNTIME_DIR=str(runtime))
command = f'python3 {shlex.quote(str(SOURCE))} bootstrap'
rule = f'command({command})'
sleeper = root / 'sleep.py'
sleeper.write_text('from pathlib import Path\nimport time\nPath("started").touch()\ntime.sleep(12)\nPath("finished").touch()\n')
sleepcommand = f'python3 {shlex.quote(str(sleeper))}'
rules = [rule, f'command({sleepcommand})']
v = json.loads(settings.read_text())
added = [r for r in rules if r not in v['permissions']['allow']]

def save(v):
    t = settings.with_suffix('.test-' + str(os.getpid()) + '.tmp')
    t.write_text(json.dumps(v, indent=2) + '\n')
    os.chmod(t, 384)
    t.replace(settings)
daemon = agent = sender = None
try:
    if added:
        v['permissions']['allow'].extend(added)
        save(v)
    daemon = subprocess.Popen([str(REPO / 'target/debug/botpartyd')], env=dict(env, XDG_DATA_HOME=str(root / 'data')), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        if (runtime / 'mcp-botparty-admin.sock').exists():
            break
        time.sleep(0.1)
    sender = Party(runtime / 'mcp-botparty-admin.sock')
    agent = pexpect.spawn('agy', ['--effort', 'low'], cwd=str(root), env=env, encoding='utf-8', timeout=60, dimensions=(40, 160))
    time.sleep(3)
    try:
        start = agent.read_nonblocking(100000, timeout=1)
        if 'Do you trust' in start:
            agent.send('\r')
            time.sleep(3)
    except pexpect.TIMEOUT:
        pass
    agent.send('Synthetic Botparty test. Do not read files. Run exactly ' + command + ' using native run_command. Then say BP_READY. For later BP_AGY test phrases, reply with the phrase only in this conversation, not with Botparty tools.\r')
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if list((runtime / 'botparty-agy').glob('*.ready')) and any((json.loads(p.read_text()).get('busy') is False for p in (runtime / 'botparty-agy').glob('*.turn'))):
            break
        try:
            text = agent.read_nonblocking(100000, timeout=1)
        except pexpect.TIMEOUT:
            pass
    else:
        raise RuntimeError('interactive bootstrap timeout')
    print('INTERACTIVE READY', flush=True)
    print(sender.rpc.call('tools/call', {'_meta': sender.meta, 'name': 'human_say', 'arguments': {'text': 'BP_AGY_IDLE. Reply with BP_AGY_IDLE only.', 'priority': 'normal'}}), flush=True)
    deadline = time.monotonic() + 35
    got = False
    while time.monotonic() < deadline:
        try:
            text = agent.read_nonblocking(100000, timeout=1)
            clean = re.sub('\\x1b\\[[0-?]*[ -/]*[@-~]', '', text)
            if re.search('(?m)^  BP_AGY_IDLE\\s*$', clean):
                print('INTERACTIVE IDLE REPLY', flush=True)
                got = True
                break
        except pexpect.TIMEOUT:
            pass
    assert got, 'No native idle response appeared'
    print('idle observed', got, flush=True)
    agent.send('Run exactly ' + sleepcommand + ' using run_command. Do not read files. Wait for it to finish, then say BP_TOOL_FINISHED.\r')
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline and (not (root / 'started').exists()):
        try:
            agent.read_nonblocking(100000, timeout=1)
        except pexpect.TIMEOUT:
            pass
    if not (root / 'started').exists():
        raise RuntimeError('busy tool did not start')
    print('BUSY TOOL STARTED', flush=True)
    print(sender.rpc.call('tools/call', {'_meta': sender.meta, 'name': 'human_say', 'arguments': {'text': 'BP_AGY_URGENT. After the running tool completes, reply BP_URGENT_ACCEPTED.', 'priority': 'urgent'}}), flush=True)
    deadline = time.monotonic() + 90
    replied = False
    while time.monotonic() < deadline:
        try:
            text = agent.read_nonblocking(100000, timeout=1)
            clean = re.sub('\\x1b\\[[0-?]*[ -/]*[@-~]', '', text)
            if re.search('(?m)^  (?:BP_TOOL_FINISHED )?BP_URGENT_ACCEPTED\\s*$', clean):
                assert (root / 'finished').exists(), 'Urgent reply arrived before tool completion'
                replied = True
                break
        except pexpect.TIMEOUT:
            pass
    assert (root / 'finished').exists(), 'Urgent delivery cancelled the native tool'
    assert replied, 'No urgent model reply appeared'
    print('BUSY TOOL FINISHED BEFORE URGENT REPLY', True, flush=True)
finally:
    try:
        if agent:
            agent.close(force=True)
        if sender:
            sender.close()
        if daemon:
            daemon.terminate()
            try:
                daemon.wait(timeout=3)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait(timeout=3)
        deadline = time.monotonic() + 10
        while list((runtime / 'botparty-agy').glob('*.ready')) and time.monotonic() < deadline:
            time.sleep(0.1)
        assert not list((runtime / 'botparty-agy').glob('*.ready')), 'Helper did not detach'
        print('HELPER DETACHED', True, flush=True)
    finally:
        v = json.loads(settings.read_text())
        v['permissions']['allow'] = [x for x in v['permissions']['allow'] if x not in added]
        v['trustedWorkspaces'] = [x for x in v.get('trustedWorkspaces', []) if x != str(root)]
        save(v)
        print('test artifacts', root, flush=True)
