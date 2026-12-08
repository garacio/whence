use crate::{transcript, view::has};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Default)]
struct Turn {
    time: Option<String>,
    order: usize,
    messages: Vec<(bool, String)>,
    live_prompt: Option<String>,
    tools: BTreeMap<String, BTreeSet<String>>,
    paths: BTreeSet<String>,
}

type Key = (String, String, Option<String>);

#[derive(Default)]
struct Stream {
    owners: BTreeSet<String>,
}

// A stream can appear in the imported index, at many hook calls, or in both.
// Codex child rollouts identify themselves by agent_id but their live turns
// are grouped under the parent hook session.
fn read_streams(
    db: &Connection,
    streams: BTreeMap<(String, String, String), Stream>,
    turns: &mut BTreeMap<Key, Turn>,
) -> Result<()> {
    for ((provider, session, path), stream) in streams {
        let readers = crate::archive::readers(db, &provider, &path, &stream.owners)?;
        if readers.is_empty() {
            eprintln!(
                "Transcript unavailable in SQLite: {path}. If the file exists, run whence import."
            );
            continue;
        }
        // Prefer the latest recorded dialogue per turn. A client rewrite may
        // have dropped whole turns which still exist in an earlier revision.
        let mut seen = BTreeSet::new();
        for reader in readers {
            let mut present = BTreeSet::new();
            transcript::dialogue(reader, &provider, &stream.owners, |turn, user, text| {
                if seen.contains(&turn) {
                    return;
                }
                present.insert(turn.clone());
                if let Some(t) = turns.get_mut(&(provider.clone(), session.clone(), turn)) {
                    t.messages.push((user, text));
                }
            })
            .with_context(|| format!("read {path}"))?;
            seen.extend(present);
        }
    }
    Ok(())
}

fn get(turns: &mut BTreeMap<Key, Turn>, key: Key, time: Option<String>) -> &mut Turn {
    let order = turns.len();
    let turn = turns.entry(key).or_insert_with(|| Turn {
        order,
        ..Default::default()
    });
    if time.is_some() && (turn.time.is_none() || time < turn.time) {
        turn.time = time;
    }
    turn
}

pub fn list(db: &Connection, session: Option<&str>) -> Result<bool> {
    let mut sources = vec![];
    if has(db, "import_stream")? {
        sources.push("SELECT provider,session_id,turn_id,timestamp FROM import_stream LEFT JOIN import_record ON id=stream_id");
    }
    if has(db, "live_turn")? {
        sources.push("SELECT provider,session,turn,NULL FROM live_turn");
        sources.push("SELECT provider,session,turn,NULL FROM live_call");
    }
    if sources.is_empty() {
        return Ok(false);
    }
    let sql = format!(
        "WITH entries(provider,session,turn,time) AS ({})
        SELECT provider,session,max(time),count(DISTINCT turn) FROM entries
        WHERE ?1 IS NULL OR session=?1 GROUP BY provider,session ORDER BY max(time) DESC,session",
        sources.join(" UNION ALL ")
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query([session])?;
    let mut found = false;
    while let Some(r) = rows.next()? {
        let time: Option<String> = r.get(2)?;
        let date = time
            .as_deref()
            .and_then(|s| s.split_once('T'))
            .map(|(d, _)| d)
            .or(time.as_deref())
            .unwrap_or("");
        let count: i64 = r.get(3)?;
        println!(
            "{date}  {}  {}  {count} {}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            if count == 1 { "turn" } else { "turns" }
        );
        found = true;
    }
    Ok(found)
}

// Accept both a session ID and a turn ID. Providers and streams may overlap
// between the live journal and import, so the native call ID is the dedup key.
pub fn show(db: &Connection, id: &str, verbose: bool) -> Result<bool> {
    let mut turns = BTreeMap::new();
    let mut sources = BTreeMap::new();
    let mut found = false;
    let live = has(db, "live_turn")?;
    if has(db, "import_stream")? {
        let mut streams=db.prepare("SELECT id,provider,session_id,cwd,transcript_path FROM import_stream s
          WHERE session_id=?1 OR EXISTS(SELECT 1 FROM import_record WHERE stream_id=s.id AND turn_id=?1) ORDER BY id")?;
        let mut streams = streams.query([id])?;
        while let Some(s) = streams.next()? {
            found = true;
            let provider: String = s.get(1)?;
            let session: String = s.get(2)?;
            let cwd: String = s.get(3)?;
            let path: String = s.get(4)?;
            // The importer keys a Codex subagent by its thread ID. Hooks record
            // the parent session. Merge both when the user selects that turn.
            let parent: Option<String> = if live && provider == "codex" && session != id {
                db.query_row(
                    "SELECT session FROM live_call WHERE provider='codex'
                    AND agent=? AND turn=? AND transcript=? LIMIT 1",
                    params![session, id, path],
                    |row| row.get(0),
                )
                .optional()?
            } else {
                None
            };
            let display_session = parent.as_ref().unwrap_or(&session);
            let mut records = db.prepare(
                "SELECT turn_id,timestamp,native_id,tool,paths_json FROM import_record
                WHERE stream_id=? AND (? OR turn_id=?) ORDER BY line",
            )?;
            let mut records = records.query(params![s.get::<_, i64>(0)?, session == id, id])?;
            while let Some(r) = records.next()? {
                let turn_id: Option<String> = r.get(0)?;
                let turn = get(
                    &mut turns,
                    (provider.clone(), display_session.clone(), turn_id),
                    r.get(1)?,
                );
                if let Some(tool) = r.get::<_, Option<String>>(3)? {
                    turn.tools.entry(tool).or_default().insert(r.get(2)?);
                }
                for name in serde_json::from_str::<Vec<String>>(&r.get::<_, String>(4)?)? {
                    let p = Path::new(&name);
                    turn.paths
                        .insert(p.strip_prefix(&cwd).unwrap_or(p).display().to_string());
                }
            }
            let stream: &mut Stream = sources
                .entry((provider, display_session.clone(), path))
                .or_default();
            stream.owners.insert(session);
        }
    }
    if live {
        let mut stmt=db.prepare("SELECT provider,session,turn,prompt FROM live_turn WHERE session=?1 OR turn=?1 ORDER BY rowid")?;
        let mut rows = stmt.query([id])?;
        while let Some(r) = rows.next()? {
            found = true;
            let t = get(&mut turns, (r.get(0)?, r.get(1)?, r.get(2)?), None);
            t.live_prompt = Some(r.get(3)?);
        }
        let mut stmt=db.prepare("SELECT k.provider,k.session,k.turn,k.tool,k.native_id,v.path
            FROM live_call k LEFT JOIN live_candidate c ON k.id=c.caller LEFT JOIN live_version v ON c.op=v.op
            WHERE k.session=?1 OR k.turn=?1 ORDER BY k.id")?;
        let mut rows = stmt.query([id])?;
        while let Some(r) = rows.next()? {
            found = true;
            let t = get(&mut turns, (r.get(0)?, r.get(1)?, r.get(2)?), None);
            t.tools.entry(r.get(3)?).or_default().insert(r.get(4)?);
            if let Some(path) = r.get::<_, Option<Vec<u8>>>(5)? {
                t.paths.insert(String::from_utf8_lossy(&path).into_owned());
            }
        }
        let selected: BTreeSet<_> = turns
            .keys()
            .map(|(provider, session, _)| (provider.clone(), session.clone()))
            .collect();
        let mut links = String::from(
            "SELECT DISTINCT transcript,agent FROM live_call
            WHERE provider=?1 AND session=?2 AND transcript IS NOT NULL AND transcript!=''
            AND (?2=?3 OR turn=?3 OR agent IS NULL)",
        );
        if has(db, "live_session_transcript")? {
            links.push_str(" UNION SELECT path,NULL FROM live_session_transcript WHERE provider=?1 AND session=?2");
        }
        if has(db, "hook_stream")? {
            links.push_str(" UNION SELECT path,NULLIF(agent,'') FROM hook_stream WHERE provider=?1 AND session=?2");
        }
        let mut stmt = db.prepare(&links)?;
        for (provider, session) in selected {
            let mut rows = stmt.query(params![provider, session, id])?;
            while let Some(row) = rows.next()? {
                let stream = sources
                    .entry((provider.clone(), session.clone(), row.get(0)?))
                    .or_default();
                stream.owners.insert(session.clone());
                if provider == "codex"
                    && let Some(agent) = row.get::<_, Option<String>>(1)?
                {
                    stream.owners.insert(agent);
                }
            }
        }
    }
    read_streams(db, sources, &mut turns)?;
    if has(db, "hook_event")? {
        let mut stmt = db.prepare(
            "SELECT provider,session,turn,last_reply FROM hook_event
            WHERE (session=?1 OR turn=?1) AND last_reply IS NOT NULL AND event='Stop' ORDER BY id",
        )?;
        let mut rows = stmt.query([id])?;
        while let Some(r) = rows.next()? {
            let key = (r.get(0)?, r.get(1)?, r.get(2)?);
            let reply: String = r.get(3)?;
            if let Some(t) = turns.get_mut(&key)
                && !reply.trim().is_empty()
                && !t
                    .messages
                    .iter()
                    .any(|(user, text)| !user && text.trim() == reply.trim())
            {
                t.messages.push((false, reply));
            }
        }
    }
    if found && turns.is_empty() {
        println!("No indexed turns.");
    }
    let mut ordered: Vec<_> = turns.into_iter().collect();
    ordered.sort_by(|(_, a), (_, b)| {
        (a.time.is_none(), &a.time, a.order).cmp(&(b.time.is_none(), &b.time, b.order))
    });
    for (index, ((provider, _, turn_id), mut t)) in ordered.into_iter().enumerate() {
        if index > 0 {
            println!();
        }
        let label = if turn_id.is_some() {
            format!("Turn {}", index + 1)
        } else {
            "Without turn ID".into()
        };
        print!("{label}");
        if let Some(time) = t.time {
            print!("  {time}");
        }
        if verbose && let Some(turn_id) = turn_id {
            print!("  {turn_id}");
        }
        println!();
        if let Some(text) = t.live_prompt {
            let prompt = (true, text);
            if !t.messages.contains(&prompt) {
                t.messages.insert(0, prompt);
            }
        }
        for (user, text) in t.messages {
            if !verbose
                && user
                && provider == "claude"
                && let Some((notice, rest)) = text
                    .trim()
                    .strip_prefix("<task-notification>")
                    .and_then(|s| s.split_once("</task-notification>"))
                && let Some((_, summary)) = notice.split_once("<summary>")
                && let Some((summary, _)) = summary.split_once("</summary>")
            {
                println!("Task  {}", summary.trim());
                if !rest.trim().is_empty() {
                    println!("{}", rest.trim());
                }
                continue;
            }
            println!("{}  {}", if user { "You" } else { &provider }, text.trim());
        }
        let tools = t
            .tools
            .iter()
            .map(|(name, ids)| {
                if ids.len() > 1 {
                    format!("{name} ×{}", ids.len())
                } else {
                    name.to_owned()
                }
            })
            .collect::<Vec<_>>();
        if !tools.is_empty() {
            println!("  {}", tools.join(" · "));
        }
        if !t.paths.is_empty() {
            println!("  {}", t.paths.into_iter().collect::<Vec<_>>().join(", "));
        }
    }
    Ok(found)
}
