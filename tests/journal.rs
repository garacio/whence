use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_whence");

#[test]
fn terminal_event_and_snapshot_survive_a_broken_transcript() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    run(&root, &["init"]);
    let input = json!({"file_path":"sample","content":"new\n"});
    hook(&root, "claude", "PreToolUse", "c", "Write", &input);
    fs::write(root.join("sample"), "new\n").unwrap();
    let transcript = tmp.path().join("broken.jsonl");
    fs::write(&transcript, "malformed-json\n").unwrap();
    let event = json!({"hook_event_name":"PostToolUse","session_id":"claude","prompt_id":"claude","tool_use_id":"c","tool_name":"Write","tool_input":input,"cwd":root,"transcript_path":transcript});
    let out = stdin(
        cmd(&root, &["hook", "claude"]),
        event.to_string().as_bytes(),
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("archive"));
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    let (state,payload):(String,Vec<u8>)=db.query_row("SELECT state,payload FROM live_call,hook_event WHERE native_id='c' AND event='PostToolUse'",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(state, "post");
    assert_eq!(
        zstd::decode_all(payload.as_slice()).unwrap(),
        event.to_string().as_bytes()
    );
    assert!(run(&root, &["why", "sample:1"]).contains("content-match"));
    fs::write(root.join("manual"), "other\n").unwrap();
    hook(&root, "codex", "SessionStart", "unused", "Bash", &json!({}));
    assert!(run(&root, &["why", "manual:1"]).contains("external"));
}

#[test]
fn failed_scan_closes_the_call_and_marks_the_next_observation_unknown() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    run(root, &["init"]);
    let input = json!({"file_path":"example","content":"new\n"});
    hook(root, "claude", "PreToolUse", "c", "Write", &input);
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER inject_failure BEFORE INSERT ON live_version BEGIN SELECT RAISE(ABORT,'test snapshot failure'); END").unwrap();
    fs::write(root.join("example"), "new\n").unwrap();
    let event = json!({"hook_event_name":"PostToolUse","session_id":"claude","prompt_id":"claude","tool_use_id":"c","tool_name":"Write","tool_input":input,"cwd":root});
    let out = stdin(cmd(root, &["hook", "claude"]), event.to_string().as_bytes());
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("test snapshot failure")
    );
    assert_eq!(
        db.query_row("SELECT state FROM live_call WHERE native_id='c'", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "post"
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM live_head WHERE path=cast('example' as blob)",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER inject_failure").unwrap();
    hook(root, "codex", "SessionStart", "unused", "Bash", &json!({}));
    assert!(run(root, &["why", "example:1"]).contains("unknown"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM live_candidate", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
#[cfg(target_os = "linux")]
fn reap_only_terminated_clients_and_close_legacy_calls_explicitly() {
    use std::io::Read;
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    run(&root, &["init"]);
    let shell = tmp.path().join("claude");
    fs::copy("/bin/sh", &shell).unwrap();
    let payload = tmp.path().join("payload");
    fs::write(&payload,json!({"hook_event_name":"PreToolUse","session_id":"temporary","prompt_id":"t","cwd":root,"tool_name":"Bash","tool_use_id":"c","tool_input":{}}).to_string()).unwrap();
    let mut owner = Command::new(shell)
        .args([
            "-c",
            r#""$1" hook claude < "$2" || exit $?; printf ready; read release"#,
            "claude",
            BIN,
        ])
        .arg(payload)
        .current_dir(&root)
        .env_remove("WHENCE_INTERNAL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 5];
    owner.stdout.take().unwrap().read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"ready");
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT pid FROM call_owner", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        owner.id()
    );
    hook(&root, "codex", "PreToolUse", "parallel", "Bash", &json!({}));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM live_call WHERE state='open'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    owner.stdin.take().unwrap().write_all(b"end\n").unwrap();
    assert!(owner.wait().unwrap().success());
    hook(&root, "codex", "SessionStart", "unused", "Bash", &json!({}));
    assert_eq!(
        db.query_row(
            "SELECT state FROM live_call WHERE session='temporary'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "interrupted"
    );
    assert!(run(&root, &["close-session", "codex", "codex"]).contains("1 open call"));
    assert!(run(&root, &["close-session", "codex", "codex"]).contains("0 open call"));
}
fn cmd(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(root)
        .args(args)
        .env_remove("WHENCE_INTERNAL");
    cmd
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn run(root: &Path, args: &[&str]) -> String {
    ok(cmd(root, args).output().unwrap())
}
fn stdin(mut cmd: Command, data: &[u8]) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(data).unwrap();
    child.wait_with_output().unwrap()
}
fn hook(root: &Path, provider: &str, phase: &str, id: &str, tool: &str, input: &Value) {
    let mut p = json!({"hook_event_name":phase,"session_id":provider,"tool_use_id":id,"tool_name":tool,"tool_input":input,"cwd":root});
    p[if provider == "codex" {
        "turn_id"
    } else {
        "prompt_id"
    }] = json!(provider);
    ok(stdin(
        cmd(root, &["hook", provider]),
        &serde_json::to_vec(&p).unwrap(),
    ));
}

#[test]
fn snapshots_after_import_and_overlapping_calls() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let transcript = dir.path().join("historical.jsonl");
    fs::write(&transcript,format!("{}\n",json!({"type":"user","sessionId":"historical","uuid":"old","promptId":"imported","cwd":root,"message":{"content":"before init"}}))).unwrap();
    run(root, &["import", transcript.to_str().unwrap()]);
    fs::create_dir(root.join(".claude")).unwrap();
    fs::write(
        root.join(".claude/settings.local.json"),
        r#"{"permissions":{},"hooks":{"Stop":[{"matcher":"other","hooks":[]}]}}"#,
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    fs::create_dir(root.join("ignored")).unwrap();
    fs::write(root.join("ignored/cache"), "cache").unwrap();
    fs::write(root.join("original"), "old\n").unwrap();
    run(root, &["init"]);
    let settings = fs::read(root.join(".claude/settings.local.json")).unwrap();
    run(root, &["init"]);
    assert_eq!(
        settings,
        fs::read(root.join(".claude/settings.local.json")).unwrap()
    );
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM live_op", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert!(run(root, &["show", "--verbose", "imported"]).contains("historical.jsonl:1"));
    assert!(!run(root, &["log"]).contains("ignored/cache"));
    let prompt = json!({"hook_event_name":"UserPromptSubmit","session_id":"codex","turn_id":"codex","prompt":"make a change","cwd":root});
    ok(stdin(
        cmd(root, &["hook", "codex"]),
        &serde_json::to_vec(&prompt).unwrap(),
    ));
    let shell = json!({"command":"long build"});
    let patch = json!({"command":"*** Begin Patch\n*** Update File: original\n@@\n-manual\n+patched\n*** Add File: second\n+ok\n*** End Patch"});
    fs::write(root.join("original"), "manual\n").unwrap();
    hook(root, "claude", "PreToolUse", "outer", "Bash", &shell);
    hook(root, "codex", "PreToolUse", "inner", "apply_patch", &patch);
    fs::write(root.join("original"), "patched\n").unwrap();
    fs::write(root.join("second"), "ok\n").unwrap();
    hook(root, "claude", "PostToolUse", "outer", "Bash", &shell);
    hook(root, "codex", "PostToolUse", "inner", "apply_patch", &patch);
    hook(root, "codex", "PostToolUse", "inner", "apply_patch", &patch);
    let shown = run(root, &["show", "codex"]);
    for needle in [
        "make a change",
        "claude:Bash",
        "codex:apply_patch",
        "content-match",
        "-manual",
        "+patched",
        "+ok",
    ] {
        assert!(shown.contains(needle), "{shown}");
    }
    let log = run(root, &["log", "--session", "codex"]);
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains("second"));
    let id: String = db
        .query_row("SELECT id FROM live_op WHERE kind='external'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let diff = run(root, &["show", &id]);
    assert!(diff.contains("-old") && diff.contains("+manual"));
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM live_evidence WHERE reason='content-match'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        2
    );
    assert!(run(root, &["status"]).contains("1 transcripts, 1 records"));
}

#[test]
fn init_installs_history_skill_and_preserves_local_edits() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    run(root, &["init"]);
    let claude = root.join(".claude/skills/whence-history/SKILL.md");
    let codex = root.join(".agents/skills/whence-history/SKILL.md");
    let packaged = include_bytes!("../assets/whence-history/SKILL.md");
    assert_eq!(fs::read(&claude).unwrap(), packaged);
    assert_eq!(fs::read(&codex).unwrap(), packaged);
    fs::write(&claude, "project-specific skill").unwrap();
    fs::remove_file(&codex).unwrap();
    assert!(run(root, &["init"]).contains("Keeping existing skill"));
    assert_eq!(fs::read(&claude).unwrap(), b"project-specific skill");
    assert_eq!(fs::read(&codex).unwrap(), packaged);
}
#[test]
fn error_paths_and_metadata() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    ok(stdin(cmd(root, &["hook"]), b"bad input"));
    assert!(!root.join(".whence").exists());
    run(root, &["init"]);
    let output = stdin(cmd(root, &["hook", "claude"]), b"broken");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        fs::read_to_string(root.join(".whence/hook.log"))
            .unwrap()
            .contains("parse hook input")
    );
    let mut internal = cmd(root, &["hook", "claude"]);
    internal.env("WHENCE_INTERNAL", "1");
    ok(stdin(internal, b"bad"));
    let sh = json!({"command":"build"});
    hook(root, "claude", "PreToolUse", "fail", "Bash", &sh);
    fs::write(root.join("bin"), b"\0changed").unwrap();
    symlink("missing", root.join("ln")).unwrap();
    hook(root, "claude", "PostToolUseFailure", "fail", "Bash", &sh);
    hook(root, "claude", "PreToolUse", "stopped", "Bash", &sh);
    fs::set_permissions(root.join("bin"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(root.join("ln")).unwrap();
    hook(root, "claude", "Stop", "unused", "Bash", &sh);
    let diff = run(root, &["show", "claude"]);
    assert!(
        diff.contains("binary:") && diff.contains("120777 -> absent") && diff.contains("100755")
    );
    assert!(run(root, &["status"]).contains("interrupted claude claude stopped"));
}

#[test]
fn line_origins_survive_edits_and_migration() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("note:sample");
    fs::write(&file, "heading\n").unwrap();
    run(root, &["init"]);
    let payload = json!({"hook_event_name":"UserPromptSubmit","session_id":"claude","prompt_id":"claude","prompt":"add two lines","cwd":root});
    ok(stdin(
        cmd(root, &["hook", "claude"]),
        &serde_json::to_vec(&payload).unwrap(),
    ));
    let write = json!({"file_path":file,"content":"heading\nalpha\nbeta\n"});
    hook(root, "claude", "PreToolUse", "write-id", "Write", &write);
    fs::write(&file, write["content"].as_str().unwrap()).unwrap();
    hook(root, "claude", "PostToolUse", "write-id", "Write", &write);
    let before = run(&sub, &["why", "note:sample:3"]);
    assert!(
        before.contains("agent  claude/Write")
            && before.contains("write-id")
            && before.contains("Prompt: add two lines"),
        "{before}"
    );
    fs::write(&file, "preface\nheading\naltered\nbeta\n").unwrap();
    let stale = cmd(&sub, &["why", "note:sample:3"]).output().unwrap();
    assert!(
        !stale.status.success()
            && String::from_utf8_lossy(&stale.stderr).contains("unrecorded changes")
    );
    let shell = json!({"command":"read it"});
    hook(root, "codex", "PreToolUse", "read-id", "Bash", &shell);
    hook(root, "codex", "PostToolUse", "read-id", "Bash", &shell);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    hook(root, "claude", "Stop", "unused", "unused", &json!({}));
    let check = || {
        assert!(run(&sub, &["why", "note:sample:2"]).contains("baseline"));
        assert!(run(&sub, &["why", "note:sample:3"]).contains("external"));
        let after = run(&sub, &["why", "note:sample:4"]);
        assert_eq!(
            after.lines().skip(1).collect::<Vec<_>>(),
            before.lines().skip(1).collect::<Vec<_>>()
        );
        let whole = run(&sub, &["why", "note:sample"]);
        assert!(whole.contains("4  agent  claude/Write"));
        assert!(
            !cmd(&sub, &["why", "note:sample:5"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            !cmd(&sub, &["why", "note:sample:0"])
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    check();
    // Remove only the derived index in the fixture, leaving the original stage-1 schema and snapshots.
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    db.execute_batch("DROP TABLE line_run; DROP TABLE line_index_state")
        .unwrap();
    check();
    let count: i64 = db
        .query_row("SELECT count(*) FROM line_run", [], |r| r.get(0))
        .unwrap();
    run(root, &["init"]);
    assert_eq!(
        db.query_row("SELECT count(*) FROM line_run", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        count
    );
}

#[test]
fn uncertain_calls_and_file_boundaries() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let file = root.join("text");
    fs::write(&file, "stay\r\nold\r\n").unwrap();
    run(root, &["init"]);
    let shell = json!({"command":"build"});
    hook(root, "codex", "PreToolUse", "uncertain", "Bash", &shell);
    fs::write(&file, "stay\nnew").unwrap();
    hook(root, "codex", "PostToolUse", "uncertain", "Bash", &shell);
    assert!(run(root, &["why", "text:1"]).contains("baseline"));
    let line = run(root, &["why", "text:2"]);
    assert!(
        line.contains("unknown")
            && line.contains("observed during call")
            && line.contains("uncertain")
    );
    fs::write(&file, b"\0\xff").unwrap();
    hook(root, "claude", "Stop", "x", "x", &json!({}));
    assert!(
        !cmd(root, &["why", "text:1"])
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(&file, "stay\nnew\n").unwrap();
    hook(root, "claude", "Stop", "x", "x", &json!({}));
    assert!(run(root, &["why", "text"]).contains("1-2  external"));
    fs::remove_file(&file).unwrap();
    hook(root, "claude", "Stop", "x", "x", &json!({}));
    assert!(
        !cmd(root, &["why", "text"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let write = json!({"file_path":file,"content":"stay\nnew\n"});
    hook(root, "claude", "PreToolUse", "recreate", "Write", &write);
    fs::write(&file, "stay\nnew\n").unwrap();
    hook(root, "claude", "PostToolUse", "recreate", "Write", &write);
    assert!(run(root, &["why", "text"]).contains("1-2  agent  claude/Write"));
    fs::write(&file, "").unwrap();
    hook(root, "claude", "Stop", "x", "x", &json!({}));
    assert!(run(root, &["why", "text"]).contains("Empty file"));
    assert!(
        !cmd(root, &["why", "text:1"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn why_reports_competing_matches_and_real_transcript_locations() {
    let project = tempdir().unwrap();
    let evidence = tempdir().unwrap();
    let root = project.path();
    run(root, &["init"]);
    let file = root.join("same");
    let record = json!({"type":"assistant","sessionId":"claude","cwd":root,"uuid":"row1","message":{"content":[{"type":"tool_use","id":"first","name":"Write"}]}});
    let source = evidence.path().join("session.jsonl");
    fs::write(
        &source,
        format!(
            "{}\n{}\n",
            json!({"type":"api-request-blob","message":record["message"]}),
            record
        ),
    )
    .unwrap();
    let event = |phase: &str, call: &str| {
        let p = json!({"hook_event_name":phase,"session_id":"claude","tool_use_id":call,"tool_name":"Write","tool_input":{"file_path":file,"content":"same\n"},"cwd":root,"transcript_path":source});
        ok(stdin(
            cmd(root, &["hook", "claude"]),
            &serde_json::to_vec(&p).unwrap(),
        ));
    };
    event("PreToolUse", "first");
    event("PreToolUse", "second");
    fs::write(&file, "same\n").unwrap();
    event("PostToolUse", "first");
    event("PostToolUse", "second");
    let answer = run(root, &["why", "same:1"]);
    assert!(
        answer.contains("\nunknown  ")
            && answer.matches("content-match  claude:Write").count() == 2
    );
    assert!(answer.contains("session.jsonl:2") && !answer.contains("session.jsonl:1"));
    fs::remove_file(&source).unwrap();
    assert!(run(root, &["why", "same:1"]).contains("session.jsonl:2"));
}

#[test]
fn why_separates_observed_return_from_an_earlier_turn() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let file = root.join("settings.conf");
    fs::write(&file, "title\ntimeout = 10\n").unwrap();
    run(root, &["init"]);
    let db = Connection::open(root.join(".whence/db.sqlite")).unwrap();
    let latest = || {
        db.query_row(
            "SELECT id FROM live_op ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let submit = |turn: &str, prompt: &str| {
        let p = json!({"hook_event_name":"UserPromptSubmit","session_id":"session","prompt_id":turn,"prompt":prompt,"cwd":root});
        ok(stdin(
            cmd(root, &["hook", "claude"]),
            &serde_json::to_vec(&p).unwrap(),
        ));
    };
    for (id, old, new) in [("first", "10", "30"), ("second", "30", "60")] {
        submit(id, &format!("set timeout to {new}"));
        let mut p = json!({"hook_event_name":"PreToolUse","session_id":"session","prompt_id":id,"tool_use_id":id,"tool_name":"Edit","cwd":root,
                         "tool_input":{"file_path":file,"old_string":old,"new_string":new}});
        ok(stdin(
            cmd(root, &["hook", "claude"]),
            &serde_json::to_vec(&p).unwrap(),
        ));
        fs::write(&file, format!("title\ntimeout = {new}\n")).unwrap();
        p["hook_event_name"] = json!("PostToolUse");
        ok(stdin(
            cmd(root, &["hook", "claude"]),
            &serde_json::to_vec(&p).unwrap(),
        ));
    }
    let first:String=db.query_row("SELECT live_op.id FROM live_candidate JOIN live_call ON live_call.id=caller JOIN live_op ON seq=op WHERE native_id='first'",[],|r|r.get(0)).unwrap();
    let second = latest();
    fs::write(&file, "different title\ntimeout = 30\n").unwrap();
    let partial = cmd(root, &["why", "settings.conf:2"]).output().unwrap();
    assert!(!partial.status.success() && partial.stdout.is_empty());
    fs::write(&file, "title\ntimeout = 30\n").unwrap();
    let immediate = run(root, &["why", "settings.conf:2"]);
    for expected in [
        "Unrecorded change",
        "Earlier identical file:",
        &first,
        "Prompt: set timeout to 30",
    ] {
        assert!(immediate.contains(expected), "{immediate}");
    }
    assert_eq!(latest(), second);
    submit("follow-up", "read only");
    let observed = latest();
    let check = || {
        let line = run(root, &["why", "settings.conf:2"]);
        assert!(
            line.contains(&format!("Return observed: {observed}  external")),
            "{line}"
        );
        assert!(line.contains(&format!("Earlier identical file: {first}")));
        assert!(line.contains("Prompt: set timeout to 30"));
        assert!(!line.contains("set timeout to 60") && !line.contains("read only"));
        let all = run(root, &["why", "settings.conf"]);
        assert!(all.contains("2  external") && all.contains("2  agent  claude/Edit"));
    };
    check();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    submit("chmod", "check mode");
    assert_ne!(latest(), observed);
    check();
    // A verified new edit may independently reproduce a previous version.
    let write = json!({"file_path":file,"content":"title\ntimeout = 60\n"});
    hook(root, "codex", "PreToolUse", "write-again", "Write", &write);
    fs::write(&file, "title\ntimeout = 60\n").unwrap();
    hook(root, "codex", "PostToolUse", "write-again", "Write", &write);
    let repeated = run(root, &["why", "settings.conf:2"]);
    assert!(
        repeated.contains("codex:Write  write-again")
            && repeated.contains("Prompt: set timeout to 60")
    );
    fs::write(&file, "title\ntimeout = 30\n").unwrap();
    submit("later", "read");
    assert!(
        run(root, &["why", "settings.conf:2"])
            .contains(&format!("Earlier identical file: {first}"))
    );
    // The old path's history cannot be used to explain the next file at that name.
    fs::remove_file(&file).unwrap();
    submit("deleted", "file deleted");
    fs::write(&file, "title\ntimeout = 30\n").unwrap();
    submit("new", "new file");
    let recreated = run(root, &["why", "settings.conf:2"]);
    assert!(recreated.contains("external") && !recreated.contains("Earlier identical file"));
}
