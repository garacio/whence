use crate::{
    line_index,
    project::open_journal,
    view::{has, reader},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    fs::OpenOptions,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

fn target(arg: &Path) -> Result<(&Path, Option<usize>)> {
    let raw = arg.as_os_str().as_bytes();
    if let Some(pos) = raw.iter().rposition(|&b| b == b':') {
        let suffix = &raw[pos + 1..];
        if !suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit) {
            let line = std::str::from_utf8(suffix)?
                .parse()
                .context("invalid line number")?;
            ensure!(line > 0, "line numbers start at 1");
            ensure!(pos > 0, "missing file path");
            return Ok((Path::new(OsStr::from_bytes(&raw[..pos])), Some(line)));
        }
    }
    Ok((arg, None))
}

struct Call {
    provider: String,
    session: String,
    tool: String,
    native: String,
    reason: Option<String>,
    turn: Option<String>,
    prompt: Option<String>,
    transcript: Option<PathBuf>,
    agent: Option<String>,
}
struct Origin {
    id: String,
    kind: String,
    calls: Vec<Call>,
}
impl Origin {
    fn load(db: &Connection, op: i64, path: &[u8]) -> Result<Self> {
        let (id, kind) = db.query_row("SELECT id,kind FROM live_op WHERE seq=?", [op], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        let mut stmt = db.prepare_cached(
            "SELECT k.provider,k.session,k.tool,k.native_id,e.reason,k.turn,t.prompt,k.transcript,k.agent
            FROM live_candidate c JOIN live_call k ON k.id=c.caller
            LEFT JOIN live_evidence e ON e.op=c.op AND e.caller=c.caller AND e.path=?1
            LEFT JOIN live_turn t ON t.provider=k.provider AND t.session=k.session AND t.turn=k.turn
            WHERE c.op=?2 ORDER BY k.id",
        )?;
        let calls = stmt
            .query_map(params![path, op], |r| {
                Ok(Call {
                    provider: r.get(0)?,
                    session: r.get(1)?,
                    tool: r.get(2)?,
                    native: r.get(3)?,
                    reason: r.get(4)?,
                    turn: r.get(5)?,
                    prompt: r.get(6)?,
                    transcript: r.get::<_, Option<String>>(7)?.map(PathBuf::from),
                    agent: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { id, kind, calls })
    }
    fn label(&self) -> String {
        match self.kind.as_str() {
            "baseline" | "external" => self.kind.clone(),
            _ => {
                let mut matches = self
                    .calls
                    .iter()
                    .filter(|c| c.reason.as_deref() == Some("content-match"));
                match (matches.next(), matches.next()) {
                    (Some(c), None) => format!("agent  {}/{}  (content-match)", c.provider, c.tool),
                    _ => "unknown".into(),
                }
            }
        }
    }
    fn details(&self, db: &Connection) -> Result<()> {
        for c in &self.calls {
            println!(
                "{}  {}:{}  {}",
                c.reason.as_deref().unwrap_or("observed during call"),
                c.provider,
                c.tool,
                c.native
            );
            println!("  Session {}", c.session);
            if let Some(turn) = &c.turn {
                println!("  Turn {turn}");
            }
            if let Some(p) = &c.prompt {
                println!("  Prompt: {p}");
            }
            if let Some(path) = &c.transcript {
                let mut owners = std::collections::BTreeSet::from([c.session.clone()]);
                if c.provider == "codex"
                    && let Some(agent) = &c.agent
                {
                    owners.insert(agent.clone());
                }
                let readers = crate::archive::readers(
                    db,
                    &c.provider,
                    path.to_str().context("invalid transcript path")?,
                    &owners,
                )?;
                if readers.is_empty() {
                    println!("  Transcript: {} (unavailable in SQLite)", path.display());
                    continue;
                }
                let mut lines = Vec::new();
                for reader in readers {
                    lines = crate::transcript::call_lines(reader, &c.provider, &c.native)
                        .with_context(|| format!("locate call in archive of {}", path.display()))?;
                    if !lines.is_empty() {
                        break;
                    }
                }
                if lines.is_empty() {
                    println!("  Transcript: {} (no matching call)", path.display());
                }
                for line in lines {
                    println!("  Archived transcript: {}:{line}", path.display());
                }
            }
        }
        Ok(())
    }
}

// Look only within the current lifetime of this regular file. The first
// identical snapshot is a historical reference, not evidence about the writer.
fn earlier_match(db: &Connection, key: &[u8], hash: &str, before: i64) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT op FROM live_version WHERE path=?1 AND new_hash=?2 AND op<?3
         AND op > COALESCE((SELECT max(op) FROM live_version WHERE path=?1 AND op<?3
            AND (new_mode IS NULL OR (new_mode & ?4) != ?5)),0)
         ORDER BY op LIMIT 1",
            params![key, hash, before, libc::S_IFMT, libc::S_IFREG],
            |r| r.get(0),
        )
        .optional()?)
}

fn observation(db: &Connection, op: i64) -> Result<String> {
    let (id, kind, time): (String, String, String) =
        db.query_row("SELECT id,kind,time FROM live_op WHERE seq=?", [op], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    Ok(format!("{id}  {kind}  {time}"))
}

fn explain(
    db: &Connection,
    root: &Path,
    rel: &Path,
    line: Option<usize>,
    shared: bool,
) -> Result<()> {
    let key = rel.as_os_str().as_bytes();
    let version = db
        .query_row(
            "SELECT op,new_hash,new_mode FROM live_version WHERE path=? ORDER BY op DESC LIMIT 1",
            [key],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<u32>>(2)?,
                ))
            },
        )
        .optional()?;
    if version.is_none() && shared {
        return Ok(());
    }
    let (op, hash, mode) =
        version.with_context(|| format!("{} has no local snapshot", rel.display()))?;
    let hash = hash.context("path is deleted in the latest snapshot")?;
    ensure!(
        mode.is_some_and(|m| m & libc::S_IFMT == libc::S_IFREG),
        "line lookup requires a regular file"
    );
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(rel))?;
    ensure!(
        file.metadata()?.is_file(),
        "current path is not a regular file"
    );
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let working_hash = blake3::hash(&data).to_hex();
    let contents =
        line_index::text(&data).context("line lookup requires UTF-8 text without NUL bytes")?;
    let recorded = working_hash.as_str() == hash;
    // Mode-only snapshots don't reset the time at which these bytes were observed.
    let transition = if recorded {
        db.query_row(
            "SELECT op FROM live_version WHERE path=?1 AND op<=?2 AND
                (new_hash IS NOT old_hash OR (new_mode & ?3) IS NOT (old_mode & ?3))
             ORDER BY op DESC LIMIT 1",
            params![key, op, libc::S_IFMT],
            |r| r.get(0),
        )?
    } else {
        op
    };
    let earlier = earlier_match(db, key, working_hash.as_str(), transition)?;
    if !recorded && earlier.is_none() && shared {
        return Ok(());
    }
    ensure!(
        recorded || earlier.is_some(),
        "{} has unrecorded changes; no earlier snapshot of this path matches the current bytes",
        rel.display()
    );
    let value = line
        .map(|n| {
            contents.lines().nth(n - 1).with_context(|| {
                format!("line {n} out of range ({} lines)", contents.lines().count())
            })
        })
        .transpose()?;
    if let (Some(n), Some(text)) = (line, value) {
        println!("{}:{n}  {text}", rel.display());
    } else {
        println!("{}", rel.display());
    }

    if !recorded {
        println!("Unrecorded change; cause unknown.");
    } else {
        if earlier.is_some() {
            println!("Return observed: {}", observation(db, transition)?);
            println!("Observed line provenance:");
        }
        render_lines(db, key, op, line, contents.is_empty())?;
    }
    if let Some(matched) = earlier {
        println!("Earlier identical file: {}", observation(db, matched)?);
        println!("Historical line provenance:");
        render_lines(db, key, matched, line, contents.is_empty())?;
    }
    Ok(())
}

fn render_lines(
    db: &Connection,
    key: &[u8],
    op: i64,
    line: Option<usize>,
    empty: bool,
) -> Result<()> {
    if let Some(line) = line {
        let origin:i64=db.query_row("SELECT origin FROM line_run WHERE op=? AND path=? AND first<=?3 AND last>=?3 ORDER BY first DESC LIMIT 1",params![op,key,line],|r|r.get(0)).context("missing line provenance")?;
        let info = Origin::load(db, origin, key)?;
        println!("{}  {}", info.label(), info.id);
        info.details(db)?;
    } else {
        let mut stmt = db.prepare(
            "SELECT first,last,origin FROM line_run WHERE op=? AND path=? ORDER BY first",
        )?;
        let mut rows = stmt.query(params![op, key])?;
        let mut origins = HashMap::new();
        while let Some(r) = rows.next()? {
            let (first, last, id): (usize, usize, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            if let std::collections::hash_map::Entry::Vacant(entry) = origins.entry(id) {
                entry.insert(Origin::load(db, id, key)?);
            }
            let origin = &origins[&id];
            let range = if first == last {
                first.to_string()
            } else {
                format!("{first}-{last}")
            };
            println!("{range}  {}  {}", origin.label(), origin.id);
        }
        if empty {
            println!("Empty file");
        }
    }
    Ok(())
}

pub fn run(root: &Path, arg: &Path) -> Result<()> {
    let (path, line) = target(arg)?;
    let full = env::current_dir()?.join(path);
    let name = full.file_name().context("expected a file name")?;
    let parent = full
        .parent()
        .context("expected a file path")?
        .canonicalize()?;
    let rel = parent
        .strip_prefix(root)
        .context("path is outside the project")?
        .join(name);
    let decisions = match line {
        Some(n) => crate::decision::lookup(root, &rel, n)?,
        None => Vec::new(),
    };
    let shared = !decisions.is_empty();
    for (path, body) in decisions {
        println!("Decision  {path}\n{body}");
    }
    let db = if crate::snapshot::existing(root)? {
        Some(reader(root)?)
    } else {
        None
    };
    let live = match &db {
        Some(db) => has(db, "live_op")?,
        None => false,
    };
    if !live {
        if shared {
            return Ok(());
        }
        if let Some(n) = line {
            ensure!(
                std::fs::symlink_metadata(root.join(&rel))?.is_file(),
                "line lookup requires a regular file"
            );
            let bytes = std::fs::read(root.join(&rel))?;
            let text = line_index::text(&bytes)
                .context("line lookup requires UTF-8 text without NUL bytes")?;
            ensure!(text.lines().nth(n - 1).is_some(), "line {n} out of range");
            println!("{}:{n}  No shared decision recorded.", rel.display());
            return Ok(());
        }
        anyhow::bail!(
            "use whence why FILE:LINE for shared decisions, or whence init for local snapshots"
        );
    }
    let db = db.context("missing local journal")?;
    if line_index::current(&db)? {
        return explain(&db, root, &rel, line, shared);
    }
    drop(db);
    let (_lock, mut db) = open_journal(root)?;
    let tx = db.transaction()?;
    line_index::sync(&tx)?;
    tx.commit()?;
    explain(&reader(root)?, root, &rel, line, shared)
}
