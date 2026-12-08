use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_whence");

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}
fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn hook(root: &Path, provider: &str, mut p: Value) {
    p["cwd"] = json!(root);
    let mut child = Command::new(BIN)
        .args(["hook", provider])
        .env_remove("WHENCE_INTERNAL")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(p.to_string().as_bytes())
        .unwrap();
    success(child.wait_with_output().unwrap());
}
fn jsonl(path: &Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
    )
    .unwrap();
}

#[test]
fn claude_existing_live_journal_shows_results_even_on_a_tool_free_turn() {
    let tmp = tempdir().unwrap();
    let project = tmp.path().join("project");
    fs::create_dir(&project).unwrap();
    let path = tmp.path().join("session.jsonl");
    success(cli(&project, &["init"]));
    for (turn, prompt) in [("t1", "test models"), ("t2", "compare scores")] {
        hook(
            &project,
            "claude",
            json!({"hook_event_name":"UserPromptSubmit","session_id":"s","prompt_id":turn,"prompt":prompt}),
        );
    }
    // Only the first turn has a link, as in a journal created before session-level links.
    for phase in ["PreToolUse", "PostToolUse"] {
        hook(
            &project,
            "claude",
            json!({"hook_event_name":phase,"session_id":"s","prompt_id":"t1","tool_name":"Read","tool_use_id":"tool","transcript_path":path}),
        );
    }
    jsonl(
        &path,
        &[
            json!({"type":"user","uuid":"u1","sessionId":"s","promptId":"t1","cwd":project,"message":{"content":"test models"}}),
            json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"content":[{"type":"text","text":"Ran both models"}]}}),
            json!({"type":"user","uuid":"u2","sessionId":"s","promptId":"t2","cwd":project,"message":{"content":"compare scores"}}),
            json!({"type":"attachment","uuid":"m","parentUuid":"u2"}),
            json!({"type":"assistant","uuid":"a2","parentUuid":"m","message":{"content":[{"type":"thinking","thinking":"private reasoning"},{"type":"text","text":"Score 13/3/2"}]}}),
        ],
    );
    hook(
        &project,
        "claude",
        json!({"hook_event_name":"Stop","session_id":"s","prompt_id":"t2"}),
    );
    for with_import in [false, true] {
        if with_import {
            success(cli(&project, &["import", path.to_str().unwrap()]));
        }
        let all = success(cli(&project, &["show", "s"]));
        let one = success(cli(&project, &["show", "t2"]));
        for text in [
            "test models",
            "compare scores",
            "Ran both models",
            "Score 13/3/2",
        ] {
            assert_eq!(all.matches(text).count(), 1, "{all}");
        }
        assert!(
            one.contains("Score 13/3/2")
                && !one.contains("Ran both models")
                && !one.contains("private reasoning")
        );
    }
    fs::remove_file(&path).unwrap();
    let missing = cli(&project, &["show", "s"]);
    assert!(missing.stderr.is_empty());
    assert!(success(missing).contains("Score 13/3/2"));
}

#[test]
fn codex_prompt_only_session_and_child_stream_are_scoped() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    success(cli(&root, &["init"]));
    let main = tmp.path().join("main.jsonl");
    let child = tmp.path().join("child.jsonl");
    let write = |path: &Path, session: &str, turn: &str, reply: &str| {
        jsonl(
            path,
            &[
                json!({"type":"session_meta","payload":{"id":session,"cwd":root}}),
                json!({"type":"turn_context","payload":{"turn_id":turn}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"summarize","turn_id":turn}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":reply}]}}),
            ],
        );
    };
    write(&main, "s", "main-turn", "Main result");
    hook(
        &root,
        "codex",
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s","turn_id":"main-turn","prompt":"summarize","transcript_path":main}),
    );
    assert!(success(cli(&root, &["show", "s"])).contains("Main result"));
    write(&child, "child-thread", "child-turn", "Child result");
    for phase in ["PreToolUse", "PostToolUse"] {
        hook(
            &root,
            "codex",
            json!({"hook_event_name":phase,"session_id":"s","turn_id":"child-turn","agent_id":"child-thread","tool_name":"Bash","tool_use_id":"c","transcript_path":child}),
        );
    }
    let all = success(cli(&root, &["show", "s"]));
    assert!(all.contains("Main result") && all.contains("Child result"));
    let one = success(cli(&root, &["show", "child-turn"]));
    assert!(one.contains("Child result") && !one.contains("Main result"));
    write(&child, "other-thread", "child-turn", "Wrong session");
    let saved = success(cli(&root, &["show", "child-turn"]));
    assert!(saved.contains("Child result") && !saved.contains("Wrong session"));
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='import_stream'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    write(&child, "child-thread", "child-turn", "Child result");
    success(cli(&root, &["import", child.to_str().unwrap()]));
    let merged = success(cli(&root, &["show", "child-turn"]));
    assert_eq!(merged.matches("Child result").count(), 1, "{merged}");
}

#[test]
fn hook_only_turn_keeps_the_final_reply_and_raw_tool_output() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    success(cli(root, &["init"]));
    hook(
        root,
        "codex",
        json!({"hook_event_name":"UserPromptSubmit","session_id":"s","turn_id":"t","prompt":"compare"}),
    );
    hook(
        root,
        "codex",
        json!({"hook_event_name":"PostToolUse","session_id":"s","turn_id":"t","tool_use_id":"c","tool_name":"Bash","tool_response":{"output":"sample result"}}),
    );
    hook(
        root,
        "codex",
        json!({"hook_event_name":"Stop","session_id":"s","turn_id":"t","last_assistant_message":"final scores"}),
    );
    let shown = success(cli(root, &["show", "t"]));
    assert!(shown.contains("compare") && shown.contains("final scores"));
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    let payload: Vec<u8> = db
        .query_row(
            "SELECT payload FROM hook_event WHERE event='PostToolUse'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let raw: Value =
        serde_json::from_slice(&zstd::decode_all(payload.as_slice()).unwrap()).unwrap();
    assert_eq!(raw["tool_response"]["output"], "sample result");
}
