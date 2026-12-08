use anyhow::{Context, Result, bail, ensure};
use ignore::WalkBuilder;
use rusqlite::{Connection, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, PartialEq)]
struct Stat {
    mode: u32,
    size: u64,
    mtime: i64,
    ctime: i64,
    ino: u64,
    dev: u64,
}
impl From<&fs::Metadata> for Stat {
    fn from(m: &fs::Metadata) -> Self {
        Self {
            mode: m.mode(),
            size: m.size(),
            mtime: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
            ctime: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
            ino: m.ino(),
            dev: m.dev(),
        }
    }
}
pub fn blob(db: &Connection, hash: &str) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = db.query_row(
        "SELECT compressed FROM live_blob WHERE hash=?",
        [hash],
        |r| r.get(0),
    )?;
    let data = zstd::decode_all(&bytes[..])?;
    ensure!(
        blake3::hash(&data).to_hex().as_str() == hash,
        "corrupt blob {hash}"
    );
    Ok(data)
}

fn read_stable(path: &Path, stat: &Stat) -> Result<Vec<u8>> {
    let data = if stat.mode & libc::S_IFMT == libc::S_IFLNK {
        fs::read_link(path)?.as_os_str().as_bytes().to_vec()
    } else {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        ensure!(
            Stat::from(&file.metadata()?) == *stat,
            "changed before read"
        );
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        bytes
    };
    ensure!(
        Stat::from(&fs::symlink_metadata(path)?) == *stat,
        "changed during read"
    );
    Ok(data)
}

struct Change {
    path: Vec<u8>,
    old: Option<(String, u32)>,
    new: Option<(String, u32)>,
}

pub fn scan(
    db: &Connection,
    root: &Path,
    reason: &str,
    force: &BTreeSet<PathBuf>,
) -> Result<Option<i64>> {
    let mut stmt = db.prepare("SELECT path,hash,mode,size,mtime,ctime,ino,dev FROM live_head")?;
    let mut heads: BTreeMap<Vec<u8>, (String, Stat)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                (
                    r.get(1)?,
                    Stat {
                        mode: r.get(2)?,
                        size: r.get(3)?,
                        mtime: r.get(4)?,
                        ctime: r.get(5)?,
                        ino: r.get::<_, i64>(6)? as u64,
                        dev: r.get::<_, i64>(7)? as u64,
                    },
                ),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .require_git(false)
        .git_global(false)
        .ignore(false)
        .follow_links(false)
        .filter_entry(|e| e.depth() == 0 || (e.file_name() != ".git" && e.file_name() != ".whence"))
        .build();
    let mut changes = vec![];
    let mut upsert =
        db.prepare_cached("INSERT OR REPLACE INTO live_head VALUES(?,?,?,?,?,?,?,?)")?;
    for entry in walker {
        let e = entry?;
        if let Some(err) = e.error() {
            bail!("walk {}: {err}", e.path().display())
        }
        let ty = e.file_type().context("missing file type")?;
        if !(ty.is_file() || ty.is_symlink()) {
            continue;
        }
        let rel = e.path().strip_prefix(root)?;
        let key = rel.as_os_str().as_bytes();
        let old = heads.remove(key);
        let stat = Stat::from(&fs::symlink_metadata(e.path())?);
        ensure!(
            matches!(stat.mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFLNK),
            "file type changed while scanning {}",
            rel.display()
        );
        if !force.contains(rel) && old.as_ref().is_some_and(|(_, s)| s == &stat) {
            continue;
        }
        let data =
            read_stable(e.path(), &stat).with_context(|| format!("snapshot {}", rel.display()))?;
        let hash = blake3::hash(&data).to_hex().to_string();
        let prev = old.map(|(hash, s)| (hash, s.mode));
        if !prev
            .as_ref()
            .is_some_and(|(h, m)| h == &hash && *m == stat.mode)
        {
            let present: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM live_blob WHERE hash=?)",
                [&hash],
                |r| r.get(0),
            )?;
            if !present {
                db.execute(
                    "INSERT INTO live_blob VALUES(?,?)",
                    params![hash, zstd::encode_all(&data[..], 3)?],
                )?;
            }
            changes.push(Change {
                path: key.to_vec(),
                old: prev,
                new: Some((hash.clone(), stat.mode)),
            });
        }
        upsert.execute(params![
            key,
            hash,
            stat.mode,
            stat.size,
            stat.mtime,
            stat.ctime,
            stat.ino as i64,
            stat.dev as i64
        ])?;
    }
    for (path, (hash, stat)) in heads {
        db.execute("DELETE FROM live_head WHERE path=?", [&path])?;
        changes.push(Change {
            path,
            old: Some((hash, stat.mode)),
            new: None,
        });
    }
    if changes.is_empty() && reason != "baseline" {
        return Ok(None);
    }
    let account = system_label("id", "-un")?;
    let host = system_label("uname", "-n")?;
    db.execute(
        "INSERT INTO live_op(id,kind,author,device) VALUES(?,?,?,?)",
        params![uuid::Uuid::now_v7().to_string(), reason, account, host],
    )?;
    let seq = db.last_insert_rowid();
    let mut insert = db.prepare_cached("INSERT INTO live_version VALUES(?,?,?,?,?,?)")?;
    for c in changes {
        insert.execute(params![
            seq,
            c.path,
            c.old.as_ref().map(|v| &v.0),
            c.new.as_ref().map(|v| &v.0),
            c.old.as_ref().map(|v| v.1),
            c.new.as_ref().map(|v| v.1)
        ])?;
    }
    db.execute(
        "INSERT INTO live_candidate SELECT ?,id FROM live_call WHERE state='open'",
        [seq],
    )?;
    Ok(Some(seq))
}
fn system_label(cmd: &str, arg: &str) -> Result<String> {
    let output = Command::new(cmd).arg(arg).output()?;
    ensure!(output.status.success(), "{cmd} {arg} failed");
    let label = String::from_utf8(output.stdout)?.trim().to_string();
    ensure!(!label.is_empty(), "{cmd} {arg} returned empty output");
    Ok(label)
}
pub fn existing(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root.join(".whence/db.sqlite")) {
        Ok(m) => {
            ensure!(m.is_file(), "invalid journal file");
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
