# Claude Code and Codex CLI hook experiments

## Stage 0 results, 2026-12-07

Claude Code 2.1.337 and Codex CLI 0.174.0 made real tool calls in the same synthetic project. The harness captured 40 Claude events, 43 Codex events and two independent records from an external process. For this run, the Codex project hooks were selected by path, checked against the command, and approved for their current hashes.

| Scenario | Claude Code | Codex CLI |
| --- | --- | --- |
| Two files in one call | One Bash call changed both files. | One `apply_patch` changed both files. |
| Command wrote a file and exited with code 7 | `PostToolUseFailure` included `Exit code 7` in `error`. | `PostToolUse` had an empty `tool_response`. The transcript's `CommandExecution` recorded `status=failed` and `exit_code=7`. |
| External write during a command | Two files changed during the interval. A separate process wrote one of them. | Both changes were also observed. |
| Subagent | The child's `Edit` supplied the parent session ID and a separate `agent_id`. `SubagentStop.agent_transcript_path` identified the child's transcript. | The child's `apply_patch` supplied the parent session ID, the `agent_id` and the child transcript path directly. |
| Two clients in one tree | The write to `codex/child.txt` fell between the pre- and post-hooks of one Bash call. | The child patch started and finished within Claude's interval. |
| Interruption after a write | The file survived. The next prompt arrived after `PreToolUse` with no terminal tool hook. | The file survived. Codex delivered `Interrupt` and then the next prompt. The interrupted Bash call had no terminal hook, and its nested call ID had no match in this transcript. |
| Two shell commands in one turn | The measured processes ran in sequence with a 93 ms gap. | Two commands in one code-mode call had distinct IDs. The processes overlapped for 2.00 s. |

Claude's native `Write` created a file containing the bytes `written\n`. Both clients completed the next turn after interruption. Locating the conversation requires a provider-specific lookup:

- For Claude, find the `tool_use` block with the matching ID in a `type=assistant` record. In the first experiment, an `api-request-blob` also contained a copy of the block.
- For Codex, a direct call can be located by `response_item.payload.call_id`. In code mode, the nested Bash or patch ID matched `payload.item.id` in an `event_msg / item_completed` record of type `CommandExecution` or `FileChange`. The record also contains `turn_id`. The outer `exec` has its own `call_id`.

`fixtures/live/` contains selected fields from real hook payloads and transcripts, hashes of changed test files, timestamps, and final file contents. `fields` lists the original payload keys. The project root is represented by `$PROJECT`, and transcript paths use only the filename. The test processes measured their own overlap. The report lists calls missing terminal events as open.

Run the checks from the project root:

```sh
python3 -B -m unittest discover -s research/hooks -v
```

## Preliminary diagnostics in a restricted environment

| Check | Observation |
| --- | --- |
| Claude Code 2.1.337, `-p --verbose --output-format stream-json --include-hook-events` | The CLI emitted `hook_started` and `hook_response` for `SessionStart` and `UserPromptSubmit`. Both responses contained `exit_code=1`. The first event reported a failure creating a profile directory. For the second, the handler could not parse stdin. |
| Claude Code, `--init-only` with a separate temporary config directory | The CLI invoked the handler. Reading stdin to EOF returned zero bytes. The cause was undetermined. |
| Codex CLI 0.174.0, `codex exec --skip-git-repo-check` | The CLI reported disabling project configuration in an untrusted directory. App-server initialization failed with `Read-only file system (os error 30)`. No tool events were received. |
| Control with synthetic stdin and real files | With both configurations, the collector observed two paths after one action, one changed path after exit 7, and two changed paths during an interval that included an external write. A separate process wrote the second path. |
| Claude Code SDK callbacks over stdio with a fresh temporary profile | The CLI delivered `UserPromptSubmit` and `StopFailure` with reason `authentication_failed`. Both events' `session_id` and `prompt_id` matched the user message's `sessionId` and `promptId` in the CLI's own transcript. |
| Codex, a separate test write in the current session | The written bytes were read back. The session JSONL contained a `custom_tool_call` named `exec` and a `custom_tool_call_output` with the same `call_id` and the test string. The transcript supplied the ID for this check. |

`fixtures/claude-sdk-hooks.jsonl` contains two SDK callback payloads. The two `*-transcript-excerpt.jsonl` files contain selected record fields for the control prompt and call. `python3 -B research/hooks/test_control.py` checks these links and separately reproduces the timing-based attribution error on a real filesystem. These preliminary runs complement the project-hook measurements above.

## Basic run

Install Claude Code, Codex CLI and Python 3 on Unix. `probe.py init` creates a fresh private temporary directory. Its `work/` subdirectory contains synthetic files, three controlled actions and project settings for both CLIs. The collector writes raw hook JSON, the source, timestamps and SHA-256 hashes of the test files to the adjacent `evidence/events.jsonl`. A lock serializes collector writes. The collector reads files sequentially.

```sh
probe=$PWD/research/hooks/probe.py
trial=$(python3 "$probe" init)
python3 "$probe" run "$trial" claude
```

For Codex, create a fresh trial with the same `init` command. In a trusted environment, review the project hook in `$trial/work/.codex/hooks.json` and approve the project and hook in the Codex UI. Then run `python3 "$probe" run "$trial" codex`.

The basic run starts a real CLI with a synthetic prompt and a separate writer process. New trials use `claude -p --no-session-persistence` and `codex exec --ephemeral`. They check hook pairs, final bytes and the absence of an accessible transcript file for the calls under test. The saved Stage 0 fixtures cover message lookup separately.

| Step | Controlled change | What to compare |
| --- | --- | --- |
| Two files | One call writes `agent` to both `first.txt` and `second.txt`. | One call ID and two paths. Codex uses `apply_patch` and Claude uses `Bash`. |
| Failure after a write | `action.py … failure` writes `partial` to `failed.txt` and exits with code 7. | The terminal event, its actual type and the resulting file version. |
| External edit | `action.py … wait` writes `during.txt`, then a separate process writes `external.txt`. | Comparing the call boundaries shows both paths. The `ExternalWrite` record identifies the known author of the second write. |

`python3 "$probe" report "$trial"` rebuilds the report from captured events and available local transcripts. `changed` compares adjacent observations. `changed_during_call` compares the boundaries of an individual tool call. `transcript_lines` gives JSONL line numbers for exact call-ID matches or the reason a link is missing. Paths and raw data remain in the trial directory. Select only verified synthetic-project events for fixtures.

## Additional runs

Use a fresh `trial` for each case and start the CLI in `$trial/work`. Even if the client exits successfully, check the expected file contents and the actual intervals in `events.jsonl`.

- **Interruption.** Ask the CLI to write `interrupt.txt` in its own subdirectory and wait 30 seconds within the same shell call. Once the file has content, interrupt the turn through the client. Compare the file, the resulting event pair or open call, and the behavior of the next turn.
- **Subagent.** Ask one subagent to write `child.txt`. Compare the session, turn, subagent and call IDs, then check which transcript contains the call.
- **Shared tree.** Start Claude Code and Codex in the same `work/` directory. Keep the first shell call waiting while the other client makes an explicit edit in its own subdirectory. Verify that the second client's edit fell between the start and end of the first call.
- **Native Claude edit.** Ask Claude to replace one line in `claude/first.txt` using `Edit`. Compare the path and expected change with the file contents.

Hook specifications: [Claude Code](https://code.claude.com/docs/en/hooks) and [Codex CLI](https://developers.openai.com/codex/hooks).
