"""Exercise the harness with synthetic events and real filesystem changes."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import probe


class ControlTest(unittest.TestCase):
    def test_recorded_claude_prompt(self):
        fixtures = Path(__file__).with_name("fixtures")
        submit, failure = [json.loads(line) for line in
                           (fixtures / "claude-sdk-hooks.jsonl").read_text().splitlines()]
        row = json.loads((fixtures / "claude-transcript-excerpt.jsonl").read_text())
        self.assertEqual([submit["hook_event_name"], failure["hook_event_name"]],
                         ["UserPromptSubmit", "StopFailure"])
        for event in (submit, failure):
            self.assertEqual((event["session_id"], event["prompt_id"]),
                             (row["sessionId"], row["promptId"]))
        self.assertEqual(submit["prompt"], row["message"]["content"])

    def test_recorded_codex_call(self):
        transcript = Path(__file__).with_name("fixtures") / "codex-transcript-excerpt.jsonl"
        call, output = [json.loads(line)["payload"] for line in transcript.read_text().splitlines()]
        self.assertEqual(output["type"], "custom_tool_call_output")
        self.assertEqual(output["call_id"], call["call_id"])
        self.assertEqual(probe.locate_call(transcript, "codex", output["call_id"]), "1")

    def test_observation_window(self):
        script = Path(probe.__file__).resolve()
        for provider in probe.PROVIDERS:
            with self.subTest(provider=provider), tempfile.TemporaryDirectory() as tmp:
                # mkdtemp inside init must also be removed at the end of this test.
                env = dict(os.environ, TMPDIR=tmp)
                root = Path(subprocess.check_output([sys.executable, script, "init"],
                                                    env=env, text=True).strip())
                work = root / "work"
                settings = (".claude/settings.local.json" if provider == "claude"
                            else ".codex/hooks.json")
                hooks = json.loads((work / settings).read_text())["hooks"]
                for step in ("pair", "failure", "wait"):
                    end = ("PostToolUseFailure" if step == "failure" and provider == "claude"
                           else "PostToolUse")
                    for phase in ("PreToolUse", end):
                        handler = hooks[phase][0]["hooks"][0]
                        command = ([handler["command"], *handler["args"]] if "args" in handler
                                   else ["/bin/sh", "-c", handler["command"]])
                        event = {"hook_event_name": phase, "session_id": "synthetic-session",
                                 "tool_name": "Bash", "tool_use_id": f"synthetic-{step}"}
                        subprocess.run(command, input=json.dumps(event), text=True, cwd=work,
                                       check=True)
                        if phase == "PreToolUse":
                            action = [sys.executable, "action.py", provider, step]
                            if step == "wait":
                                with subprocess.Popen([sys.executable, script, "external", root,
                                                       provider]) as actor:
                                    try:
                                        subprocess.run(action, cwd=work, check=True, timeout=15)
                                        self.assertEqual(actor.wait(timeout=5), 0)
                                    finally:
                                        if actor.poll() is None:
                                            actor.terminate()
                            else:
                                code = subprocess.run(action, cwd=work).returncode
                                self.assertEqual(code, 7 if step == "failure" else 0)
                raw = subprocess.check_output([sys.executable, script, "report", root], text=True)
                rows = [json.loads(line) for line in raw.splitlines()]
                intervals = [r["changed_during_call"] for r in rows if "changed_during_call" in r]
                expected = [["first", "second"], ["failed"], ["during", "external"]]
                self.assertEqual(intervals, [[f"{provider}/{n}.txt" for n in g] for g in expected])
                self.assertEqual(rows[-1], {"unobserved_at_end": [], "unfinished_calls": []})


if __name__ == "__main__":
    unittest.main()
