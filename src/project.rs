use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub fn project_root() -> Result<PathBuf> {
    let cwd = env::current_dir()?.canonicalize()?;
    for dir in cwd.ancestors() {
        let git = dir.join(".git");
        if git.is_file() || git.join("HEAD").is_file() || dir.join(".whence").is_dir() {
            return Ok(dir.to_owned());
        }
    }
    Ok(cwd)
}

pub fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(!meta.is_symlink(), "refusing symlink {}", path.display()),
        Err(err) if err.kind() == ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

pub fn open_journal(root: &Path) -> Result<(File, Connection)> {
    let dir = root.join(".whence");
    reject_symlink(&dir)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let path = dir.join("db.sqlite");
    let ignore = dir.join(".gitignore");
    for name in [
        &ignore,
        &path,
        &dir.join("db.sqlite-wal"),
        &dir.join("db.sqlite-shm"),
        &dir.join("db.sqlite-journal"),
    ] {
        reject_symlink(name)?;
    }
    // All whence writers lock this inode before opening SQLite or updating local metadata.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    lock.lock()?;
    let mut ignore_file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&ignore)?;
    let old = fs::read_to_string(&ignore)?;
    if !old.lines().rev().take(2).eq(["hook.log", "db.sqlite*"]) {
        if !old.is_empty() && !old.ends_with('\n') {
            writeln!(ignore_file)?;
        }
        if old.lines().last() != Some("db.sqlite*") {
            writeln!(ignore_file, "db.sqlite*")?;
        }
        writeln!(ignore_file, "hook.log")?;
    }
    let db = Connection::open(&path)?;
    db.pragma_update(None, "foreign_keys", true)?;
    Ok((lock, db))
}
