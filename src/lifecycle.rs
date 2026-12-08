use crate::{project, snapshot};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use std::{fs, io::ErrorKind, path::Path};

pub fn close(root: &Path, provider: &str, session: &str) -> Result<()> {
    ensure!(snapshot::existing(root)?, "no local journal");
    let (_lock, mut db) = project::open_journal(root)?;
    let tx = db.transaction()?;
    let count = tx.execute(
        "UPDATE live_call SET state='interrupted' WHERE state='open' AND provider=? AND session=?",
        params![provider, session],
    )?;
    if count > 0 {
        mark_gap(&tx)?;
    }
    tx.commit()?;
    println!("Interrupted {count} open call(s) for {provider} session {session}");
    Ok(())
}

fn mark_gap(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS hook_scan_gap(singleton INTEGER PRIMARY KEY CHECK(singleton=1));
        INSERT OR IGNORE INTO hook_scan_gap VALUES(1)")?;
    Ok(())
}

// PID plus start time distinguishes PID reuse. Only examine processes from the
// same host and PID namespace. Never end a concurrent session based on its age.
struct Process {
    name: String,
    parent: u32,
    started: i64,
    zombie: bool,
}
enum ProcessState {
    Running(Process),
    Missing,
    Inaccessible,
}
fn process(pid: u32) -> Result<ProcessState> {
    let stat = match fs::read(format!("/proc/{pid}/stat")) {
        Ok(v) => v,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ProcessState::Missing),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return Ok(ProcessState::Inaccessible),
        Err(e) => return Err(e.into()),
    };
    let stat = String::from_utf8_lossy(&stat);
    let (name, fields) = stat.rsplit_once(") ").context("invalid process stat")?;
    let (_, name) = name.split_once('(').context("missing process name")?;
    let mut fields = fields.split_ascii_whitespace();
    let zombie = matches!(fields.next(), Some("Z" | "X"));
    let parent = fields.next().context("missing process parent")?.parse()?;
    let started = fields
        .nth(17)
        .context("missing process start time")?
        .parse()?;
    Ok(ProcessState::Running(Process {
        name: name.into(),
        parent,
        started,
        zombie,
    }))
}

pub struct Host {
    machine: String,
    boot: String,
    namespace: String,
}
impl Host {
    pub fn current() -> Result<Option<Self>> {
        let available = cfg!(target_os = "linux")
            && Path::new("/proc/self/ns/pid").try_exists()?
            && Path::new("/etc/machine-id").try_exists()?
            && Path::new("/proc/sys/kernel/random/boot_id").try_exists()?;
        if !available {
            return Ok(None);
        }
        let machine = fs::read_to_string("/etc/machine-id")?.trim().to_owned();
        if machine.is_empty() || machine == "uninitialized" {
            return Ok(None);
        }
        Ok(Some(Self {
            machine,
            boot: fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .to_owned(),
            namespace: format!(
                "{}:{}",
                fs::read_link("/proc/self/ns/pid")?.display(),
                std::os::unix::fs::MetadataExt::uid(&fs::metadata("/proc/self")?)
            ),
        }))
    }
    pub fn reap(&self, db: &Connection) -> Result<()> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS call_owner(
            caller INTEGER PRIMARY KEY REFERENCES live_call(id),machine TEXT NOT NULL,boot TEXT NOT NULL,
            namespace TEXT NOT NULL,pid INTEGER NOT NULL,started INTEGER NOT NULL);
            CREATE TRIGGER IF NOT EXISTS release_call_owner AFTER UPDATE OF state ON live_call
            WHEN OLD.state='open' AND NEW.state!='open' BEGIN DELETE FROM call_owner WHERE caller=NEW.id; END;")?;
        let mut stmt=db.prepare("SELECT caller,boot,namespace,pid,started FROM call_owner JOIN live_call ON id=caller WHERE state='open' AND machine=?")?;
        let rows = stmt
            .query_map([&self.machine], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, u32>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, boot, namespace, pid, started) in rows {
            if namespace != self.namespace {
                continue;
            }
            let dead = boot != self.boot
                || match process(pid)? {
                    ProcessState::Missing => true,
                    ProcessState::Running(p) => p.started != started || p.zombie,
                    ProcessState::Inaccessible => false,
                };
            if dead {
                db.execute("UPDATE live_call SET state='interrupted' WHERE id=?", [id])?;
                mark_gap(db)?;
            }
        }
        Ok(())
    }
    pub fn record(&self, db: &Connection, caller: i64, provider: &str) -> Result<()> {
        let mut pid = std::process::id();
        while pid > 1 {
            let ProcessState::Running(p) = process(pid)? else {
                break;
            };
            if p.name == provider
                || (provider == "codex"
                    && matches!(
                        p.name.as_str(),
                        "codex-exec" | "codex-app-serve" | "codex-tui"
                    ))
            {
                db.execute(
                    "INSERT INTO call_owner VALUES(?,?,?,?,?,?)",
                    params![
                        caller,
                        self.machine,
                        self.boot,
                        self.namespace,
                        pid,
                        p.started
                    ],
                )?;
                break;
            }
            pid = p.parent;
        }
        Ok(())
    }
}
