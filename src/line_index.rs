use crate::{snapshot::blob, view::has};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction, params};
use similar::{Algorithm, DiffTag, capture_diff_slices};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS line_index_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), last_op INTEGER NOT NULL
);
INSERT OR IGNORE INTO line_index_state VALUES(1,0);
CREATE TABLE IF NOT EXISTS line_run (
    op INTEGER NOT NULL, path BLOB NOT NULL, first INTEGER NOT NULL CHECK(first>=1),
    last INTEGER NOT NULL CHECK(last>=first), origin INTEGER NOT NULL REFERENCES live_op(seq),
    PRIMARY KEY(op,path,first), FOREIGN KEY(op,path) REFERENCES live_version(op,path)
) WITHOUT ROWID;";

pub fn current(db: &Connection) -> Result<bool> {
    if !has(db, "line_index_state")? {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT last_op=(SELECT max(seq) FROM live_op) FROM line_index_state WHERE singleton=1",
        [],
        |r| r.get(0),
    )?)
}

// A watermark also covers versions without lines (deletions, binary files and empty files).
// Older binaries may add snapshots after migration. Catch up from the same ordered log.
pub fn sync(tx: &Transaction<'_>) -> Result<()> {
    if current(tx)? {
        return Ok(());
    }
    tx.execute_batch(SCHEMA)?;
    let last: i64 = tx.query_row(
        "SELECT last_op FROM line_index_state WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let mut stmt = tx.prepare(
        "SELECT op,path,old_hash,old_mode,new_hash FROM live_version
        WHERE op>? AND new_hash IS NOT NULL AND (new_mode & ?)=? ORDER BY op,path",
    )?;
    let mut rows = stmt.query(params![last, libc::S_IFMT, libc::S_IFREG])?;
    while let Some(row) = rows.next()? {
        let op: i64 = row.get(0)?;
        let path: Vec<u8> = row.get(1)?;
        let old: Option<String> = row.get(2)?;
        let old_mode: Option<u32> = row.get(3)?;
        let new: String = row.get(4)?;
        let parent = old.filter(|_| old_mode.is_some_and(|m| m & libc::S_IFMT == libc::S_IFREG));
        index_version(tx, op, &path, parent.as_deref(), &new).with_context(|| {
            format!(
                "indexing snapshot {op}, path {}",
                String::from_utf8_lossy(&path)
            )
        })?;
    }
    tx.execute(
        "UPDATE line_index_state SET last_op=(SELECT max(seq) FROM live_op) WHERE singleton=1",
        [],
    )?;
    Ok(())
}

pub fn text(data: &[u8]) -> Option<&str> {
    std::str::from_utf8(data).ok().filter(|s| !s.contains('\0'))
}

fn index_version(
    db: &Connection,
    op: i64,
    path: &[u8],
    old: Option<&str>,
    new: &str,
) -> Result<()> {
    let previous = if let Some(hash) = old {
        let (prev, stored): (i64, Option<String>) = db.query_row(
            "SELECT op,new_hash FROM live_version
            WHERE path=? AND op<? ORDER BY op DESC LIMIT 1",
            params![path, op],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(stored.as_deref() == Some(hash), "broken version chain");
        if hash == new {
            db.execute("INSERT INTO line_run SELECT ?,path,first,last,origin FROM line_run WHERE path=? AND op=?",params![op,path,prev])?;
            return Ok(());
        }
        Some((prev, hash))
    } else {
        None
    };
    let bytes = blob(db, new)?;
    let Some(after) = text(&bytes) else {
        return Ok(());
    };
    let count = after.lines().count();
    if count == 0 {
        return Ok(());
    }
    let mut insert =
        db.prepare_cached("INSERT INTO line_run(op,path,first,last,origin) VALUES(?,?,?,?,?)")?;
    let prior_bytes;
    let prior_text = if let Some((prev, hash)) = previous {
        prior_bytes = blob(db, hash)?;
        text(&prior_bytes).map(|s| (prev, s))
    } else {
        None
    };
    let Some((prev, before)) = prior_text else {
        insert.execute(params![op, path, 1, count, op])?;
        return Ok(());
    };
    let before: Vec<_> = before.lines().collect();
    let after: Vec<_> = after.lines().collect();
    let mut origins = Vec::with_capacity(before.len());
    let mut stmt = db.prepare_cached(
        "SELECT first,last,origin FROM line_run WHERE path=? AND op=? ORDER BY first",
    )?;
    let mut rows = stmt.query(params![path, prev])?;
    while let Some(row) = rows.next()? {
        let first: usize = row.get(0)?;
        let last: usize = row.get(1)?;
        ensure!(
            first == origins.len() + 1 && last >= first && last <= before.len(),
            "invalid prior line ranges"
        );
        origins.resize(last, row.get::<_, i64>(2)?);
    }
    ensure!(origins.len() == before.len(), "incomplete prior line map");
    let mut next = vec![op; after.len()];
    for edit in capture_diff_slices(Algorithm::Myers, &before, &after) {
        let (tag, left, right) = edit.as_tag_tuple();
        if tag == DiffTag::Equal {
            next[right].copy_from_slice(&origins[left]);
        }
    }
    let mut first = 1;
    for run in next.chunk_by(|a, b| a == b) {
        let last = first + run.len() - 1;
        insert.execute(params![op, path, first, last, run[0]])?;
        first = last + 1;
    }
    Ok(())
}
