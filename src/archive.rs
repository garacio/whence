//! Local transcript storage. JSONL is an ingestion format; the reader below
//! streams an immutable SQLite snapshot without reopening the source file.
use crate::{transcript, view::has};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::{
    collections::BTreeSet,
    fs::{Metadata, OpenOptions},
    io::{self, BufReader, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

const BLOCK: usize = 256 * 1024;
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS transcript_archive(
 id INTEGER PRIMARY KEY, provider TEXT NOT NULL,session TEXT NOT NULL,path TEXT NOT NULL,
 size INTEGER NOT NULL,dev INTEGER NOT NULL,ino INTEGER NOT NULL,mtime INTEGER NOT NULL,ctime INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS transcript_by_path ON transcript_archive(provider,path,id);
CREATE TABLE IF NOT EXISTS transcript_blob(hash BLOB PRIMARY KEY,compressed BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS transcript_part(archive INTEGER REFERENCES transcript_archive(id),part INTEGER,
 hash BLOB NOT NULL REFERENCES transcript_blob(hash),PRIMARY KEY(archive,part)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS transcript_part_hash ON transcript_part(hash);
CREATE TABLE IF NOT EXISTS hook_event(id INTEGER PRIMARY KEY,provider TEXT NOT NULL,session TEXT NOT NULL,
 turn TEXT, event TEXT NOT NULL, payload BLOB NOT NULL, last_reply TEXT);
CREATE TABLE IF NOT EXISTS hook_stream(provider TEXT NOT NULL,session TEXT NOT NULL,path TEXT NOT NULL,
 agent TEXT NOT NULL, PRIMARY KEY(provider,session,path,agent)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS hook_reply ON hook_event(provider,session,turn) WHERE last_reply IS NOT NULL;";

pub fn schema(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

struct State {
    id: i64,
    session: String,
    size: usize,
    dev: i64,
    ino: i64,
    mtime: i64,
    ctime: i64,
}
fn latest(db: &Connection, provider: &str, path: &str) -> Result<Option<State>> {
    Ok(db
        .query_row(
            "SELECT id,session,size,dev,ino,mtime,ctime FROM transcript_archive
 WHERE provider=? AND path=? ORDER BY id DESC LIMIT 1",
            params![provider, path],
            |r| {
                Ok(State {
                    id: r.get(0)?,
                    session: r.get(1)?,
                    size: r.get(2)?,
                    dev: r.get(3)?,
                    ino: r.get(4)?,
                    mtime: r.get(5)?,
                    ctime: r.get(6)?,
                })
            },
        )
        .optional()?)
}
fn times(m: &Metadata) -> (i64, i64) {
    (
        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        m.ctime() * 1_000_000_000 + m.ctime_nsec(),
    )
}
fn is_prefix(db: &Connection, state: &State, data: &[u8]) -> Result<bool> {
    let Some(prefix) = data.get(..state.size) else {
        return Ok(false);
    };
    let mut stmt =
        db.prepare_cached("SELECT hash FROM transcript_part WHERE archive=? AND part=?")?;
    for (i, chunk) in prefix.chunks(BLOCK).enumerate() {
        let hash: Vec<u8> = stmt.query_row(params![state.id, i], |r| r.get(0))?;
        if hash != blake3::hash(chunk).as_bytes() {
            return Ok(false);
        }
    }
    Ok(true)
}

struct Source<'a> {
    provider: &'a str,
    session: &'a str,
    path: &'a str,
    meta: &'a Metadata,
}

// Reuse a verified prefix. An append replaces at most one previously short block.
// A rewritten/truncated stream gets its own revision; content blocks are shared.
fn store(
    tx: &Transaction<'_>,
    source: Source,
    reusable: Option<&State>,
    data: &[u8],
) -> Result<i64> {
    let end = data.len();
    let (id, from) = if let Some(s) = reusable {
        (
            s.id,
            if s.size == end {
                data.len()
            } else {
                s.size / BLOCK * BLOCK
            },
        )
    } else {
        tx.execute("INSERT INTO transcript_archive(provider,session,path,size,dev,ino,mtime,ctime) VALUES(?,?,?,0,0,0,0,0)",params![source.provider,source.session,source.path])?;
        (tx.last_insert_rowid(), 0)
    };
    let mut blob = tx.prepare_cached("INSERT INTO transcript_blob VALUES(?,?)")?;
    let mut exists =
        tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM transcript_blob WHERE hash=?)")?;
    let mut part = tx.prepare_cached("INSERT OR REPLACE INTO transcript_part VALUES(?,?,?)")?;
    let replaced: Option<Vec<u8>> = if let Some(s) = reusable
        && end > s.size
        && s.size % BLOCK != 0
    {
        Some(tx.query_row(
            "SELECT hash FROM transcript_part WHERE archive=? AND part=?",
            params![s.id, s.size / BLOCK],
            |r| r.get(0),
        )?)
    } else {
        None
    };
    for (i, chunk) in data[from..].chunks(BLOCK).enumerate() {
        let hash = blake3::hash(chunk);
        let key = hash.as_bytes().as_slice();
        if !exists.query_row([key], |r| r.get::<_, bool>(0))? {
            blob.execute(params![key, zstd::encode_all(chunk, 3)?])?;
        }
        part.execute(params![id, from / BLOCK + i, key])?;
    }
    if let Some(hash) = replaced {
        tx.execute("DELETE FROM transcript_blob WHERE hash=?1 AND NOT EXISTS(SELECT 1 FROM transcript_part WHERE hash=?1)",[hash])?;
    }
    let (mtime, ctime) = times(source.meta);
    tx.execute(
        "UPDATE transcript_archive SET size=?,dev=?,ino=?,mtime=?,ctime=? WHERE id=?",
        params![
            end,
            source.meta.dev() as i64,
            source.meta.ino() as i64,
            mtime,
            ctime,
            id
        ],
    )?;
    Ok(id)
}

pub fn imported(tx: &Transaction<'_>, s: &transcript::Transcript) -> Result<i64> {
    let path = s.path.to_str().context("transcript path must be UTF-8")?;
    let prior = latest(tx, s.identity.provider, path)?;
    let reusable = match prior.as_ref() {
        Some(old) if old.session == s.identity.session && is_prefix(tx, old, &s.raw)? => Some(old),
        _ => None,
    };
    store(
        tx,
        Source {
            provider: s.identity.provider,
            session: &s.identity.session,
            path,
            meta: &s.meta,
        },
        reusable,
        &s.raw,
    )
}

pub fn capture(
    tx: &Transaction<'_>,
    provider: &str,
    session: &str,
    agent: Option<&str>,
    path: &str,
    terminal: bool,
) -> Result<()> {
    let mut f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let meta = f.metadata()?;
    ensure!(meta.is_file(), "not a regular transcript file");
    let size = usize::try_from(meta.len())?;
    let (mtime, ctime) = times(&meta);
    let prior = latest(tx, provider, path)?;
    let same = prior.as_ref().filter(|s| {
        (s.session == session || (provider == "codex" && Some(s.session.as_str()) == agent))
            && s.dev == meta.dev() as i64
            && s.ino == meta.ino() as i64
    });
    if !terminal && same.is_some_and(|s| s.size == size && s.mtime == mtime && s.ctime == ctime) {
        return Ok(());
    }
    // Clients may truncate, rewrite in place, or replace a rollout. On a
    // change, verify the complete prefix before reusing any stored blocks.
    let mut data = Vec::new();
    (&mut f).take(size as u64).read_to_end(&mut data)?;
    ensure!(data.len() == size, "transcript truncated during capture");
    let mut owner = None;
    let mut start = 0;
    let mut append = None;
    if let Some(s) = prior.as_ref()
        && (s.session == session || (provider == "codex" && Some(s.session.as_str()) == agent))
        && s.size > 0
        && is_prefix(tx, s, &data)?
    {
        append = Some(s);
        if data[s.size - 1] == b'\n' || s.size == size {
            start = s.size;
            owner = Some(s.session.clone());
        }
    }
    let mut complete = start;
    for line in data[start..].split_inclusive(|&b| b == b'\n') {
        let row = match serde_json::from_slice(line) {
            Ok(row) => row,
            Err(e) if !line.ends_with(b"\n") && e.is_eof() => break,
            Err(e) => return Err(e).context("invalid transcript JSON"),
        };
        if owner.is_none()
            && let Some(id) = transcript::identity(&row)?
        {
            ensure!(
                id.provider == provider
                    && (id.session == session
                        || (provider == "codex" && Some(id.session.as_str()) == agent)),
                "unexpected transcript session"
            );
            owner = Some(id.session);
        }
        if let Some(id) = &owner {
            let actual = if provider == "claude" {
                row["sessionId"].as_str()
            } else if row["type"] == "session_meta" {
                row["payload"]["id"].as_str()
            } else {
                None
            };
            ensure!(actual.is_none_or(|s| s == id), "mixed transcript sessions");
        }
        complete += line.len();
    }
    // A just-created file may have only the preamble. Re-read it once identity appears.
    if let Some(owner) = owner {
        store(
            tx,
            Source {
                provider,
                session: &owner,
                path,
                meta: &meta,
            },
            append,
            &data[..complete],
        )?;
    }
    Ok(())
}

pub struct Reader<'a> {
    db: &'a Connection,
    id: i64,
    size: usize,
    pos: usize,
    block: Vec<u8>,
}
impl Read for Reader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.size || out.is_empty() {
            return Ok(0);
        }
        let offset = self.pos % BLOCK;
        if offset == 0 {
            let (hash,compressed):(Vec<u8>,Vec<u8>)=self.db.query_row("SELECT hash,compressed FROM transcript_part JOIN transcript_blob USING(hash) WHERE archive=? AND part=?",
        params![self.id,self.pos/BLOCK],|r|Ok((r.get(0)?,r.get(1)?))).map_err(io::Error::other)?;
            self.block = zstd::decode_all(&compressed[..])?;
            if self.block.len() != BLOCK.min(self.size - self.pos)
                || hash != blake3::hash(&self.block).as_bytes()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt transcript block",
                ));
            }
        }
        let n = out.len().min(self.block.len() - offset);
        out[..n].copy_from_slice(&self.block[offset..offset + n]);
        self.pos += n;
        Ok(n)
    }
}

fn open(db: &Connection, id: i64, size: usize) -> BufReader<Reader<'_>> {
    BufReader::new(Reader {
        db,
        id,
        size,
        pos: 0,
        block: Vec::new(),
    })
}

pub fn indexed_reader(db: &Connection, stream: i64) -> Result<Option<BufReader<Reader<'_>>>> {
    if !has(db, "import_archive")? {
        return Ok(None);
    }
    Ok(db.query_row("SELECT a.id,a.size FROM transcript_archive a JOIN import_archive i ON i.archive=a.id WHERE i.stream_id=?", [stream],
        |row| Ok(open(db,row.get(0)?,row.get(1)?))).optional()?)
}

pub fn readers<'a>(
    db: &'a Connection,
    provider: &str,
    path: &str,
    owners: &BTreeSet<String>,
) -> Result<Vec<BufReader<Reader<'a>>>> {
    if !has(db, "transcript_archive")? {
        return Ok(Vec::new());
    }
    let mut stmt=db.prepare("SELECT id,size,session FROM transcript_archive WHERE provider=? AND path=? ORDER BY id DESC")?;
    let mut rows = stmt.query(params![provider, path])?;
    let mut readers = Vec::new();
    while let Some(r) = rows.next()? {
        if owners.contains(&r.get::<_, String>(2)?) {
            readers.push(open(db, r.get(0)?, r.get(1)?));
        }
    }
    Ok(readers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn append_partial_record_and_rewrite_keep_exact_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout.jsonl");
        let path = path.to_str().unwrap();
        let mut db = Connection::open_in_memory()?;
        let tx = db.transaction()?;
        schema(&tx)?;
        let capture = || super::capture(&tx, "codex", "one", None, path, true);
        let read_all = || -> Result<Vec<String>> {
            readers(&tx, "codex", path, &["one".to_owned()].into())?
                .into_iter()
                .map(|mut r| {
                    let mut bytes = String::new();
                    r.read_to_string(&mut bytes)?;
                    Ok(bytes)
                })
                .collect()
        };
        let original = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"one\",\"cwd\":\"/tmp\"}}}}\n{{\"opaque\":\"{}\"}}\n",
            "x".repeat(BLOCK * 2)
        );
        fs::write(path, format!("{original}{{\"test\":"))?;
        capture()?;
        assert_eq!(read_all()?, [original.as_str()]);
        let complete = format!("{original}{{\"test\":true}}\n");
        fs::write(path, &complete)?;
        capture()?;
        let rewritten = format!(
            "{}{{\"next\":true}}\n",
            complete.replacen("opaque", "custom", 1)
        );
        fs::write(path, &rewritten)?;
        capture()?;
        capture()?;
        fs::remove_file(path)?;
        assert_eq!(read_all()?, [rewritten, complete]);
        let shared:bool=tx.query_row("SELECT EXISTS(SELECT hash FROM transcript_part GROUP BY hash HAVING count(DISTINCT archive)>1)",[],|r|r.get(0))?;
        assert!(shared);
        Ok(())
    }
}
