"""Agy admission, presence, and timeout requirements without a live model."""
import contextlib
import fcntl
import io
import json
import os
import sqlite3
from pathlib import Path
import tempfile
import types
import unittest
from unittest.mock import patch

import agy


class IntegrationTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.env = patch.dict(os.environ, {'XDG_RUNTIME_DIR': self.temp.name})
        self.env.start()
        self.addCleanup(self.env.stop)

    def native(self):
        env = dict(os.environ, ANTIGRAVITY_CONVERSATION_ID='synthetic',
                   ANTIGRAVITY_LS_ADDRESS='127.0.0.1:1', ANTIGRAVITY_CSRF_TOKEN='test-only',
                   ANTIGRAVITY_APP_DATA_DIR=self.temp.name)
        return agy.Agy(env)

    def steps(self, *kinds):
        directory = Path(self.temp.name) / 'conversations'
        directory.mkdir(exist_ok=True)
        with contextlib.closing(sqlite3.connect(directory / 'synthetic.db')) as database:
            with database:
                database.execute('CREATE TABLE IF NOT EXISTS steps (step_type INTEGER)')
                database.executemany('INSERT INTO steps VALUES (?)', [(kind,) for kind in kinds])

    def payload(self):
        return {'conversationId': 'synthetic',
                'artifactDirectoryPath': str(Path(self.temp.name) / 'brain/synthetic')}

    def test_hook_waits_for_user_task_then_requests_bootstrap(self):
        payload = self.payload()
        self.assertEqual({}, agy.hook('SessionStart', payload))
        self.assertEqual({}, agy.hook('PreInvocation', payload))
        self.steps(101, 90)
        self.assertEqual({}, agy.hook('PreInvocation', payload))
        self.steps(14)
        self.assertEqual({}, agy.hook('SessionStart', payload))
        result = agy.hook('PreInvocation', payload)
        self.assertIn('native run_command', result['injectSteps'][0]['userMessage'])
        self.assertEqual({}, agy.hook('PreInvocation', dict(payload, invocationNum=1)))
        path = agy.directory('synthetic')
        agy.save(path.with_suffix('.ready'), {'healthy_at': agy.time.time(), 'seat': 7})
        self.assertEqual({}, agy.hook('PreInvocation', payload))
        self.assertTrue(agy.read(path.with_suffix('.turn'))['busy'])
        self.assertEqual({}, agy.hook('Stop', payload))
        self.assertFalse(agy.read(path.with_suffix('.turn'))['busy'])
        self.assertEqual({}, agy.hook('Stop', dict(payload, fullyIdle=False)))
        self.assertTrue(agy.read(path.with_suffix('.turn'))['busy'])

    def test_agentapi_falls_back_from_unlinked_old_binary(self):
        binary = Path(self.temp.name) / 'agy'
        binary.write_text('#!/bin/sh\n')
        stale = Path(self.temp.name) / 'agy.123.old'
        env = dict(os.environ, ANTIGRAVITY_CONVERSATION_ID='synthetic',
                   ANTIGRAVITY_LS_ADDRESS='127.0.0.1:1', ANTIGRAVITY_CSRF_TOKEN='test-only',
                   ANTIGRAVITY_APP_DATA_DIR=self.temp.name, ANTIGRAVITY_AGENTAPI_EXE=str(stale))
        native = agy.Agy(env)
        self.assertEqual([str(binary), 'agentapi'], native.command)

    def test_bootstrap_refuses_session_without_user_task(self):
        with patch.object(agy, 'Agy', return_value=self.native()), patch.object(agy.subprocess, 'Popen') as spawn:
            with self.assertRaisesRegex(agy.NativeError, 'user-started task'):
                agy.bootstrap()
            spawn.assert_not_called()

    def test_native_polling_admits_user_task_and_keeps_idle_session(self):
        native = self.native()
        self.steps(101)
        with patch.object(native, 'open', return_value=True), patch.object(native, 'call', return_value={}) as call:
            self.assertEqual({}, native.sessions())
            call.assert_not_called()
            self.steps(14)
            self.assertEqual({'synthetic': {'status': 'idle'}}, native.sessions())
            with patch.object(agy, 'user_task_started', side_effect=AssertionError('Must retain admission')):
                self.assertEqual({'synthetic': {'status': 'idle'}}, native.sessions())
            resumed = self.native()
            with patch.object(resumed, 'open', return_value=True), patch.object(resumed, 'call', return_value={}):
                self.assertEqual({'synthetic': {'status': 'idle'}}, resumed.sessions())

    def test_native_credentials_stay_in_the_inherited_environment(self):
        native = self.native()
        result = type('Result', (), {'returncode': 0, 'stdout': '{"response": {}}'})()
        with patch.object(agy.subprocess, 'run', return_value=result) as run:
            native.call('get-conversation-metadata', 'synthetic')
        self.assertNotIn('test-only', run.call_args.args[0])
        self.assertEqual('test-only', run.call_args.kwargs['env']['ANTIGRAVITY_CSRF_TOKEN'])
        self.assertEqual(8, run.call_args.kwargs['timeout'])

    def test_presence_requires_native_lock_and_protocol_response(self):
        native = self.native()
        self.steps(14)
        native.presence.parent.mkdir()
        native.presence.touch()
        self.assertEqual({}, native.sessions())
        with native.presence.open('r') as owner:
            fcntl.flock(owner, fcntl.LOCK_EX)
            with patch.object(native, 'call', return_value={}) as call:
                self.assertEqual({'synthetic': {'status': 'idle'}}, native.sessions())
                self.assertEqual({'synthetic': {'status': 'idle'}}, native.sessions())
                call.assert_called_once_with('get-conversation-metadata', 'synthetic')
            native.checked_at -= agy.HEALTH_INTERVAL
            with patch.object(native, 'call', side_effect=agy.NativeError('offline')) as call:
                with self.assertRaises(agy.NativeError):
                    native.sessions()
                with self.assertRaises(agy.NativeError):
                    native.sessions()
                self.assertEqual(2, call.call_count)
        self.assertFalse(native.open())

    def test_idle_session_name_follows_summary_index(self):
        native = self.native()
        self.steps(14)
        index = Path(self.temp.name) / 'conversation_summaries.db'
        database = sqlite3.connect(index)
        self.addCleanup(database.close)
        database.execute('CREATE TABLE conversation_summaries (conversation_id TEXT, title TEXT)')
        database.execute('INSERT INTO conversation_summaries VALUES (?, ?)', ('synthetic', 'First name'))
        database.commit()
        agy.save(native.path.with_suffix('.turn'), {'busy': False})
        with patch.object(native, 'open', return_value=True), patch.object(native, 'call', return_value={}):
            self.assertEqual({'synthetic': {'status': 'idle', 'name': 'First name'}}, native.sessions())
            database.execute('UPDATE conversation_summaries SET title = ?', ('New name',))
            database.commit()
            self.assertEqual('New name', native.sessions()['synthetic']['name'])
            database.execute('UPDATE conversation_summaries SET title = NULL')
            database.commit()
            self.assertIsNone(native.sessions()['synthetic']['name'])
            database.execute('BEGIN EXCLUSIVE')
            self.assertNotIn('name', native.sessions()['synthetic'])
            database.rollback()
            database.execute('DELETE FROM conversation_summaries')
            database.commit()
            self.assertNotIn('name', native.sessions()['synthetic'])

    def test_normal_waits_and_urgent_acknowledges_only_native_admission(self):
        native = self.native()
        events = [{'id': 1, 'priority': 'normal', 'line': 'normal'},
                  {'id': 2, 'priority': 'urgent', 'line': 'urgent'}]
        with patch.object(native, 'call', return_value={}) as call:
            self.assertEqual([2], native.deliver('synthetic', 7, events, 'active'))
            self.assertNotIn('\nnormal', call.call_args.args[-1])
            self.assertEqual([1], native.deliver('synthetic', 7, events[:1], 'idle'))
            self.assertEqual('normal', call.call_args.args[-1])
        with patch.object(native, 'call', side_effect=agy.NativeError('rejected')):
            with self.assertRaises(agy.NativeError):
                native.deliver('synthetic', 8, events, 'idle')
        self.assertEqual(7, native.announced)

    def exercise_failure(self, responsive):
        clock = types.SimpleNamespace(now=0)
        closes, keepalives = [], []
        native = types.SimpleNamespace(path=agy.directory('synthetic'), session='synthetic', last_healthy=0)
        native.open = lambda: clock.now < 150
        party = types.SimpleNamespace(close=lambda: closes.append(clock.now),
                                      tool=lambda *a, **kw: keepalives.append(clock.now))

        class Bridge:
            def __init__(self, party, native):
                self.party, self.native = party, native
                self.seats = {'synthetic': 7}
                self.calls = 0

            def poll(self):
                self.calls += 1
                if self.calls == 1:
                    return
                if responsive:
                    self.native.last_healthy = clock.now
                raise agy.NativeError('synthetic failure')

        fake = types.SimpleNamespace(Party=lambda path: party, Bridge=Bridge)
        def sleep(delay):
            clock.now += 30
        with patch.object(agy, 'Agy', return_value=native), patch.object(agy, 'delivery', return_value=fake), \
             patch.object(agy.time, 'monotonic', side_effect=lambda: clock.now), \
             patch.object(agy.time, 'time', side_effect=lambda: 1000 + clock.now), \
             patch.object(agy.time, 'sleep', side_effect=sleep), patch.object(agy.sys, 'stdout'):
            agy.serve()
        return closes, keepalives

    def test_native_outage_retains_seat_until_timeout(self):
        closes, keepalives = self.exercise_failure(False)
        self.assertEqual([90], closes)
        self.assertEqual([30, 60], keepalives)

    def test_rejected_delivery_does_not_expire_responsive_harness(self):
        closes, keepalives = self.exercise_failure(True)
        self.assertEqual([150], closes)
        self.assertEqual([30, 60, 90, 120], keepalives)


if __name__ == '__main__':
    unittest.main()
