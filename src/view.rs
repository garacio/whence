use crate::{
    project::reject_symlink,
    snapshot::{self, blob},
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    io::{BufRead, Write},
    os::unix::ffi::OsStrExt,
    path::Path,
};

pub fn reader(root: &Path) -> Result<Connection> {
    ensure!(
        snapshot::existing(root)?,
        "no local journal in {}; run whence init",
        root.display()
    );
    reject_symlink(&root.join(".whence"))?;
    let db = Connection::open_with_flags(
        root.join(".whence/db.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute_batch("BEGIN")?;
    Ok(db)
}
pub(crate) fn has(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )?)
}
fn path_name(data: &[u8]) -> String {
    format!("{}", Path::new(std::ffi::OsStr::from_bytes(data)).display())
}

pub fn status(db: &Connection) -> Result<()> {
    if has(db, "import_stream")? {
        let (streams, records): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM import_stream),(SELECT count(*) FROM import_record)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        println!("Imported: {streams} transcripts, {records} records");
    }
    if !has(db, "live_op")? {
        println!("Live journal: not initialized");
        return Ok(());
    }
    let (ops,files,turns):(i64,i64,i64)=db.query_row("SELECT (SELECT count(*) FROM live_op),(SELECT count(*) FROM live_head),(SELECT count(*) FROM live_turn)",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    println!("Live journal: {ops} snapshots, {files} paths, {turns} recorded prompts");
    let mut stmt=db.prepare("SELECT state,provider,session,native_id,tool FROM live_call WHERE state IN ('open','interrupted') ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        println!(
            "Unfinished: {} {} {} {} {}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?
        );
    }
    Ok(())
}

fn call_label(db: &Connection, op: i64) -> Result<Vec<String>> {
    let mut stmt=db.prepare_cached("SELECT tool,native_id,provider,state FROM live_call JOIN live_candidate ON caller=id WHERE op=? ORDER BY id")?;
    Ok(stmt
        .query_map([op], |r| {
            Ok(format!(
                "{}:{} {} ({})",
                r.get::<_, String>(2)?,
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(3)?
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}
pub fn log(db: &Connection, session: Option<&str>, verbose: bool) -> Result<()> {
    if !verbose && session.is_none() {
        crate::turns::list(db, session)?;
    }
    if !verbose
        && let Some(session) = session
        && has(db, "import_stream")?
    {
        let imported: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM import_stream WHERE session_id=?)",
            [session],
            |r| r.get(0),
        )?;
        if imported {
            crate::turns::show(db, session, false)?;
        }
    }
    if verbose && has(db, "import_record")? {
        let mut stmt=db.prepare("SELECT provider,session_id,kind,native_id,tool,timestamp,paths_json FROM import_record JOIN import_stream ON id=stream_id WHERE (?1 IS NULL OR session_id=?1) ORDER BY timestamp,stream_id,line")?;
        let mut rows = stmt.query([session])?;
        while let Some(r) = rows.next()? {
            println!(
                "import {} {} {} {} {} {} {}",
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, String>(6)?
            );
        }
    }
    if !has(db, "live_op")? {
        return Ok(());
    }
    let mut stmt=db.prepare("SELECT seq,id,time,kind,author,device FROM live_op WHERE ?1 IS NULL OR EXISTS(SELECT 1 FROM live_candidate JOIN live_call ON id=caller WHERE op=seq AND session=?1) ORDER BY seq")?;
    let mut rows = stmt.query([session])?;
    let mut paths = db.prepare(
        "SELECT v.path, group_concat(e.reason || ':' || k.provider || '/' || k.tool, ',')
         FROM live_version v LEFT JOIN live_evidence e USING(op,path)
         LEFT JOIN live_call k ON k.id=e.caller WHERE v.op=?
         GROUP BY v.path ORDER BY v.path",
    )?;
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(0)?;
        let files = paths
            .query_map([seq], |r| {
                let path = path_name(&r.get::<_, Vec<u8>>(0)?);
                Ok(match r.get::<_, Option<String>>(1)? {
                    Some(evidence) => format!("{path} [{evidence}]"),
                    None => path,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !verbose {
            let names = if files.len() > 3 {
                format!("{} paths", files.len())
            } else {
                files.join(", ")
            };
            println!(
                "{}  {}  {}  {names}",
                r.get::<_, String>(2)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(3)?
            );
            continue;
        }
        println!(
            "{} {} {} {}@{} {} {}",
            r.get::<_, String>(2)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            call_label(db, seq)?.join(", "),
            files.join(", ")
        );
    }
    Ok(())
}

fn render_op(db: &Connection, seq: i64) -> Result<()> {
    let (id, kind): (String, String) =
        db.query_row("SELECT id,kind FROM live_op WHERE seq=?", [seq], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    println!("Operation {id} {kind}");
    for call in call_label(db, seq)? {
        println!("Observed during: {call}");
    }
    {
        let mut stmt=db.prepare("SELECT DISTINCT t.turn,t.prompt FROM live_candidate c JOIN live_call k ON k.id=c.caller JOIN live_turn t USING(provider,session,turn) WHERE c.op=?")?;
        for row in stmt.query_map([seq], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (turn, prompt) = row?;
            println!("Turn {turn}: {prompt}");
        }
    }
    let mut stmt=db.prepare("SELECT path,old_hash,new_hash,old_mode,new_mode FROM live_version WHERE op=? ORDER BY path")?;
    let mut rows = stmt.query([seq])?;
    while let Some(r) = rows.next()? {
        let path: Vec<u8> = r.get(0)?;
        let name = path_name(&path);
        let old: Option<String> = r.get(1)?;
        let new: Option<String> = r.get(2)?;
        let m1: Option<u32> = r.get(3)?;
        let m2: Option<u32> = r.get(4)?;
        println!("File {name}");
        if m1 != m2 {
            println!(
                "mode {} -> {}",
                m1.map(|m| format!("{m:o}"))
                    .unwrap_or_else(|| "absent".into()),
                m2.map(|m| format!("{m:o}"))
                    .unwrap_or_else(|| "absent".into())
            );
        }
        let mut proof=db.prepare_cached("SELECT reason,provider,tool,native_id FROM live_evidence JOIN live_call ON id=caller WHERE op=? AND path=?")?;
        let mut proofs = proof.query(params![seq, path])?;
        while let Some(p) = proofs.next()? {
            println!(
                "Evidence: {} {}:{} {}",
                p.get::<_, String>(0)?,
                p.get::<_, String>(1)?,
                p.get::<_, String>(2)?,
                p.get::<_, String>(3)?
            );
        }
        if old == new {
            continue;
        }
        let before = old
            .as_ref()
            .map(|h| blob(db, h))
            .transpose()?
            .unwrap_or_default();
        let after = new
            .as_ref()
            .map(|h| blob(db, h))
            .transpose()?
            .unwrap_or_default();
        match (std::str::from_utf8(&before), std::str::from_utf8(&after)) {
            (Ok(a), Ok(b)) if !a.contains('\0') && !b.contains('\0') => {
                let diff = similar::TextDiff::from_lines(a, b);
                print!(
                    "{}",
                    diff.unified_diff().header(
                        if old.is_some() { &name } else { "/dev/null" },
                        if new.is_some() { &name } else { "/dev/null" }
                    )
                );
            }
            _ => println!("binary: {:?} -> {:?}", old, new),
        }
    }
    Ok(())
}

fn imported_prompt(
    db: &Connection,
    provider: &str,
    stream: i64,
    path: &str,
    line: usize,
    id: &str,
) -> Result<()> {
    let Some(reader) = crate::archive::indexed_reader(db, stream)? else {
        println!(
            "  Transcript unavailable in SQLite: {path}. If the file exists, run whence import."
        );
        return Ok(());
    };
    let raw = reader
        .lines()
        .nth(line.checked_sub(1).context("invalid transcript line")?)
        .context("transcript line no longer exists; re-run whence import")??;
    let row: serde_json::Value = serde_json::from_str(&raw)?;
    let content = match provider {
        "claude" if row["type"] == "user" && row["uuid"] == id => &row["message"]["content"],
        "codex"
            if row["type"] == "event_msg"
                && row["payload"]["item"]["type"] == "UserMessage"
                && row["payload"]["item"]["id"] == id =>
        {
            &row["payload"]["item"]["content"]
        }
        "codex"
            if row["type"] == "event_msg"
                && row["payload"]["type"] == "user_message"
                && id == format!("line-{line}") =>
        {
            &row["payload"]["message"]
        }
        _ => bail!("prompt at {path}:{line} differs from the index; re-run whence import"),
    };
    if let Some(text) = content.as_str() {
        println!("  {text}");
    }
    if let Some(blocks) = content.as_array() {
        for block in blocks {
            if let Some(text) = block["text"].as_str() {
                println!("  {text}");
            }
        }
    }
    Ok(())
}

pub fn show(db: &Connection, id: Option<&str>, verbose: bool) -> Result<()> {
    let Some(id) = id else {
        if !crate::turns::list(db, None)? {
            println!("No sessions recorded.");
        }
        return Ok(());
    };
    let found_dialogue = crate::turns::show(db, id, verbose)?;
    let mut found = found_dialogue;
    if has(db, "live_op")? {
        let mut stmt=db.prepare("SELECT seq FROM live_op WHERE id=?1 OR EXISTS(SELECT 1 FROM live_candidate c JOIN live_call k ON k.id=c.caller WHERE c.op=seq AND k.turn=?1) ORDER BY seq")?;
        for seq in stmt.query_map([id], |r| r.get(0))? {
            found = true;
            render_op(db, seq?)?;
        }
        if !found {
            let mut stmt = db.prepare("SELECT prompt FROM live_turn WHERE turn=?")?;
            for p in stmt.query_map([id], |r| r.get::<_, String>(0))? {
                println!("Turn {id}: {}", p?);
                found = true;
            }
        }
    }
    if (verbose || !found) && has(db, "import_record")? {
        let mut stmt=db.prepare("SELECT provider,session_id,kind,transcript_path,line,paths_json,native_id,tool,stream_id FROM import_record JOIN import_stream ON id=stream_id WHERE native_id=?1 OR turn_id=?1 OR session_id=?1 ORDER BY stream_id,line")?;
        let mut rows = stmt.query([id])?;
        while let Some(r) = rows.next()? {
            found = true;
            println!(
                "import {} {} {} {}:{} {} {} {}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?.unwrap_or_default()
            );
            if !found_dialogue && r.get::<_, String>(2)? == "prompt" {
                let path = r.get::<_, String>(3)?;
                let line = r.get::<_, usize>(4)?;
                imported_prompt(
                    db,
                    &r.get::<_, String>(0)?,
                    r.get(8)?,
                    &path,
                    line,
                    &r.get::<_, String>(6)?,
                )
                .with_context(|| format!("read prompt at {path}:{line}"))?;
            }
        }
    }
    if !found {
        bail!("unknown ID: {id}. Run whence show to list sessions or whence log to list records.")
    }
    std::io::stdout().flush().context("flush show output")?;
    Ok(())
}
