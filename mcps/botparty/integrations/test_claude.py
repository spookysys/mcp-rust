"""Claude hooks bind only approved channel sessions and preserve native tool decisions."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("claude_hook", Path(__file__).with_name("claude.py"))
claude = importlib.util.module_from_spec(spec)
spec.loader.exec_module(claude)


class Hooks(unittest.TestCase):
    def test_channel_flag_rejects_headless_and_accepts_native_lists(self):
        flag = b"--dangerously-load-development-channels"
        self.assertTrue(claude.channel_enabled([b"claude", flag, b"server:other", b"server:botparty"]))
        self.assertTrue(claude.channel_enabled([b"claude", flag + b"=server:botparty"]))
        self.assertFalse(claude.channel_enabled([b"claude", flag, b"server:botparty", b"-p"]))
        self.assertFalse(claude.channel_enabled([b"claude", flag, b"server:botparty", b"--print"]))
        self.assertFalse(claude.channel_enabled([b"claude", flag, b"server:other"]))

    def test_disabled_channel_does_not_create_presence(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root), \
                patch.object(claude, "parent_session", return_value=(123, "99", False)):
            self.assertEqual(claude.run({"session_id": "test", "hook_event_name": "SessionStart"}), {})
            self.assertFalse((Path(root) / "botparty-claude/123.json").exists())

    def test_session_lifecycle_and_safe_urgent_boundaries(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root), \
                patch.object(claude, "parent_session", return_value=(123, "99", True)), \
                patch.object(claude, "urgent", return_value="synthetic urgent"):
            event = {"session_id": "test", "hook_event_name": "SessionStart"}
            self.assertEqual(claude.run(event), {})
            marker = Path(root) / "botparty-claude/123.json"
            self.assertFalse(json.loads(marker.read_text())["busy"])
            event["hook_event_name"] = "PostToolUse"
            self.assertEqual(claude.run(event), {"hookSpecificOutput": {
                "hookEventName": "PostToolUse", "additionalContext": "synthetic urgent"}})
            event["hook_event_name"] = "Stop"
            self.assertEqual(claude.run(event), {"decision": "block", "reason": "synthetic urgent"})
            self.assertTrue(json.loads(marker.read_text())["busy"])
            event["hook_event_name"] = "SessionEnd"
            self.assertEqual(claude.run(event), {})
            self.assertFalse(marker.exists())

    def test_marker_points_to_native_metadata_without_reading_transcript(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root,
                CLAUDE_CONFIG_DIR=str(Path(root) / "custom-config")), \
                patch.object(claude, "parent_session", return_value=(123, "99", True)):
            claude.run({"session_id": "synthetic", "hook_event_name": "SessionStart",
                        "transcript_path": "/not-read/private-transcript.jsonl"})
            marker = json.loads((Path(root) / "botparty-claude/123.json").read_text())
            self.assertEqual(marker["native_registry"], str(Path(root) / "custom-config/sessions/123.json"))
            self.assertNotIn("transcript_path", marker)

    def test_only_user_task_enrolls_and_enrollment_survives_idle_and_restart(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ,
                XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root), \
                patch.object(claude, "parent_session", return_value=(123, "99", True)), \
                patch.object(claude, "urgent", return_value=""):
            event = {"session_id": "synthetic", "hook_event_name": "SessionStart"}
            marker = Path(root) / "botparty-claude/123.json"
            for kind, prompt in [("SessionStart", ""), ("PreToolUse", ""),
                    ("UserPromptSubmit", '<channel source="botparty">hello</channel>')]:
                claude.run(dict(event, hook_event_name=kind, prompt=prompt))
                self.assertFalse(json.loads(marker.read_text())["eligible"])
            claude.run(dict(event, hook_event_name="UserPromptSubmit", prompt="Check the synthetic fixture"))
            self.assertTrue(json.loads(marker.read_text())["eligible"])
            claude.run(dict(event, hook_event_name="Stop"))
            self.assertTrue(json.loads(marker.read_text())["eligible"])
            claude.run(dict(event, hook_event_name="SessionEnd"))
            self.assertFalse(marker.exists())
            claude.run(event)
            self.assertTrue(json.loads(marker.read_text())["eligible"])
            claude.run(dict(event, session_id="another-session"))
            self.assertFalse(json.loads(marker.read_text())["eligible"])

    def test_compaction_keeps_a_running_turn_busy_and_another_start_clears_it(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root), \
                patch.object(claude, "parent_session", return_value=(123, "99", True)):
            event = {"session_id": "synthetic", "hook_event_name": "SessionStart"}
            marker = Path(root) / "botparty-claude/123.json"
            claude.run(dict(event, source="compact"))
            self.assertFalse(json.loads(marker.read_text())["busy"])
            claude.run(dict(event, hook_event_name="UserPromptSubmit", prompt="Check the synthetic fixture"))
            claude.run(dict(event, source="compact"))
            self.assertTrue(json.loads(marker.read_text())["busy"])
            claude.run(dict(event, source="compact", session_id="another-session"))
            self.assertFalse(json.loads(marker.read_text())["busy"])
            claude.run(dict(event, hook_event_name="UserPromptSubmit", prompt="Check the synthetic fixture"))
            claude.run(dict(event, source="resume"))
            self.assertFalse(json.loads(marker.read_text())["busy"])

    def test_hook_loads_delivery_without_the_websocket_client(self):
        code = ("import importlib.util, sys\n"
                "spec = importlib.util.spec_from_file_location('delivery', sys.argv[1])\n"
                "module = importlib.util.module_from_spec(spec)\n"
                "spec.loader.exec_module(module)\n"
                "module.Party\n"
                "sys.exit('websocket' in sys.modules)\n")
        subprocess.run([sys.executable, "-c", code, str(Path(__file__).with_name("delivery.py"))], check=True, timeout=30)

    def test_skill_submission_can_start_user_work(self):
        self.assertTrue(claude.task_started({"hook_event_name": "UserPromptSubmit", "prompt": "/skill check fixture"}))

    def test_delivery_failure_does_not_leave_a_stopped_session_busy(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, XDG_RUNTIME_DIR=root, XDG_STATE_HOME=root), \
                patch.object(claude, "parent_session", return_value=(123, "99", True)), \
                patch.object(claude, "urgent", side_effect=OSError("synthetic unavailable")):
            self.assertEqual(claude.run({"session_id": "test", "hook_event_name": "Stop"}), {})
            self.assertFalse(json.loads((Path(root) / "botparty-claude/123.json").read_text())["busy"])


if __name__ == "__main__":
    unittest.main()
