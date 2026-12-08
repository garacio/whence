use crate::{
    project::{open_journal, reject_symlink},
    snapshot,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Stop",
    "SessionEnd",
    "SubagentStop",
];
const CLAUDE_SETTINGS: &str = ".claude/settings.local.json";
const CODEX_SETTINGS: &str = ".codex/hooks.json";
const HISTORY_SKILL: &[u8] = include_bytes!("../assets/whence-history/SKILL.md");

fn install_history_skill(root: &Path, client: &str) -> Result<()> {
    let mut dir = root.join(client);
    for component in ["skills", "whence-history"] {
        reject_symlink(&dir)?;
        dir.push(component);
    }
    reject_symlink(&dir)?;
    fs::create_dir_all(&dir)?;
    let path = dir.join("SKILL.md");
    reject_symlink(&path)?;
    match fs::read(&path) {
        Ok(bytes) => {
            if bytes != HISTORY_SKILL {
                println!("Keeping existing skill at {}", path.display());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut tmp = NamedTempFile::new_in(&dir)?;
            tmp.write_all(HISTORY_SKILL)?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(&path)?;
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    }
    Ok(())
}

fn plan(root: &Path, provider: &str) -> Result<Option<(PathBuf, Value)>> {
    let path = root.join(if provider == "codex" {
        CODEX_SETTINGS
    } else {
        CLAUDE_SETTINGS
    });
    reject_symlink(path.parent().unwrap())?;
    reject_symlink(&path)?;
    let mut config = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .with_context(|| format!("parse {}", path.display()))?,
        Err(e) if e.kind() == ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
    };
    let binary = env::current_exe()?;
    let exe = binary.to_str().context("executable path is not UTF-8")?;
    let handler = if provider == "codex" {
        json!({"type":"command","command":format!("'{}' hook codex",exe.replace('\'',"'\"'\"'"))})
    } else {
        json!({"type":"command","command":exe,"args":["hook","claude"]})
    };
    let hooks = config
        .as_object_mut()
        .context("settings must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("hooks must be an object")?;
    let mut changed = false;
    let extra = if provider == "claude" {
        &["PostToolUseFailure", "PermissionDenied"][..]
    } else {
        &["Interrupt"][..]
    };
    for event in EVENTS.iter().chain(extra) {
        let groups = hooks
            .entry(*event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("{event} must be an array"))?;
        if !groups.iter().any(|g| {
            g.get("matcher").is_none()
                && g["hooks"].as_array().is_some_and(|h| h.contains(&handler))
        }) {
            groups.push(json!({"hooks":[&handler]}));
            changed = true;
        }
    }
    Ok(changed.then_some((path, config)))
}

pub fn init(root: &Path) -> Result<()> {
    let (_lock, mut db) = open_journal(root)?;
    let planned = [plan(root, "claude")?, plan(root, "codex")?];
    let mut staged = Vec::new();
    for (path, config) in planned.into_iter().flatten() {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(tmp.as_file_mut(), &config)?;
        writeln!(tmp)?;
        if path.try_exists()? {
            tmp.as_file()
                .set_permissions(fs::metadata(&path)?.permissions())?;
        }
        tmp.as_file().sync_all()?;
        staged.push((tmp, path));
    }
    for (tmp, path) in staged {
        tmp.persist(path)?;
    }
    let turns = root.join(".whence/turns");
    reject_symlink(&turns)?;
    fs::create_dir_all(turns)?;
    for client in [".claude", ".agents"] {
        install_history_skill(root, client)?;
    }
    let tx = db.transaction()?;
    tx.execute_batch(include_str!("schema.sql"))?;
    let baseline: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_op WHERE kind='baseline')",
        [],
        |r| r.get(0),
    )?;
    if !baseline {
        ensure!(
            snapshot::scan(&tx, root, "baseline", &BTreeSet::new())?.is_some(),
            "missing baseline"
        );
    }
    crate::line_index::sync(&tx)?;
    tx.commit()?;
    println!("Initialized {}", root.display());
    println!(
        "Claude Code hooks configured in {CLAUDE_SETTINGS}. View them with /hooks in Claude Code."
    );
    println!("Codex hooks configured in {CODEX_SETTINGS}. Review them with /hooks in Codex.");
    println!("Project skill: whence-history (Claude Code and Codex).");
    Ok(())
}
