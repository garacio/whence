use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;

fn write_jsonl(path: &Path, rows: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let contents = rows
        .iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>();
    fs::write(path, contents).unwrap();
}
fn run(base: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_whence"))
        .arg("import")
        .args(args)
        .current_dir(base.join("project/sub"))
        .env("CLAUDE_CONFIG_DIR", base.join("claude"))
        .env("CODEX_HOME", base.join("codex"))
        .output()
        .unwrap()
}
fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn discovers_scoped_history_and_reindexes_atomically() {
    let tmp = tempdir().unwrap();
    let base = tmp.path();
    let project = base.join("project");
    fs::create_dir_all(project.join("sub")).unwrap();
    fs::create_dir(project.join(".git")).unwrap();
    fs::write(project.join(".git/HEAD"), "ref: refs/heads/test\n").unwrap();
    let claude = base.join("claude/projects/key/session.jsonl");
    let mut rows = vec![
        json!({"type":"user","cwd":project,"sessionId":"one","uuid":"user1","promptId":"turn1","message":{"content":"private_prompt_123"}}),
        json!({"type":"attachment","uuid":"attachment","parentUuid":"user1"}),
        json!({"type":"assistant","uuid":"assistant","parentUuid":"attachment","message":{"content":[{"type":"text","text":"Editing the file."},{"type":"tool_use","id":"tool","name":"Edit","input":{"file_path":"file"}}]}}),
    ];
    write_jsonl(&claude, &rows);
    let codex = base.join("codex/archived_sessions/rollout-old.jsonl");
    write_jsonl(
        &codex,
        &[
            json!({"type":"session_meta","payload":{"id":"two","cwd":project.join("sub")}}),
            json!({"type":"turn_context","payload":{"turn_id":"turn2"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Codex reply"}]}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"wrap"}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn2","item":{"id":"inner","type":"FileChange","changes":{"file":{"move_path":"moved"}}}}}),
        ],
    );
    let foreign = base.join("codex/sessions/rollout-elsewhere.jsonl");
    write_jsonl(
        &foreign,
        &[json!({"type":"session_meta","payload":{"id":"outside","cwd":base}})],
    );
    success(run(base, &["--dry-run"]));
    assert!(!project.join(".whence").exists());
    for _ in 0..2 {
        success(run(base, &[]));
    }
    let show = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_whence"))
            .arg("show")
            .args(args)
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(show(&[]).contains("claude  one"));
    let session = show(&["one"]);
    for text in [
        "Turn 1",
        "private_prompt_123",
        "Editing the file.",
        "Edit",
        "file",
    ] {
        assert!(session.contains(text));
    }
    assert!(!session.contains("turn1") && !session.contains(".jsonl"));
    assert!(show(&["--verbose", "one"]).contains("turn1"));
    assert!(show(&["turn1"]).contains("private_prompt_123"));
    assert!(show(&["two"]).contains("FileChange"));
    assert!(show(&["two"]).contains("Codex reply"));
    let log = Command::new(env!("CARGO_BIN_EXE_whence"))
        .arg("log")
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(log.status.success());
    let log = String::from_utf8(log.stdout).unwrap();
    assert_eq!(log.lines().count(), 2);
    assert!(log.contains("claude  one") && log.contains("codex  two"));
    let db = Connection::open(project.join(".whence/db.sqlite")).unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM import_record", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(count(), 4);
    assert_eq!(
        db.query_row(
            "SELECT turn_id FROM import_record WHERE native_id='tool'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "turn1"
    );
    assert_eq!(
        db.query_row(
            "SELECT paths_json FROM import_record WHERE native_id='inner'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        r#"["file","moved"]"#
    );
    fs::remove_file(&claude).unwrap();
    fs::remove_file(&codex).unwrap();
    assert!(show(&["user1"]).contains("private_prompt_123"));
    assert!(show(&["turn2"]).contains("Codex reply"));
    rows.push(json!({"type":"user","uuid":"result","parentUuid":"assistant","message":{"content":[{"type":"tool_result","tool_use_id":"tool"}]}}));
    write_jsonl(&claude, &rows);
    fs::write(&codex, "invalid json\n").unwrap();
    let err = run(base, &[]);
    assert!(!err.status.success());
    assert!(String::from_utf8_lossy(&err.stderr).contains("line 1"));
    assert_eq!(count(), 4);
    success(run(base, &[claude.to_str().unwrap()]));
    assert_eq!(count(), 5);
    assert!(!run(base, &[foreign.to_str().unwrap()]).status.success());
}
