"""Check project hook events captured from both live CLIs."""

import hashlib
import json
import tempfile
import unittest
from collections import defaultdict
from pathlib import Path

import probe


def fixture(name):
    path = Path(__file__).with_name("fixtures") / "live" / f"{name}.jsonl"
    with path.open() as stream:
        return [json.loads(line) for line in stream]


class LiveTest(unittest.TestCase):
    def test_transcript_resolution(self):
        events = fixture("events")
        children = {(p["session_id"], p["agent_id"]): p["agent_transcript_path"]
                    for row in events if row["source"] == "claude"
                    and (p := row["payload"])["hook_event_name"] == "SubagentStop"}
        terminal = {row["payload"]["tool_use_id"] for row in events
                    if row["payload"]["hook_event_name"] in ("PostToolUse", "PostToolUseFailure")}
        records = defaultdict(list)
        for entry in fixture("transcripts"):
            records[entry["path"]].append(entry["record"])
        with tempfile.TemporaryDirectory() as tmp:
            for path, rows in records.items():
                (Path(tmp) / path).write_text("".join(json.dumps(r) + "\n" for r in rows))
            unresolved = []
            for event in events:
                p = event["payload"]
                if p["hook_event_name"] != "PreToolUse":
                    continue
                path = p["transcript_path"]
                if event["source"] == "claude" and "agent_id" in p:
                    path = children[p["session_id"], p["agent_id"]]
                line = probe.locate_call(Path(tmp) / path, event["source"], p["tool_use_id"])
                if not line.isdigit():
                    self.assertEqual(line, "no-tool-record-match")
                    self.assertNotIn(p["tool_use_id"], terminal)
                    unresolved.append(p["tool_input"]["command"])
            self.assertEqual(unresolved, ["python3 hold.py codex"])

    def test_authorship_and_failure(self):
        events = fixture("events")
        hashes = dict.fromkeys(probe.sample_paths(), hashlib.sha256(b"baseline\n").hexdigest())
        opened = {}
        intervals = []
        for event in events:
            p = event["payload"]
            hashes.update(event["changed_hashes"])
            key = event["source"], p.get("session_id"), p.get("tool_use_id")
            if p["hook_event_name"] == "PreToolUse":
                opened[key] = (event["time_ns"], hashes.copy())
            elif p["hook_event_name"] in ("PostToolUse", "PostToolUseFailure"):
                start, before = opened.pop(key)
                changes = {path for path in hashes if hashes[path] != before[path]}
                intervals.append((event["source"], p, start, event["time_ns"], changes))
        self.assertEqual(sorted(k[0] for k in opened), ["claude", "codex"])
        for source in ("claude", "codex"):
            expected_name = "PostToolUseFailure" if source == "claude" else "PostToolUse"
            failure, = [p for s, p, _, _, changes in intervals if s == source
                        and changes == {f"{source}/failed.txt"}]
            self.assertEqual(failure["hook_event_name"], expected_name)
            if source == "claude":
                self.assertEqual(failure["error"], "Exit code 7")
            else:
                items = [row["record"]["payload"]["item"] for row in fixture("transcripts")
                         if row["record"]["type"] == "event_msg" and "item" in row["record"]["payload"]]
                item, = [i for i in items if i["id"] == failure["tool_use_id"]]
                self.assertEqual(item["exit_code"], 7)
            self.assertTrue(any(s == source and paths == {f"{s}/first.txt", f"{s}/second.txt"}
                                for s, _, _, _, paths in intervals))
            observer, = [r for r in events if r["source"] == "observer"
                         and r["payload"]["path"] == f"{source}/external.txt"]
            self.assertTrue(any(s == source and start <= observer["time_ns"] <= end
                                and changes == {f"{s}/during.txt", f"{s}/external.txt"}
                                for s, _, start, end, changes in intervals))
        outer, = [i for i in intervals if i[1]["tool_input"].get("command") == "python3 hold.py overlap"]
        child, = [i for i in intervals if i[0] == "codex" and i[1]["tool_name"] == "apply_patch"
                  and "agent_id" in i[1]]
        self.assertLess(outer[2], child[2])
        self.assertLess(child[3], outer[3])
        self.assertIn("codex/child.txt", outer[4])

    def test_interrupt_and_concurrency(self):
        rows = fixture("observations")
        for source in ("claude", "codex"):
            turns = [r for r in rows if r["source"] == source]
            stopped, following = [r for r in turns if r["kind"] == "turn_end"]
            self.assertIn(stopped["status"], ("interrupted", "error_during_execution"))
            self.assertIn(following["status"], ("completed", "success"))
            final = {r["path"]: bytes.fromhex(r["hex"]) for r in turns if r["kind"] == "final_bytes"}
            self.assertEqual(final["interrupt.txt"], b"started\n")
            self.assertEqual(final["child.txt"], b"child\n")
            if source == "claude":
                self.assertEqual(final["native-write.txt"], b"written\n")
            left, right = [r for r in turns if r["kind"] == "process_interval"]
            overlap = min(left["end_ns"], right["end_ns"]) > max(left["start_ns"], right["start_ns"])
            self.assertEqual(overlap, source == "codex")


if __name__ == "__main__":
    unittest.main()
