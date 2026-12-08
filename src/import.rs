use crate::project::{open_journal, project_root};
use crate::transcript::{self, Transcript};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Transaction, params};
use std::collections::BTreeSet;
use std::env;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

fn history_dir(variable: &str, default: &str) -> Result<PathBuf> {
    if let Some(value) = env::var_os(variable) {
        ensure!(!value.is_empty(), "{variable} is empty");
        return Ok(PathBuf::from(value));
    }
    Ok(PathBuf::from(env::var_os("HOME").context("HOME is missing")?).join(default))
}

fn discover() -> Result<BTreeSet<PathBuf>> {
    let claude = history_dir("CLAUDE_CONFIG_DIR", ".claude")?;
    let codex = history_dir("CODEX_HOME", ".codex")?;
    let mut paths = BTreeSet::new();
    for (dir, rollout) in [
        (claude.join("projects"), false),
        (codex.join("sessions"), true),
        (codex.join("archived_sessions"), true),
    ] {
        if !dir.try_exists()? {
            continue;
        }
        for entry in WalkDir::new(&dir) {
            let entry = entry.with_context(|| format!("scan {}", dir.display()))?;
            let path = entry.path();
            if !entry.file_type().is_file() || path.extension().is_none_or(|s| s != "jsonl") {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            let is_transcript = if rollout {
                name.starts_with("rollout-")
            } else {
                entry.depth() == 2
                    || path
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|n| n == "subagents")
            };
            if is_transcript {
                paths.insert(path.canonicalize()?);
            }
        }
    }
    Ok(paths)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS import_stream (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    session_id TEXT NOT NULL,
    agent_id TEXT,
    cwd TEXT NOT NULL,
    transcript_path TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS import_stream_identity
ON import_stream(provider, session_id, COALESCE(agent_id, ''));
CREATE TABLE IF NOT EXISTS import_record (
    stream_id INTEGER NOT NULL REFERENCES import_stream(id),
    kind TEXT NOT NULL,
    native_id TEXT NOT NULL,
    line INTEGER NOT NULL CHECK(line > 0),
    turn_id TEXT,
    tool TEXT,
    timestamp TEXT,
    paths_json TEXT NOT NULL,
    PRIMARY KEY(stream_id, line, kind, native_id)
);
CREATE INDEX IF NOT EXISTS import_record_native ON import_record(native_id);
CREATE TABLE IF NOT EXISTS import_archive(
    stream_id INTEGER PRIMARY KEY REFERENCES import_stream(id),
    archive INTEGER NOT NULL REFERENCES transcript_archive(id)
);
";

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

fn save(tx: &Transaction<'_>, stream: &Transcript, archive: i64) -> Result<()> {
    let meta = &stream.identity;
    let key=tx.query_row("INSERT INTO import_stream(provider,session_id,agent_id,cwd,transcript_path)
        VALUES (?1,?2,?3,?4,?5) ON CONFLICT DO UPDATE SET cwd=excluded.cwd, transcript_path=excluded.transcript_path
        RETURNING id",params![meta.provider,meta.session,meta.agent,path_str(&meta.cwd)?,path_str(&stream.path)?],|row|row.get::<_,i64>(0))?;
    tx.execute("DELETE FROM import_record WHERE stream_id=?1", [key])?;
    tx.execute(
        "INSERT OR REPLACE INTO import_archive VALUES (?,?)",
        params![key, archive],
    )?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO import_record(stream_id,kind,native_id,line,turn_id,tool,timestamp,paths_json)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
    )?;
    for r in &stream.records {
        insert.execute(params![
            key,
            r.kind,
            r.id,
            r.line,
            r.turn,
            r.tool,
            r.timestamp,
            serde_json::to_string(&r.paths)?
        ])?;
    }
    Ok(())
}

pub fn run(files: Vec<PathBuf>, dry_run: bool) -> Result<()> {
    let root = project_root()?;
    let explicit = !files.is_empty();
    let paths = if explicit {
        files
            .into_iter()
            .map(|p| {
                p.canonicalize()
                    .with_context(|| format!("open {}", p.display()))
            })
            .collect::<Result<BTreeSet<_>>>()?
    } else {
        discover()?
    };
    // Serialize the read and write together so a slower concurrent import cannot publish a stale index.
    let mut journal = if dry_run {
        None
    } else {
        Some(open_journal(&root)?)
    };
    let tx = journal
        .as_mut()
        .map(|(_, db)| db.transaction())
        .transpose()?;
    if let Some(tx) = &tx {
        tx.execute_batch(SCHEMA)?;
        crate::archive::schema(tx)?;
    }
    let mut records = 0;
    let mut seen = BTreeSet::new();
    for path in paths {
        let Some(stream) = transcript::read(&path, &root, explicit)
            .with_context(|| format!("import {}", path.display()))?
        else {
            continue;
        };
        let id = &stream.identity;
        if !seen.insert((id.provider, id.session.clone(), id.agent.clone())) {
            bail!(
                "multiple transcripts for session {} and agent {:?}; select the intended file explicitly",
                id.session,
                id.agent
            )
        }
        records += stream.records.len();
        if let Some(tx) = &tx {
            let archive = crate::archive::imported(tx, &stream)
                .with_context(|| format!("archive {}", path.display()))?;
            save(tx, &stream, archive).with_context(|| format!("index {}", path.display()))?;
        }
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    println!(
        "{}: transcripts={}, records={}, project={}",
        if dry_run { "dry-run" } else { "archived" },
        seen.len(),
        records,
        root.display()
    );
    Ok(())
}
