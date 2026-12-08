use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub struct Identity {
    pub provider: &'static str,
    pub session: String,
    pub agent: Option<String>,
    pub cwd: PathBuf,
}

pub struct Record {
    pub kind: &'static str,
    pub id: String,
    pub turn: Option<String>,
    pub tool: Option<String>,
    pub timestamp: Option<String>,
    pub line: usize,
    pub paths: Vec<String>,
}

pub struct Transcript {
    pub identity: Identity,
    pub path: PathBuf,
    pub records: Vec<Record>,
    pub raw: Vec<u8>,
    pub meta: std::fs::Metadata,
}

fn string<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)?.as_str()
}

fn required<'a>(row: &'a Value, key: &str) -> Result<&'a str> {
    string(row, key)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}

pub(crate) fn identity(row: &Value) -> Result<Option<Identity>> {
    let (provider, meta, id_key) = match string(row, "type") {
        Some("session_meta") => ("codex", &row["payload"], "id"),
        Some("assistant" | "user") => ("claude", row, "sessionId"),
        _ => return Ok(None),
    };
    let cwd = PathBuf::from(required(meta, "cwd")?);
    ensure!(cwd.is_absolute(), "relative session cwd");
    Ok(Some(Identity {
        provider,
        session: required(meta, id_key)?.to_owned(),
        agent: string(meta, "agentId").map(str::to_owned),
        cwd,
    }))
}

#[derive(Default)]
struct Parser {
    records: Vec<Record>,
    // Claude transcripts can contain branches. Follow message ancestry for turn attribution.
    claude_turns: HashMap<String, String>,
    codex_turn: Option<String>,
}

impl Parser {
    fn claude(&mut self, row: &Value, line: usize) -> Result<()> {
        let role = string(row, "type");
        let message = matches!(role, Some("user" | "assistant"));
        if !message && row.get("uuid").is_none() {
            return Ok(());
        }
        let uuid = required(row, "uuid")?;
        let content = &row["message"]["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let prompt = role == Some("user")
            && row["isMeta"] != true
            && (content.is_string() || blocks.iter().any(|b| b["type"] == "text"))
            && !blocks.iter().any(|b| b["type"] == "tool_result");
        let inherited = string(row, "parentUuid").and_then(|id| self.claude_turns.get(id));
        let turn = string(row, "promptId")
            .or(string(row, "turnPromptId"))
            .or_else(|| prompt.then_some(uuid))
            .map(str::to_owned)
            .or_else(|| inherited.cloned());
        if let Some(turn_id) = &turn {
            self.claude_turns.insert(uuid.to_owned(), turn_id.clone());
        }
        let mut add = |kind, id: &str, tool: Option<&str>, paths| {
            self.records.push(Record {
                kind,
                id: id.to_owned(),
                turn: turn.clone(),
                tool: tool.map(str::to_owned),
                line,
                paths,
                timestamp: string(row, "timestamp").map(str::to_owned),
            });
        };
        if prompt {
            add("prompt", uuid, None, vec![]);
        }
        for block in blocks {
            match (role, string(block, "type")) {
                (Some("assistant"), Some("tool_use")) => {
                    let tool = required(block, "name")?;
                    let paths = match tool {
                        "Write" | "Edit" | "MultiEdit" => string(&block["input"], "file_path")
                            .into_iter()
                            .map(str::to_owned)
                            .collect(),
                        _ => vec![],
                    };
                    add("call", required(block, "id")?, Some(tool), paths);
                }
                (Some("user"), Some("tool_result")) => {
                    add("result", required(block, "tool_use_id")?, None, vec![])
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn codex(&mut self, row: &Value, line: usize) -> Result<()> {
        let p = &row["payload"];
        let ty = string(p, "type");
        if row["type"] == "turn_context"
            || (row["type"] == "event_msg" && ty == Some("task_started"))
        {
            self.codex_turn = string(p, "turn_id").map(str::to_owned);
        }
        let turn = string(p, "turn_id")
            .map(str::to_owned)
            .or_else(|| self.codex_turn.clone());
        let entry = match (string(row, "type"), ty) {
            (Some("response_item"), Some("function_call" | "custom_tool_call")) => Some((
                "call",
                required(p, "call_id")?,
                Some(required(p, "name")?),
                vec![],
            )),
            (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
                Some(("result", required(p, "call_id")?, None, vec![]))
            }
            (Some("event_msg"), Some("item_completed")) => {
                let item = &p["item"];
                match string(item, "type") {
                    Some(tool @ ("CommandExecution" | "FileChange")) => {
                        let paths = if tool == "FileChange" {
                            let changes = item["changes"]
                                .as_object()
                                .context("missing FileChange.changes")?;
                            let mut paths = Vec::new();
                            for (path, change) in changes {
                                paths.push(path.clone());
                                if let Some(dest) = string(change, "move_path") {
                                    paths.push(dest.to_owned());
                                }
                            }
                            paths
                        } else {
                            vec![]
                        };
                        Some(("execution", required(item, "id")?, Some(tool), paths))
                    }
                    Some("UserMessage") => Some(("prompt", required(item, "id")?, None, vec![])),
                    _ => None,
                }
            }
            // Earlier rollouts use user_message without a message ID. The line is its locator.
            (Some("event_msg"), Some("user_message")) => {
                self.records.push(Record {
                    kind: "prompt",
                    id: format!("line-{line}"),
                    turn,
                    tool: None,
                    timestamp: string(row, "timestamp").map(str::to_owned),
                    line,
                    paths: vec![],
                });
                return Ok(());
            }
            _ => None,
        };
        if let Some((kind, id, tool, paths)) = entry {
            self.records.push(Record {
                kind,
                id: id.to_owned(),
                turn,
                tool: tool.map(str::to_owned),
                timestamp: string(row, "timestamp").map(str::to_owned),
                line,
                paths,
            });
        }
        Ok(())
    }
}

fn in_project(root: &Path, cwd: &Path) -> bool {
    if cwd
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return false;
    }
    cwd.starts_with(root)
        && !cwd
            .ancestors()
            .take_while(|p| *p != root)
            .any(|p| p.join(".git").exists())
}

/// Resolve a hook ID in its own JSONL stream. Restrict matches to actual
/// tool calls and execution records, excluding tool output and request echoes.
pub fn call_lines(reader: impl BufRead, provider: &str, call_id: &str) -> Result<Vec<usize>> {
    let mut hits = Vec::new();
    for (i, raw) in reader.lines().enumerate() {
        let raw = raw?;
        if !raw.contains(call_id) && !raw.contains('\\') {
            continue;
        }
        let row: Value = serde_json::from_str(&raw).with_context(|| format!("line {}", i + 1))?;
        let p = &row["payload"];
        let matched = match (provider, string(&row, "type")) {
            ("claude", Some("assistant")) => {
                row["message"]["content"].as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|b| b["type"] == "tool_use" && b["id"] == call_id)
                })
            }
            ("codex", Some("response_item")) => {
                matches!(
                    string(p, "type"),
                    Some("custom_tool_call" | "function_call")
                ) && p["call_id"] == call_id
            }
            ("codex", Some("event_msg")) => {
                p["type"] == "item_completed"
                    && matches!(
                        string(&p["item"], "type"),
                        Some("FileChange" | "CommandExecution")
                    )
                    && p["item"]["id"] == call_id
            }
            _ => false,
        };
        if matched {
            hits.push(i + 1);
        }
    }
    Ok(hits)
}

/// Attribute visible messages using the same branch/turn rules as tool calls.
pub fn dialogue(
    reader: impl BufRead,
    provider: &str,
    expected_sessions: &BTreeSet<String>,
    mut message: impl FnMut(Option<String>, bool, String),
) -> Result<()> {
    let mut parser = Parser::default();
    let mut verified_session = None;
    for (index, raw) in reader.lines().enumerate() {
        let line = index + 1;
        let row: Value = serde_json::from_str(&raw?).with_context(|| format!("line {line}"))?;
        if verified_session.is_none() {
            let Some(meta) = identity(&row)? else {
                continue;
            };
            ensure!(
                meta.provider == provider && expected_sessions.contains(&meta.session),
                "transcript session differs from journal"
            );
            verified_session = Some(meta.session);
        }
        let payload = &row["payload"];
        let reply = if provider == "claude" {
            if let Some(s) = row["sessionId"].as_str() {
                ensure!(
                    Some(s) == verified_session.as_deref(),
                    "mixed session at line {line}"
                );
            }
            parser.claude(&row, line)?;
            (row["type"] == "assistant").then(|| {
                (
                    string(&row, "uuid")
                        .and_then(|id| parser.claude_turns.get(id))
                        .cloned(),
                    &row["message"]["content"],
                )
            })
        } else {
            if row["type"] == "session_meta" {
                ensure!(
                    string(payload, "id") == verified_session.as_deref(),
                    "mixed session at line {line}"
                );
            }
            parser.codex(&row, line)?;
            (row["type"] == "response_item"
                && payload["type"] == "message"
                && payload["role"] == "assistant")
                .then(|| (parser.codex_turn.clone(), &payload["content"]))
        };
        let entry = if let Some(prompt) = parser.records.iter().find(|r| r.kind == "prompt") {
            let content = if provider == "claude" {
                &row["message"]["content"]
            } else if payload["type"] == "user_message" {
                &payload["message"]
            } else {
                &payload["item"]["content"]
            };
            Some((prompt.turn.clone(), true, content))
        } else {
            reply.map(|(turn, content)| (turn, false, content))
        };
        parser.records.clear();
        if let Some((turn, user, content)) = entry {
            let text = match content {
                Value::String(s) => s.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .filter_map(|b| b.get("text")?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => continue,
            };
            if !text.trim().is_empty() {
                message(turn, user, text);
            }
        }
    }
    ensure!(verified_session.is_some(), "incomplete transcript");
    Ok(())
}

pub fn read(path: &Path, root: &Path, explicit: bool) -> Result<Option<Transcript>> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "not a regular transcript file");
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let mut found: Option<Identity> = None;
    let mut parser = Parser::default();
    let mut number = 0;
    loop {
        let offset = raw.len();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            break;
        }
        number += 1;
        let row: Value =
            serde_json::from_slice(&raw[offset..]).with_context(|| format!("line {number}"))?;
        if found.is_none() {
            found = identity(&row).with_context(|| format!("line {number}"))?;
            if let Some(meta) = &found
                && !in_project(root, &meta.cwd)
            {
                ensure!(
                    !explicit,
                    "session cwd {} is outside project {}",
                    meta.cwd.display(),
                    root.display()
                );
                return Ok(None);
            }
        }
        if let Some(meta) = &found {
            if meta.provider == "claude" {
                if let Some(id) = string(&row, "sessionId") {
                    ensure!(
                        id == meta.session,
                        "line {number}: mixed Claude session IDs"
                    );
                }
                parser.claude(&row, number)
            } else {
                if row["type"] == "session_meta" {
                    ensure!(
                        identity(&row)?.as_ref() == Some(meta),
                        "line {number}: mixed Codex sessions"
                    );
                }
                parser.codex(&row, number)
            }
            .with_context(|| format!("line {number}"))?;
        }
    }
    match found {
        Some(identity) => Ok(Some(Transcript {
            identity,
            path: path.to_owned(),
            records: parser.records,
            raw,
            meta,
        })),
        None if explicit => bail!("no supported Claude Code or Codex session metadata"),
        None => Ok(None),
    }
}
