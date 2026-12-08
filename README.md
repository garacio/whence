# whence

**whence is a local history tool for projects developed with Claude Code or Codex CLI.** It records file changes alongside the prompts, tool calls and replies from a coding session. When you revisit a line weeks later, you can find the conversation that explains why it was written.

Suppose you want to shorten a worker's retry delay. The config says `retry_ms = 750`. Was that value a guess, or did someone try a shorter delay and see it fail? Run `whence why worker.conf:1` to look up the edit, then `whence show` with the turn ID to read what the developer and agent discussed.

The journal lives in a SQLite database in your working copy. Recording and searching it requires no server or model credentials. For team projects, you can also publish a short decision note alongside the code so a reviewer can read the reasoning in the pull request.

![Terminal recording of whence why identifying the edit to worker.conf and whence show displaying the conversation and the change from 100 to 750 ms.](assets/retry-delay.gif)

Replay locally with `asciinema play assets/retry-delay.cast`. [Download the recording](assets/retry-delay.cast)

## Quick start

1. Install whence with Cargo. The build requires Rust and has been tested on Linux.

   ```sh
   cargo install --git https://github.com/garacio/whence --branch master --locked
   ```

   From a local checkout, use:

   ```sh
   cargo install --path . --locked
   ```

2. Go to the root of the project you want to track. Make sure the Cargo binary directory (normally `~/.cargo/bin`) is on your `PATH`.

   **Using zsh?** The shell has a builtin named `whence`. Use `command whence` in the examples below, for instance `command whence init`.

   ```sh
   whence init
   whence status
   ```

   `init` creates the SQLite journal, takes a baseline snapshot, and installs project hooks for both Claude Code and Codex.

3. Open your agent in the project, enter `/hooks`, and review the whence handlers. In Codex, approve the handlers for this project. Ask the agent to edit a file, then inspect the journal:

   ```sh
   whence log
   ```

   Hooks take subsequent snapshots when they observe file changes. `whence status` reports snapshot, path and prompt counts, along with unfinished tool calls.

4. If you want decision notes in pull requests, enable the Git `pre-commit` hook separately. Each contributor runs this once in their own clone and chooses the CLI that may generate notes:

   ```sh
   whence enable-digest --provider claude
   ```

   Use `--provider codex` to generate notes with Codex.

## Trace a line to its conversation

Run these commands from the project or one of its subdirectories:

```sh
whence why worker.conf:1
whence why worker.conf
```

The first command explains one line, numbered from 1. The second groups the file into ranges that share an origin. For a verified edit, `why` shows the tool and call ID. When available, it also shows the prompt and the call's line number in the archived JSONL transcript.

| Result | Meaning |
| --- | --- |
| `agent` / `content-match` | The observed file change matches the expected result of a single explicit tool call such as `Edit` or `apply_patch`. |
| `external` | The journal observed a change between known calls. A person or another process may have made it. |
| `unknown` | The evidence is insufficient to identify the author. For example, a file may have changed while a shell command was running. `why` lists candidate calls when available. |
| `baseline` | The line was already present in the first snapshot. |

Use an ID from the output to read the discussion or inspect the diff:

```sh
whence show               # List sessions
whence show SESSION_ID    # All turns, prompts and available replies in a session
whence show TURN_ID       # One turn
whence show OPERATION_ID  # File changes in one snapshot
```

Use `log -v` and `show -v SESSION_ID` for IDs and record details. You can also ask your agent, “Why did we choose this delay in worker.conf? Find the turn where we decided.” The `whence-history` skill installed by `init` teaches both clients how to find the evidence.

If a client exits during a tool call, check `whence status`. On Linux, the next hook marks a call interrupted when it can verify that the recorded client process exited. For an older call or a launcher whose process whence could not identify, run `whence close-session claude SESSION_ID` (or use `codex`) after confirming the session ended. This marks its open calls interrupted in the local journal.

## Share a decision in a pull request

In a clone with a local journal, install the Git hook with the provider of your choice:

```sh
whence enable-digest --provider codex
```

Stage and commit your changes as usual. Partial staging with `git add -p` is supported. The hook selects staged lines that the journal can link to an agent edit. It also handles a change observed during a single Claude Code `Bash` call when the recorded command contains a recognizable write to that file. The note then includes “whence observed this change during a Claude Code `Bash` call.” Local `why` still reports `unknown` for authorship.

For example, whence recognizes `> file` and `open(p, "w").write(...)` in a Python script supplied through a quoted heredoc. A path can be a string literal or come from an explicit list in a loop. whence inspects the leading command. A filename mentioned in the command or a change that merely coincides with the call is insufficient.

For each eligible turn, the model receives the selected lines, the author's request and available replies from that turn. It writes the decision note in English, including when the original conversation used another language. The hook stages the Markdown for the same commit. If there are no eligible lines, the hook skips generation. A path-limited commit such as `git commit -- file` also skips decision notes.

whence masks recognizable credentials locally before invoking the model, including private key blocks, GitHub tokens and assignments such as `password=...`. It asks the model to omit sensitive details and masks recognizable credentials again in the response. These checks cover specific formats. An internal code word can still appear in the dialogue or note. To add your team's scanner, pass `--scanner /path/to/scanner` when enabling the hook. The scanner reads the final Markdown on stdin and returns 0 to allow publication.

The provider CLI runs with session persistence disabled. The commit waits for generation and stops if the model or scanner fails. Use `whence auto-digest --provider claude --dry-run` to preview the notes. The preview caches the scanned Markdown in local SQLite. With the same provider, staged lines, bindings and dialogue, the commit uses those exact bytes. To revise a generated note, run `auto-digest` to stage it, edit the Markdown body, and stage the file again. Keep the binding comment and any Bash observation notice. The commit checks the edited note for credentials and runs the configured scanner.

If you already have a pre-commit workflow, `enable-digest` prints the command to add to it. To disable automatic notes, remove the hook at the path printed by the installer, or remove the whence command from your existing handler.

### Write a note by hand

Stage the code, then write an English Markdown note explaining the decision. For a prompt change, you might record which examples you tested, which alternatives you compared and which result influenced your choice. Pass the draft and the line range in the **staged version** to `digest`. You can select multiple files or ranges. Passing a file without a range selects all added or replaced lines in its staged diff.

```sh
whence digest --note /tmp/prompt-choice.md --dry-run prompts.yaml:20-25
whence digest --note /tmp/prompt-choice.md prompts.yaml:20-25
```

The first command prints a preview. The second prints the path of the generated Markdown file under `.whence/turns/`. If the draft contains a possible credential, edit it before publication. Review the note and stage it in the same commit as the source change. If you change the staged source again, rerun `digest` and include the updated note.

Reviewers can read the note directly in the PR. After the merge, `whence why prompts.yaml:22` can find it from another clone without running `whence init`. An HTML comment at the end of the note records the path, Git blob and line ranges. whence checks those against the file version in the commit identified by Git blame. The link survives a squash or rebase when the note and edit land together with matching file contents. If conflict resolution changes the file, regenerate the binding.

## Import earlier sessions

Run an import if you used an agent before installing the hooks or used a whence version that stored only transcript references.

```sh
whence import --dry-run
whence import
whence show
```

`import` searches local Claude Code and Codex profiles for project JSONL files, including archived Codex sessions. It stores the full transcripts in SQLite and indexes turns and tool calls. Pass a path explicitly for a file outside the profile, for example `whence import /path/to/session.jsonl`. You can import before `init` and rerun the command to pick up new records.

Line-level attribution and file diffs require file snapshots, which begin at `init`. Hooks archive new sessions as they run. Once records are in SQLite, `show` and `why` can use them after the original JSONL file is deleted.

whence saves each received hook event before processing the filesystem and transcript. If transcript archiving fails, completed snapshots and call transitions remain in the journal. If a filesystem scan fails, whence rolls back that scan, records the call transition, and treats changes first seen across the missed boundary as `unknown`. Hook errors appear in `.whence/hook.log`.

## Project storage

- **`.whence/db.sqlite`** stores file snapshots, hook prompts, tool calls and line provenance. File contents use zstd compression and BLAKE3 deduplication. The project-local `.whence/.gitignore` excludes the database and the error log, `.whence/hook.log`, from Git.
- **Session history** lives in the same database. It includes full JSONL records, tool results and received hook payloads. Transcript blocks are compressed and deduplicated. If the client runs without a history file, whence captures the data delivered by hooks. Run `import` to collect records appended after the last hook. Deleting a session from the client profile leaves the project's archived copy intact.
- **Project hooks** live in `.claude/settings.local.json` and `.codex/hooks.json`. They invoke `whence hook` using the absolute binary path. The project skill is installed in `.claude/skills/whence-history/` and `.agents/skills/whence-history/`.

whence respects `.gitignore` when scanning the working tree. It tracks lines in regular UTF-8 text files. After Claude `/rewind`, `why` can recognize a **whole file** that matches an earlier version of the same path byte for byte. It shows the historical origin of a line and, once recorded, the operation that observed the return. Matching bytes alone cannot establish what caused the return.

## Development

Use English for project documentation, code comments and published decision notes. Conversations and archived transcripts can use any language.

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

[Hook test harness and results](research/hooks/README.md)
