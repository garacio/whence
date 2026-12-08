use crate::snapshot::blob;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

pub enum Edit<'a> {
    Write(&'a str),
    Replace(&'a str, &'a str, bool),
    Patch(Vec<&'a str>),
    Add(Vec<&'a str>),
    Delete,
    Named,
}
fn relative(root: &Path, cwd: &Path, name: &str) -> Option<PathBuf> {
    let path = cwd.join(name);
    let rel = path.strip_prefix(root).ok()?;
    if rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    Some(rel.components().collect())
}
pub fn edits<'a>(
    root: &Path,
    cwd: &Path,
    tool: &str,
    input: &'a Value,
) -> BTreeMap<PathBuf, Edit<'a>> {
    let mut result = BTreeMap::new();
    if let Some(path) = input["file_path"]
        .as_str()
        .and_then(|p| relative(root, cwd, p))
    {
        let edit = match tool {
            "Write" => input["content"].as_str().map(Edit::Write),
            "Edit" => input["old_string"]
                .as_str()
                .zip(input["new_string"].as_str())
                .map(|(a, b)| Edit::Replace(a, b, input["replace_all"] == true)),
            _ => None,
        };
        if let Some(edit) = edit {
            result.insert(path, edit);
        }
    }
    if !matches!(tool, "apply_patch" | "Write" | "Edit") {
        return result;
    }
    let Some(patch) = input["command"].as_str() else {
        return result;
    };
    let mut lines = patch.lines().peekable();
    if lines.next() != Some("*** Begin Patch") {
        return result;
    }
    while let Some(header) = lines.next() {
        if header == "*** End Patch" {
            break;
        }
        let Some((kind, name)) = header.split_once(": ") else {
            break;
        };
        let mut body = Vec::new();
        while lines.peek().is_some_and(|l| !l.starts_with("*** ")) {
            body.push(lines.next().unwrap());
        }
        let edit = match kind {
            "*** Update File" => Edit::Patch(body),
            "*** Delete File" => Edit::Delete,
            "*** Add File" => Edit::Add(body),
            "*** Move to" => Edit::Named,
            _ => break,
        };
        if let Some(path) = relative(root, cwd, name) {
            result.insert(path, edit);
        }
    }
    result
}

// Only attest simple patches whose complete before/after bytes can be checked.
// Context-only anchors and ambiguous repeated hunks retain path-level evidence.
fn patched(before: &[u8], lines: &[&str]) -> Option<Vec<u8>> {
    let mut text = std::str::from_utf8(before).ok()?.to_owned();
    let mut rest = lines;
    let mut offset = 0;
    let mut edits = 0;
    while !rest.is_empty() {
        if rest[0] != "@@" {
            return None;
        }
        rest = &rest[1..];
        let end = rest
            .iter()
            .position(|s| s.starts_with("@@"))
            .unwrap_or(rest.len());
        let mut old = String::new();
        let mut new = String::new();
        for line in &rest[..end] {
            let (sign, s) = line.split_at_checked(1)?;
            match sign {
                " " => {
                    old.push_str(s);
                    old.push('\n');
                    new.push_str(s);
                    new.push('\n');
                }
                "-" => {
                    old.push_str(s);
                    old.push('\n');
                }
                "+" => {
                    new.push_str(s);
                    new.push('\n');
                }
                _ => return None,
            }
        }
        if old.is_empty() {
            return None;
        }
        let mut hits = text[offset..]
            .match_indices(&old)
            .filter(|(i, _)| offset + *i == 0 || text.as_bytes()[offset + *i - 1] == b'\n');
        let pos = offset + hits.next()?.0;
        if hits.next().is_some() {
            return None;
        }
        text.replace_range(pos..pos + old.len(), &new);
        offset = pos + new.len();
        edits += 1;
        rest = &rest[end..];
    }
    (edits > 0).then(|| text.into_bytes())
}

fn matches(edit: &Edit, old: Option<&[u8]>, new: Option<&[u8]>) -> bool {
    match edit {
        Edit::Write(text) => new == Some(text.as_bytes()),
        Edit::Replace(a, b, all) => {
            old.and_then(|s| std::str::from_utf8(s).ok())
                .is_some_and(|s| {
                    !a.is_empty()
                        && s.contains(a)
                        && (*all || s.matches(a).count() == 1)
                        && Some(s.replace(a, b).as_bytes()) == new
                })
        }
        Edit::Patch(lines) => old
            .and_then(|s| patched(s, lines))
            .is_some_and(|v| Some(v.as_slice()) == new),
        Edit::Delete => old.is_some() && new.is_none(),
        Edit::Add(lines) => {
            old.is_none()
                && lines
                    .iter()
                    .map(|l| l.strip_prefix('+').map(|s| format!("{s}\n")))
                    .collect::<Option<String>>()
                    .is_some_and(|s| Some(s.as_bytes()) == new)
        }
        Edit::Named => false,
    }
}

pub fn link(
    db: &Connection,
    caller: i64,
    edits: &BTreeMap<PathBuf, Edit>,
    success: bool,
) -> Result<()> {
    for (path, edit) in edits {
        let key = path.as_os_str().as_bytes();
        let mut stmt=db.prepare_cached("SELECT v.op,old_hash,new_hash,old_mode,new_mode FROM live_version v JOIN live_candidate c ON c.op=v.op WHERE caller=? AND path=? ORDER BY v.op")?;
        let rows = stmt
            .query_map(params![caller, key], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<u32>>(3)?,
                    r.get::<_, Option<u32>>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let single = rows.len() == 1;
        for (op, old, new, om, nm) in rows {
            let regular = [om, nm]
                .iter()
                .flatten()
                .all(|m| m & libc::S_IFMT == libc::S_IFREG);
            let verified = if success && single && old != new && regular {
                let before = old.as_deref().map(|h| blob(db, h)).transpose()?;
                let after = new.as_deref().map(|h| blob(db, h)).transpose()?;
                matches(edit, before.as_deref(), after.as_deref())
            } else {
                false
            };
            db.execute(
                "INSERT INTO live_evidence VALUES(?,?,?,?)",
                params![
                    op,
                    key,
                    caller,
                    if verified {
                        "content-match"
                    } else {
                        "named-path"
                    }
                ],
            )?;
        }
    }
    Ok(())
}
