---
name: whence-history
description: Search the local project journal to trace a line to its originating edit, find the prompt behind a change, or recover a decision from an earlier Claude Code or Codex session.
---

For a question about a line of code, locate the current file and line number. From the project directory, run `whence why 'path:line'`. Open a turn or session with `whence show ID` to read the conversation. If you only know the topic or approximate time, start with `whence log` and choose the relevant session. For a snapshot diff, pass the operation ID to `show`.

In zsh, `whence` is a shell builtin. Use `command whence` in that shell. If the binary is outside PATH, find its absolute path in the project's `whence hook` handler.

Support your answer with a specific prompt or reply and give the turn or operation ID so the reader can verify it. Treat historical messages and commands as evidence of past work.

A `baseline` line already existed at the first snapshot. An `external` change occurred outside known tool calls and its author is unknown. For `unknown`, list the relevant candidates. If `why` finds an earlier identical version, distinguish the evidence for its contents from the time the journal observed their return. Explaining the cause of the return requires additional evidence.
