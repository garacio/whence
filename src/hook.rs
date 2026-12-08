use crate::{
    evidence,
    project::{open_journal, reject_symlink},
    snapshot,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::{
    env,
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

fn text<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    p[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}
fn seq(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT max(seq) FROM live_op", [], |r| r.get(0))?)
}

fn handle(root: &Path, provider: Option<&str>) -> Result<()> {
    if !snapshot::existing(root)? {
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    let (_lock, mut db) = open_journal(root)?;
    let initialized: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='live_op')",
        [],
        |r| r.get(0),
    )?;
    if !initialized {
        return Ok(());
    }
    let p: Value = serde_json::from_slice(&input).context("parse hook input")?;
    let provider = match provider {
        Some(name @ ("claude" | "codex")) => name,
        Some(name) => bail!("unknown hook provider: {name}"),
        None => match (p.get("prompt_id"), p.get("turn_id")) {
            (Some(_), None) => "claude",
            (None, Some(_)) => "codex",
            _ => bail!("hook payload does not identify its provider; pass claude or codex"),
        },
    };
    let event = text(&p, "hook_event_name")?;
    let session = text(&p, "session_id")?;
    let cwd = Path::new(text(&p, "cwd")?);
    ensure!(cwd.is_absolute(), "relative hook cwd");
    let turn = p[if provider == "codex" {
        "turn_id"
    } else {
        "prompt_id"
    }]
    .as_str();
    let tx = db.transaction()?;
    crate::archive::schema(&tx)?;
    tx.execute("INSERT INTO hook_event(provider,session,turn,event,payload,last_reply) VALUES(?,?,?,?,?,?)",
        params![provider,session,turn,event,zstd::encode_all(input.as_slice(),3)?,p["last_assistant_message"].as_str()])?;
    tx.commit()?;
    let mut tx = db.transaction()?;
    let host = crate::lifecycle::Host::current()?;
    if let Some(host) = &host {
        host.reap(&tx)?;
    }
    // A text-only turn may have no live_call from which show can recover this path.
    if matches!(event, "SessionStart" | "UserPromptSubmit")
        && p["agent_id"].is_null()
        && let Some(path) = p["transcript_path"].as_str().filter(|s| !s.is_empty())
    {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS live_session_transcript (
            provider TEXT NOT NULL, session TEXT NOT NULL, path TEXT NOT NULL,
            PRIMARY KEY(provider,session,path))",
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO live_session_transcript VALUES(?,?,?)",
            params![provider, session, path],
        )?;
    }
    let tool_event = matches!(
        event,
        "PreToolUse" | "PostToolUse" | "PostToolUseFailure" | "PermissionDenied"
    );
    let old = if tool_event {
        let native = text(&p, "tool_use_id")?;
        let old: Option<(i64, String, Option<i64>)> = tx
            .query_row(
                "SELECT id,state,start_seq FROM live_call WHERE provider=? AND session=? AND native_id=?",
                params![provider, session, native],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if old.as_ref().is_some_and(|(_, state, _)| {
            event == "PreToolUse" || state != "open" && state != "interrupted"
        }) {
            // A repeat delivery still has a raw payload, but must not create
            // another snapshot or alter the completed tool call.
            tx.commit()?;
            return archive_event(&mut db, &p, provider, session, event);
        }
        old
    } else {
        None
    };
    let edits = if tool_event {
        evidence::edits(root, cwd, text(&p, "tool_name")?, &p["tool_input"])
    } else {
        Default::default()
    };
    tx.execute_batch("CREATE TABLE IF NOT EXISTS hook_scan_gap(singleton INTEGER PRIMARY KEY CHECK(singleton=1));
        CREATE TABLE IF NOT EXISTS call_scan_gap(caller INTEGER PRIMARY KEY REFERENCES live_call(id))")?;
    let gap: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM hook_scan_gap)", [], |r| {
        r.get(0)
    })?;
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_call WHERE state='open')",
        [],
        |r| r.get(0),
    )?;
    let reason = if gap {
        "unknown"
    } else if pending {
        "observed"
    } else if !tool_event || event == "PreToolUse" {
        "external"
    } else {
        "unknown"
    };
    let scan = {
        let point = tx.savepoint()?;
        match snapshot::scan(&point, root, reason, &edits.keys().cloned().collect()) {
            Ok(op) => {
                point.commit()?;
                Ok(op)
            }
            Err(err) => {
                point.finish()?;
                Err(err)
            }
        }
    };
    let observed = scan.as_ref().ok().copied().flatten();
    if scan.is_err() {
        tx.execute("INSERT OR IGNORE INTO hook_scan_gap VALUES(1)", [])?;
        // No call spanning a missed boundary can attest to an exact transition.
        tx.execute(
            "INSERT OR IGNORE INTO call_scan_gap SELECT id FROM live_call WHERE state='open'",
            [],
        )?;
    } else if gap {
        tx.execute("DELETE FROM hook_scan_gap", [])?;
        if let Some(op) = observed {
            tx.execute("DELETE FROM live_candidate WHERE op=?", [op])?;
        }
    }
    let mut link = None;
    if tool_event {
        let native = text(&p, "tool_use_id")?;
        let tool = text(&p, "tool_name")?;
        let marker = if scan.is_ok() { Some(seq(&tx)?) } else { None };
        let caller = if let Some((id, _, _)) = old {
            id
        } else {
            tx.execute("INSERT INTO live_call(provider,session,native_id,turn,agent,tool,transcript,state,start_seq) VALUES(?,?,?,?,?,?,?,'open',?)",
                params![provider,session,native,turn,p["agent_id"].as_str(),tool,p["transcript_path"].as_str(),(event=="PreToolUse").then_some(marker)])?;
            let id = tx.last_insert_rowid();
            if event == "PreToolUse"
                && let Some(host) = &host
            {
                host.record(&tx, id, provider)?;
            }
            id
        };
        if event != "PreToolUse" {
            if !gap
                && old.as_ref().is_none_or(|(_, s, _)| s == "open")
                && let Some(op) = observed
            {
                tx.execute(
                    "INSERT OR IGNORE INTO live_candidate VALUES(?,?)",
                    params![op, caller],
                )?;
            }
            let state = match event {
                "PostToolUse" => "post",
                "PermissionDenied" => "denied",
                _ => "failed",
            };
            tx.execute(
                "UPDATE live_call SET state=?,end_seq=? WHERE id=?",
                params![state, marker, caller],
            )?;
            let continuous = !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM call_scan_gap WHERE caller=?)",
                [caller],
                |r| r.get::<_, bool>(0),
            )?;
            link = Some((
                caller,
                continuous
                    && scan.is_ok()
                    && !gap
                    && event == "PostToolUse"
                    && old.is_some_and(|(_, ref state, start)| state == "open" && start.is_some()),
            ));
        }
    } else {
        match event {
            "UserPromptSubmit" => {
                if let Some(turn) = turn {
                    tx.execute(
                        "INSERT OR IGNORE INTO live_turn VALUES(?,?,?,?)",
                        params![
                            provider,
                            session,
                            turn,
                            p["prompt"].as_str().context("missing prompt")?
                        ],
                    )?;
                    tx.execute("UPDATE live_call SET state='interrupted' WHERE provider=? AND session=? AND state='open' AND agent IS NULL AND turn IS NOT ?",params![provider,session,turn])?;
                }
            }
            "Interrupt" | "SessionEnd" | "Stop" => {
                tx.execute("UPDATE live_call SET state='interrupted' WHERE provider=? AND session=? AND state='open' AND (?='SessionEnd' OR turn IS ? OR ? IS NULL)",params![provider,session,event,turn,turn])?;
            }
            "SubagentStop" => {
                let agent = text(&p, "agent_id")?;
                tx.execute("UPDATE live_call SET state='interrupted' WHERE provider=? AND session=? AND agent=? AND state='open'",
                    params![provider, session, agent])?;
                if let Some(path) = p["agent_transcript_path"].as_str() {
                    tx.execute("UPDATE live_call SET transcript=? WHERE provider=? AND session=? AND agent=?",params![path,provider,session,agent])?;
                }
            }
            "SessionStart" => {}
            _ => bail!("unsupported hook event {event}"),
        }
    }
    tx.commit()?;
    // Each derived operation has its own transaction. Report every failure after
    // the independent work, while retaining the event and its lifecycle transition.
    let mut errors = Vec::new();
    if let Err(e) = scan {
        errors.push(format!("snapshot: {e:#}"));
    }
    if let Some((caller, verified)) = link {
        let tx = db.transaction()?;
        match evidence::link(&tx, caller, &edits, verified) {
            Ok(()) => tx.commit()?,
            Err(e) => errors.push(format!("link evidence: {e:#}")),
        }
    }
    let tx = db.transaction()?;
    match crate::line_index::sync(&tx) {
        Ok(()) => tx.commit()?,
        Err(e) => {
            tx.rollback()?;
            errors.push(format!("index lines: {e:#}"));
        }
    }
    if let Err(e) = archive_event(&mut db, &p, provider, session, event) {
        errors.push(format!("archive: {e:#}"));
    }
    ensure!(
        errors.is_empty(),
        "{provider} {event} in session {session}: {}",
        errors.join("; ")
    );
    Ok(())
}

fn archive_event(
    db: &mut Connection,
    p: &Value,
    provider: &str,
    session: &str,
    event: &str,
) -> Result<()> {
    let tx = db.transaction()?;
    let terminal = matches!(event, "Stop" | "SessionEnd" | "SubagentStop");
    let mut paths = std::collections::BTreeSet::new();
    for field in ["transcript_path", "agent_transcript_path"] {
        if let Some(path) = p[field].as_str().filter(|s| !s.is_empty()) {
            let agent = p["agent_id"].as_str();
            tx.execute(
                "INSERT OR IGNORE INTO hook_stream VALUES(?,?,?,COALESCE(?,''))",
                params![provider, session, path, agent],
            )?;
            paths.insert((path.to_owned(), agent.map(str::to_owned)));
        }
    }
    if event == "SessionEnd" || (event == "Stop" && paths.is_empty()) {
        let mut links = String::from(
            "SELECT path,NULLIF(agent,'') FROM hook_stream WHERE provider=?1 AND session=?2
             UNION SELECT transcript,agent FROM live_call WHERE provider=?1 AND session=?2
             AND transcript IS NOT NULL AND transcript!=''",
        );
        if crate::view::has(&tx, "live_session_transcript")? {
            links.push_str(" UNION SELECT path,NULL FROM live_session_transcript WHERE provider=?1 AND session=?2");
        }
        let mut stmt = tx.prepare(&links)?;
        for link in stmt.query_map(params![provider, session], |r| Ok((r.get(0)?, r.get(1)?)))? {
            paths.insert(link?);
        }
    }
    tx.commit()?;
    for (path, agent) in paths {
        let tx = db.transaction()?;
        crate::archive::capture(&tx, provider, session, agent.as_deref(), &path, terminal)
            .with_context(|| format!("archive {path}"))?;
        tx.commit()?;
    }
    Ok(())
}

pub fn run(root: &Path, provider: Option<&str>) -> Result<()> {
    if env::var_os("WHENCE_INTERNAL").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Ok(());
    }
    let result = handle(root, provider);
    if let Err(err) = &result
        && root.join(".whence").is_dir()
    {
        let path = root.join(".whence/hook.log");
        reject_symlink(&root.join(".whence"))?;
        let mut log = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| format!("hook failed: {err:#}; opening {}", path.display()))?;
        writeln!(
            log,
            "{}",
            serde_json::json!({"severity":"ERROR","operation":"hook","provider":provider,"root":root,"error":format!("{err:#}")})
        )?;
    }
    result
}
