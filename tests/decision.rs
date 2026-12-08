use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(dir: &Path, program: &str, args: &[&str]) -> Output {
    Command::new(program)
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Reviewer")
        .env("GIT_COMMITTER_EMAIL", "reviewer@example.invalid")
        .output()
        .unwrap()
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
const BIN: &str = env!("CARGO_BIN_EXE_whence");

#[test]
fn staged_decision_survives_squash_in_an_independent_clone() {
    let temp = tempfile::tempdir().unwrap();
    let author = temp.path().join("author");
    fs::create_dir(&author).unwrap();
    let git = |args: &[&str]| ok(run(&author, "git", args));
    let cli = |args: &[&str]| run(&author, BIN, args);
    git(&["init", "-b", "main"]);
    let file = "prompt rules";
    fs::write(author.join(file), "heading\nold\nextract A\nkeep\n").unwrap();
    git(&["add", "--", file]);
    git(&["commit", "-m", "baseline"]);
    git(&["switch", "-c", "feature"]);
    fs::write(author.join(file), "heading\nnew\nextract B\nkeep\n").unwrap();
    git(&["add", "--", file]);
    fs::write(
        author.join(file),
        "UNSTAGED\nheading\nother\nextract B\nkeep\n",
    )
    .unwrap();
    fs::write(
        author.join("decision.md"),
        "# Prompt choice\n\nWe compared eighteen articles.\n",
    )
    .unwrap();
    let digest = [
        "digest",
        "--note",
        "decision.md",
        "--no-scan",
        "prompt rules:2",
    ];
    assert!(
        !cli(&[
            "digest",
            "--note",
            "decision.md",
            "--scanner",
            "false",
            "prompt rules:2"
        ])
        .status
        .success()
    );
    assert!(
        !cli(&[
            "digest",
            "--note",
            "decision.md",
            "--no-scan",
            "prompt rules:1"
        ])
        .status
        .success()
    );
    let preview = ok(cli(&[&digest[..], &["--dry-run"]].concat()));
    assert!(preview.contains("eighteen"));
    assert!(!author.join(".whence/turns").exists());
    let published = ok(cli(&digest));
    let dest = published.trim();
    assert_eq!(fs::read_to_string(author.join(dest)).unwrap(), preview);
    assert_eq!(ok(cli(&digest)), published);
    assert_eq!(git(&["diff", "--cached", "--name-only"]).trim(), file);
    git(&["add", "--", dest]);
    git(&["commit", "-m", "prompt and extraction"]);
    fs::write(author.join("extra"), "second feature commit\n").unwrap();
    git(&["add", "extra"]);
    git(&["commit", "-m", "another change"]);
    git(&["restore", "--", file]);
    git(&["switch", "main"]);
    git(&["merge", "--squash", "feature"]);
    git(&["commit", "-m", "squashed PR"]);
    let reviewer = temp.path().join("reviewer");
    ok(run(
        temp.path(),
        "git",
        &[
            "clone",
            "--no-local",
            "--single-branch",
            author.to_str().unwrap(),
            reviewer.to_str().unwrap(),
        ],
    ));
    let why = |target: &str| ok(run(&reviewer, BIN, &["why", target]));
    assert!(why("prompt rules:2").contains("We compared eighteen articles."));
    assert!(why("prompt rules:3").contains("No shared decision"));
    assert!(why("prompt rules:4").contains("No shared decision"));
    fs::write(
        reviewer.join(file),
        "inserted\nheading\nnew\nextract B\nkeep\n",
    )
    .unwrap();
    assert!(why("prompt rules:3").contains("We compared eighteen articles."));
    assert!(why("prompt rules:1").contains("No shared decision"));
    assert!(!reviewer.join(".whence/db.sqlite").exists());
}

#[test]
fn initial_commit_and_rebased_decision_use_the_attributed_file_version() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| ok(run(root, "git", args));
    let cli = |args: &[&str]| ok(run(root, BIN, args));
    git(&["init", "-b", "main"]);
    let source = "example \"A\".txt";
    let query = format!("{source}:1");
    fs::write(root.join(source), "initial\n").unwrap();
    fs::write(root.join("body.md"), "# Initial choice\n").unwrap();
    git(&["add", "--", source]);
    let digest = [
        "digest",
        "--note",
        "body.md",
        "--scanner",
        "/bin/true",
        source,
    ];
    let first = cli(&digest);
    git(&["add", "--", first.trim()]);
    assert!(cli(&["why", &query]).contains("No shared decision"));
    git(&["commit", "-m", "initial"]);
    assert!(cli(&["why", &query]).contains("# Initial choice"));
    git(&["switch", "-c", "feature"]);
    fs::write(root.join(source), "second\n").unwrap();
    git(&["add", "--", source]);
    fs::write(root.join("body.md"), "# Second choice\n").unwrap();
    let second = cli(&digest);
    git(&["add", "--", second.trim()]);
    git(&["commit", "-m", "second"]);
    git(&["switch", "main"]);
    fs::write(root.join("independent"), "other work\n").unwrap();
    git(&["add", "independent"]);
    git(&["commit", "-m", "parallel work"]);
    git(&["switch", "feature"]);
    git(&["rebase", "main"]);
    assert!(cli(&["why", &query]).contains("# Second choice"));
    // A post-digest staged change to the same file invalidates the binding.
    fs::write(root.join(source), "third\n").unwrap();
    git(&["add", "--", source]);
    fs::write(root.join("body.md"), "# Stale note\n").unwrap();
    let third = cli(&digest);
    fs::write(root.join(source), "third\nextra\n").unwrap();
    git(&["add", "--", source, third.trim()]);
    git(&["commit", "-m", "file changed after digest"]);
    assert!(cli(&["why", &query]).contains("No shared decision"));
}
