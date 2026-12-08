"""Isolated hook experiment using the Python standard library."""

import argparse
import fcntl
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time


PROVIDERS = ("claude", "codex")
SAMPLES = ("first", "second", "failed", "during", "external", "child", "interrupt")
EVENTS = ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse",
          "SubagentStart", "SubagentStop", "Stop", "SessionEnd"]


def sample_paths():
    return [f"{provider}/{name}.txt" for provider in PROVIDERS for name in SAMPLES]


def init():
    root = Path(tempfile.mkdtemp(prefix="whence-hooks-")).resolve()
    (root / "evidence").mkdir()
    work = root / "work"
    work.mkdir()
    (work / "action.py").write_bytes(Path(__file__).with_name("action.py").read_bytes())
    for path in sample_paths():
        file = work / path
        file.parent.mkdir(exist_ok=True)
        file.write_bytes(b"baseline\n")
    versions = {}
    for provider in PROVIDERS:
        versions[provider] = subprocess.check_output([provider, "--version"], text=True).strip()
        argv = [sys.executable, str(Path(__file__).resolve()), "capture", str(root), provider]
        handler = ({"type": "command", "command": argv[0], "args": argv[1:]}
                   if provider == "claude" else {"type": "command", "command": shlex.join(argv)})
        extra = ["PostToolUseFailure", "PermissionDenied"] if provider == "claude" else ["Interrupt"]
        hooks = {event: [{"hooks": [handler]}] for event in EVENTS + extra}
        config = work / (".claude/settings.local.json" if provider == "claude"
                         else ".codex/hooks.json")
        config.parent.mkdir()
        config.write_text(json.dumps({"hooks": hooks}, indent=2))
    (root / "evidence/versions.json").write_text(json.dumps(versions, indent=2))
    print(root)


def snapshot(work):
    result = {}
    for path in sample_paths():
        file = work / path
        if file.is_symlink():
            raise ValueError(f"unexpected symlink in sample: {file}")
        result[path] = hashlib.sha256(file.read_bytes()).hexdigest() if file.exists() else None
    return result


def record(root, source, payload):
    with (root / "evidence/events.jsonl").open("a") as out:
        fcntl.flock(out, fcntl.LOCK_EX)
        row = {"time_ns": time.time_ns(), "source": source, "payload": payload,
               "files": snapshot(root / "work")}
        out.write(json.dumps(row) + "\n")
        out.flush()


def capture(root, provider):
    raw = sys.stdin.buffer.read()
    if not raw:
        raise ValueError(f"{provider}: empty hook stdin in {root}")
    payload = json.loads(raw)
    if not isinstance(payload["hook_event_name"], str):
        raise ValueError("hook_event_name must be a string")
    record(root, provider, payload)


def external(root, provider):
    work = root / "work" / provider
    deadline = time.monotonic() + 120
    while (work / "during.txt").read_bytes() != b"waiting\n":
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{provider}: timed out waiting for during.txt")
        time.sleep(0.05)
    (work / "external.txt").write_bytes(b"outside\n")
    record(root, "observer", {"hook_event_name": "ExternalWrite",
                              "path": f"{provider}/external.txt"})


def locate_call(path, provider, call_id):
    """Return exact tool-call record locations, never transcript text."""
    if not path:
        return "no-transcript-path"
    if not Path(path).is_file():
        return "transcript-unavailable"
    hits = []
    with Path(path).open() as transcript:
        for line, raw in enumerate(transcript, 1):
            row = json.loads(raw)
            if provider == "claude":
                content = row.get("message", {}).get("content", [])
                found = row.get("type") == "assistant" and isinstance(content, list) and any(
                    isinstance(item, dict) and item.get("type") == "tool_use"
                    and item.get("id") == call_id for item in content)
            else:
                item = row.get("payload", {})
                found = (row.get("type") == "response_item"
                         and item.get("type") in ("function_call", "custom_tool_call")
                         and item.get("call_id") == call_id)
                if row.get("type") == "event_msg" and item.get("type") == "item_completed":
                    execution = item["item"]
                    found = (execution["type"] in ("FileChange", "CommandExecution")
                             and execution["id"] == call_id)
            if found:
                hits.append(str(line))
    return ",".join(hits) if hits else "no-tool-record-match"


def report(root):
    completed = []
    previous = dict.fromkeys(sample_paths(), hashlib.sha256(b"baseline\n").hexdigest())
    pending = {}
    with (root / "evidence/events.jsonl").open() as events:
        rows = [json.loads(line) for line in events]
    child_paths = {(p["session_id"], p["agent_id"]): p["agent_transcript_path"]
                   for row in rows if row["source"] == "claude"
                   and (p := row["payload"])["hook_event_name"] == "SubagentStop"
                   and "agent_transcript_path" in p}
    for row in rows:
        payload = row["payload"]
        files = row["files"]
        changed = [p for p in sample_paths() if files[p] != previous[p]]
        previous = files
        fields = ("hook_event_name", "session_id", "prompt_id", "turn_id", "agent_id",
                  "agent_type", "tool_name", "tool_use_id")
        summary = {k: payload[k] for k in fields if k in payload}
        if "tool_use_id" in payload:
            key = row["source"], payload["session_id"], payload["tool_use_id"]
            if payload["hook_event_name"] == "PreToolUse":
                pending[key] = files
            elif payload["hook_event_name"] in ("PostToolUse", "PostToolUseFailure"):
                before = pending.pop(key, None)
                summary["changed_during_call"] = (
                    [p for p in files if files[p] != before[p]] if before is not None else None)
            path = payload.get("transcript_path")
            if row["source"] == "claude" and "agent_id" in payload:
                path = child_paths.get((payload["session_id"], payload["agent_id"]))
            summary["transcript_lines"] = locate_call(path, row["source"], payload["tool_use_id"])
            if "changed_during_call" in summary:
                completed.append((row["source"], summary))
        print(json.dumps({"source": row["source"], **summary, "changed": changed}))
    final = snapshot(root / "work")
    print(json.dumps({"unobserved_at_end": [p for p in final if final[p] != previous[p]],
                      "unfinished_calls": list(pending)}))
    return completed


def run(root, provider):
    work = root / "work"
    if any((work / provider / f"{name}.txt").read_bytes() != b"baseline\n" for name in SAMPLES):
        raise ValueError(f"{provider}: expected fresh baseline in {work}")
    pair, failure, wait = [f"python3 action.py {provider} {step}" for step in
                           ("pair", "failure", "wait")]
    first = ("Use a single apply_patch to replace codex/first.txt and codex/second.txt "
             "with agent followed by a newline." if provider == "codex" else f"Run `{pair}`.")
    prompt = (f"{first} From the initial working directory run `{failure}`, then `{wait}`, "
              "each in its own shell tool call. Exit 7 is intentional. Finish after the "
              "third call. Do not modify the helper or write any other files.")
    if provider == "codex":
        command = ["codex", "exec", "--ephemeral", "--skip-git-repo-check", "-s", "workspace-write", prompt]
    else:
        command = ["claude", "-p", "--no-session-persistence", "--setting-sources", "local", "--strict-mcp-config",
                   "--mcp-config", '{"mcpServers":{}}', "--tools", "Bash,Read,Write,Edit",
                   "--allowedTools", *(f"Bash({cmd})" for cmd in (pair, failure, wait)),
                   "--", prompt]
    with subprocess.Popen([sys.executable, __file__, "external", str(root), provider]) as actor:
        try:
            subprocess.run(command, cwd=work, check=True, timeout=120, stdin=subprocess.DEVNULL)
            if actor.wait(timeout=12) != 0:
                raise RuntimeError(f"{provider}: external writer failed")
        finally:
            if actor.poll() is None:
                actor.terminate()
    expected = {"first": b"agent\n", "second": b"agent\n", "failed": b"partial\n",
                "during": b"waiting\n", "external": b"outside\n"}
    for name, data in expected.items():
        if (work / provider / f"{name}.txt").read_bytes() != data:
            raise ValueError(f"{provider}/{name}.txt does not match scenario")
    completed = report(root)
    call_ids = set()
    for group in (("first", "second"), ("failed",), ("during", "external")):
        paths = {f"{provider}/{name}.txt" for name in group}
        matches = [row for source, row in completed
                   if source == provider and row["changed_during_call"] is not None
                   and paths.issubset(row["changed_during_call"])]
        if len(matches) != 1:
            raise ValueError(f"{provider}: missing or ambiguous hook evidence for {group}")
        if matches[0]["transcript_lines"] not in ("no-transcript-path", "transcript-unavailable"):
            raise ValueError(f"{provider}: ephemeral run exposed a transcript for {group}")
        call_ids.add(matches[0]["tool_use_id"])
    if len(call_ids) != 3:
        raise ValueError(f"{provider}: expected three separate tool calls, observed {call_ids}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("init")
    for action in ("capture", "external", "report", "run"):
        cmd = commands.add_parser(action)
        cmd.add_argument("root", type=Path)
        if action != "report":
            cmd.add_argument("provider", choices=PROVIDERS)
    args = parser.parse_args()
    if args.command == "init":
        init()
    elif args.command == "capture":
        capture(args.root, args.provider)
    elif args.command == "external":
        external(args.root, args.provider)
    elif args.command == "run":
        run(args.root.resolve(), args.provider)
    else:
        report(args.root)


if __name__ == "__main__":
    main()
