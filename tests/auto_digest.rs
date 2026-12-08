use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_whence");
fn script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn commit_generates_scans_and_stages_only_attributed_lines() {
    for provider in ["claude", "codex"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("author");
        fs::create_dir(&root).unwrap();
        let tools = tmp.path().join("tools");
        fs::create_dir(&tools).unwrap();
        let mut entries = vec![tools.clone()];
        entries.extend(env::split_paths(&env::var_os("PATH").unwrap()));
        let path = env::join_paths(entries).unwrap();
        let cmd = |exe: &str, args: &[&str]| {
            let mut c = Command::new(exe);
            c.current_dir(&root)
                .args(args)
                .env("PATH", &path)
                .env("PROBE", tmp.path())
                .env_remove("WHENCE_INTERNAL")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
            c
        };
        let git = |args: &[&str]| ok(cmd("git", args).output().unwrap());
        let cli = |args: &[&str]| ok(cmd(BIN, args).output().unwrap());
        let hook = |mut p: Value| {
            p["cwd"] = json!(root);
            p["session_id"] = json!("session");
            p["prompt_id"] = json!("turn");
            let mut c = cmd(BIN, &["hook", "claude"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin
                .take()
                .unwrap()
                .write_all(p.to_string().as_bytes())
                .unwrap();
            ok(c.wait_with_output().unwrap());
        };
        git(&["init", "-b", "main"]);
        let baseline: &[u8] = if provider == "claude" {
            b"heading\nold\xff\n"
        } else {
            b"heading\nold\n"
        };
        fs::write(root.join("settings"), baseline).unwrap();
        git(&["add", "settings"]);
        git(&["commit", "-m", "baseline"]);
        cli(&["init"]);
        let scanner = tools.join("scan 'note'");
        script(
            &scanner,
            "#!/bin/sh\ncat > \"$PROBE/scanned\"\ntest ! -f \"$PROBE/reject\"\n",
        );
        script(
            &tools.join(provider),
            r#"#!/bin/sh
set -eu
test "$WHENCE_INTERNAL" = 1
test -z "${GIT_INDEX_FILE:-}"
cat > "$PROBE/input"
echo run >> "$PROBE/calls"
trial=$(wc -l < "$PROBE/calls")
case "$0" in
  */codex) case " $* " in *' --ephemeral '*) ;; *) exit 11;; esac
           printf '# Decision %s\nPrefer measured result.\npassword := "invented secret"\n' "$trial" > decision.md ;;
  */claude) case " $* " in *' --no-session-persistence '*) ;; *) exit 12;; esac
            printf '# Decision %s\nPrefer measured result.\npassword := "invented secret"\n' "$trial" ;;
esac
"#,
        );
        let enable = [
            "enable-digest",
            "--provider",
            provider,
            "--scanner",
            scanner.to_str().unwrap(),
        ];
        cli(&enable);
        cli(&enable);
        hook(
            json!({"hook_event_name":"UserPromptSubmit","prompt":"compare alternatives\napi_key: str = pretend_value_123"}),
        );
        let observed = "only-in-worktree\nheading\nmeasured=42\n";
        let shell = provider == "codex";
        let call = if shell {
            json!({"tool_name":"Bash","tool_use_id":"call","tool_input":{"command":"printf 'source' > settings"}})
        } else {
            json!({"tool_name":"Write","tool_use_id":"call","tool_input":{"file_path":"settings","content":observed}})
        };
        let mut pre = call.clone();
        pre["hook_event_name"] = json!("PreToolUse");
        hook(pre);
        fs::write(root.join("settings"), observed).unwrap();
        fs::write(root.join("neighbor"), "unrelated-neighbor\n").unwrap();
        let mut post = call;
        post["hook_event_name"] = json!("PostToolUse");
        post["tool_response"] = json!("raw tool output");
        hook(post);
        // Two open Bash calls, both naming the same actual destination.
        for id in ["c1", "c2"] {
            hook(
                json!({"hook_event_name":"PreToolUse","tool_name":"Bash","tool_use_id":id,"tool_input":{"command":"echo x > ambiguous"}}),
            );
        }
        fs::write(root.join("ambiguous"), "overlapping-calls\n").unwrap();
        for id in ["c1", "c2"] {
            hook(
                json!({"hook_event_name":"PostToolUse","tool_name":"Bash","tool_use_id":id,"tool_input":{"command":"echo x > ambiguous"}}),
            );
        }
        hook(json!({"hook_event_name":"Stop","last_assistant_message":"Experiment completed"}));
        // Partial staging, with a manual edit next to the attributed change.
        fs::write(
            root.join("settings"),
            "heading\nmeasured=42\nmanual-change\n",
        )
        .unwrap();
        git(&["add", "settings", "neighbor", "ambiguous"]);
        fs::write(root.join("settings"), observed).unwrap();
        fs::write(tmp.path().join("reject"), "").unwrap();
        assert!(
            !cmd("git", &["commit", "-m", "rejected"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(
            git(&["diff", "--cached", "--name-only"]).trim(),
            "ambiguous\nneighbor\nsettings"
        );
        assert_eq!(fs::read_dir(root.join(".whence/turns")).unwrap().count(), 0);
        fs::remove_file(tmp.path().join("reject")).unwrap();
        let first_preview = cli(&["auto-digest", "--provider", provider, "--dry-run"]);
        assert!(first_preview.contains("# Decision 2"));
        assert_eq!(fs::read_dir(root.join(".whence/turns")).unwrap().count(), 0);
        // A later hook can reject the commit after pre-commit staged the note.
        let veto = root.join(".git/hooks/commit-msg");
        script(&veto, "#!/bin/sh\nexit 1\n");
        assert!(
            !cmd("git", &["commit", "-m", "veto"])
                .output()
                .unwrap()
                .status
                .success()
        );
        let input = fs::read_to_string(tmp.path().join("input")).unwrap();
        for evidence in [
            "Write all headings and prose in English",
            "compare alternatives",
            "Experiment completed",
            "measured=42",
        ] {
            assert!(input.contains(evidence));
        }
        for excluded in [
            "only-in-worktree",
            "manual-change",
            "raw tool output",
            "pretend_value_123",
            "unrelated-neighbor",
            "overlapping-calls",
        ] {
            assert!(!input.contains(excluded));
        }
        fs::remove_file(veto).unwrap();
        let note_path = git(&["diff", "--cached", "--name-only", "--", ".whence/turns"]);
        assert_eq!(
            git(&["show", &format!(":{}", note_path.trim())]),
            first_preview
        );
        // An explicit-path commit advances HEAD while leaving the rejected note staged.
        fs::write(root.join("unrelated"), "one\n").unwrap();
        git(&["add", "unrelated"]);
        git(&["commit", "-m", "path limited", "--", "unrelated"]);
        // Dropping the staged change after a veto must remove just our stale note.
        git(&["restore", "--staged", "settings", "neighbor", "ambiguous"]);
        fs::write(root.join("unrelated"), "two\n").unwrap();
        git(&["add", "unrelated"]);
        git(&["commit", "-m", "unrelated"]);
        assert_eq!(
            git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]).trim(),
            "unrelated"
        );
        assert!(git(&["diff", "--cached", "--name-only"]).is_empty());
        assert_eq!(fs::read_dir(root.join(".whence/turns")).unwrap().count(), 0);
        fs::write(
            root.join("settings"),
            "heading\nmeasured=42\nmanual-change\n",
        )
        .unwrap();
        git(&["add", "settings"]);
        fs::write(root.join("settings"), observed).unwrap();
        let preview = cli(&["auto-digest", "--provider", provider, "--dry-run"]);
        assert!(preview.contains("[REDACTED]") && !preview.contains("invented secret"));
        let expected = if shell {
            cli(&["auto-digest", "--provider", provider]);
            let file = note_path.trim();
            let revised = preview.replace("# Decision 2", "# Reviewed decision");
            fs::write(
                root.join(file),
                revised.replace("# Reviewed decision", "password := \"test credential\""),
            )
            .unwrap();
            git(&["add", "--", file]);
            let denied = cmd("git", &["commit", "-m", "rejected edit"])
                .output()
                .unwrap();
            assert!(
                !denied.status.success()
                    && String::from_utf8_lossy(&denied.stderr).contains("possible credential")
            );
            fs::write(root.join(file), &revised).unwrap();
            git(&["add", "--", file]);
            assert_eq!(
                cli(&["auto-digest", "--dry-run", "--provider", provider]),
                revised
            );
            revised
        } else {
            first_preview
        };
        git(&["commit", "-m", "decision"]);
        assert_eq!(
            fs::read_to_string(tmp.path().join("calls"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let names = git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]);
        assert_eq!(names.lines().count(), 2);
        let note = names
            .lines()
            .find(|p| p.starts_with(".whence/turns/decision-"))
            .unwrap();
        let scanned = fs::read_to_string(tmp.path().join("scanned")).unwrap();
        assert!(scanned.contains("[REDACTED]") && !scanned.contains("invented secret"));
        assert_eq!(
            scanned.contains("whence observed this change during a Claude Code `Bash` call."),
            shell
        );
        assert_eq!(
            git(&["show", &format!("HEAD:{note}")]),
            fs::read_to_string(tmp.path().join("scanned")).unwrap()
        );
        assert_eq!(git(&["show", &format!("HEAD:{note}")]), expected);
        assert_eq!(
            git(&["show", "HEAD:settings"]),
            "heading\nmeasured=42\nmanual-change\n"
        );
        let reader = tmp.path().join("reader");
        git(&["clone", "--no-local", ".", reader.to_str().unwrap()]);
        let why = |arg: &str| {
            ok(cmd(BIN, &["why", arg])
                .current_dir(&reader)
                .output()
                .unwrap())
        };
        assert!(why("settings:2").contains("Prefer measured result."));
        assert!(why("settings:3").contains("No shared decision"));
        assert!(!reader.join(".whence/db.sqlite").exists());
        let tip = git(&["rev-parse", "HEAD"]);
        git(&["restore", "--", "settings"]);
        git(&["switch", "-c", "squash", "HEAD^"]);
        hook(json!({"hook_event_name":"SessionStart"}));
        git(&["merge", "--squash", tip.trim()]);
        git(&["commit", "-m", "squashed feature"]);
        assert_eq!(git(&["show", &format!("HEAD:{note}")]), expected);
    }
}
