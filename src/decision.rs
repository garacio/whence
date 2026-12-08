use crate::{line_index, project::reject_symlink};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffTag, capture_diff_slices};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Seek, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Command, Stdio},
};

pub(crate) const DIR: &str = ".whence/turns";
const MARKER: &str = "<!-- whence-decision-v1 ";

#[derive(Serialize, Deserialize)]
pub(crate) struct Binding {
    pub blob: String,
    pub ranges: Vec<[usize; 2]>,
}

pub(crate) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["--literal-pathspecs", "-c", "core.quotePath=false"])
        .args(args)
        .output()
        .context("start git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn regular(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

fn selection(target: &str) -> Result<(&str, Option<[usize; 2]>)> {
    if let Some((path, suffix)) = target.rsplit_once(':') {
        let (first, last) = suffix.split_once('-').unwrap_or((suffix, suffix));
        if !first.is_empty()
            && first.bytes().all(|b| b.is_ascii_digit())
            && (last.is_empty() || last.bytes().all(|b| b.is_ascii_digit()))
        {
            let first = first.parse()?;
            let last = last.parse().context("invalid end of staged line range")?;
            ensure!(
                first > 0 && last >= first,
                "invalid staged line range in {target}"
            );
            return Ok((path, Some([first, last])));
        }
    }
    Ok((target, None))
}

pub(crate) fn staged(
    root: &Path,
    path: &str,
    selected: Option<[usize; 2]>,
) -> Result<Option<(Binding, Vec<u8>)>> {
    let raw = git(
        root,
        &[
            "diff",
            "--cached",
            "--raw",
            "-z",
            "--no-abbrev",
            "--no-renames",
            "--no-ext-diff",
            "--",
            path,
        ],
    )?;
    let fields: Vec<_> = raw.split(|&b| b == 0).collect();
    ensure!(
        fields.len() == 3 && fields[1] == path.as_bytes(),
        "expected one staged file"
    );
    let header: Vec<_> = std::str::from_utf8(fields[0])?
        .trim_start_matches(':')
        .split_whitespace()
        .collect();
    ensure!(header.len() == 5, "malformed staged diff header");
    if !matches!(header[4], "A" | "M") || !regular(header[1]) {
        return Ok(None);
    }
    let after = git(root, &["cat-file", "blob", header[3]])?;
    let before = if header[4] == "A" {
        Vec::new()
    } else {
        ensure!(regular(header[0]), "previous version is not a regular file");
        git(root, &["cat-file", "blob", header[2]])?
    };
    // A binary-to-text transition starts a new line history, as in line_index.
    let before: Vec<_> = line_index::text(&before)
        .into_iter()
        .flat_map(|s| s.split_inclusive('\n'))
        .collect();
    let Some(text) = line_index::text(&after) else {
        return Ok(None);
    };
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    let [first, last] = selected.unwrap_or([1, lines.len()]);
    ensure!(
        last <= lines.len(),
        "line {last} exceeds staged file length {}",
        lines.len()
    );
    let mut ranges = Vec::new();
    for edit in capture_diff_slices(Algorithm::Myers, &before, &lines) {
        let (tag, _, right) = edit.as_tag_tuple();
        if tag != DiffTag::Equal && !right.is_empty() {
            let a = first.max(right.start + 1);
            let b = last.min(right.end);
            if a <= b {
                ranges.push([a, b]);
            }
        }
    }
    if ranges.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        Binding {
            blob: header[3].to_owned(),
            ranges,
        },
        after,
    )))
}

pub fn digest(
    root: &Path,
    note: &Path,
    scanner: Option<&Path>,
    no_scan: bool,
    dry_run: bool,
    targets: &[String],
) -> Result<()> {
    ensure!(
        git(root, &["rev-parse", "--show-prefix"])? == b"\n",
        "shared decisions require whence and Git to use the same project root"
    );
    let body = fs::read_to_string(note).with_context(|| format!("read {}", note.display()))?;
    ensure!(
        !body.trim().is_empty() && !body.contains('\0'),
        "expected a nonempty Markdown note"
    );
    let mut bindings: BTreeMap<String, Binding> = BTreeMap::new();
    for target in targets {
        let (name, range) = selection(target)?;
        let full = env::current_dir()?.join(name);
        let parent = full
            .parent()
            .context("expected a file path")?
            .canonicalize()?;
        let rel = parent
            .strip_prefix(root)
            .context("target is outside project")?
            .join(full.file_name().context("expected a file name")?);
        ensure!(
            !rel.starts_with(".whence") && !rel.starts_with(".git"),
            "expected a project source path"
        );
        let path = rel.to_str().context("decision paths must be UTF-8")?;
        let (new, _) = staged(root, path, range)
            .with_context(|| format!("bind {target}"))?
            .with_context(|| {
                format!("{target}: selection has no added or replaced staged text lines")
            })?;
        if let Some(old) = bindings.get_mut(path) {
            ensure!(
                old.blob == new.blob,
                "Git index changed while preparing {target}"
            );
            old.ranges.extend(new.ranges);
            old.ranges.sort_unstable();
            old.ranges.dedup();
        } else {
            bindings.insert(path.to_owned(), new);
        }
    }
    let markdown = markdown(&body, &bindings)?;
    ensure!(
        no_scan || crate::redact::text(&markdown) == markdown,
        "handwritten note or file path contains a possible credential; edit the draft before publishing"
    );
    scan(scanner, &markdown)?;
    if dry_run {
        print!("{markdown}");
    } else {
        println!("{}", publish(root, &markdown)?);
    }
    Ok(())
}

pub(crate) fn markdown(body: &str, bindings: &BTreeMap<String, Binding>) -> Result<String> {
    ensure!(
        !body.trim().is_empty() && !body.contains('\0'),
        "expected nonempty Markdown"
    );
    let attrs = serde_json::to_string(bindings)?.replace('>', "\\u003e");
    Ok(format!("{}\n\n{MARKER}{attrs} -->\n", body.trim_end()))
}

pub(crate) fn parse_note(md: &str) -> Result<(&str, BTreeMap<String, Binding>)> {
    let (body, footer) = md
        .trim_end()
        .rsplit_once('\n')
        .context("missing decision binding")?;
    let json = footer
        .strip_prefix(MARKER)
        .and_then(|s| s.strip_suffix(" -->"))
        .context("invalid decision binding")?;
    Ok((body.trim_end(), serde_json::from_str(json)?))
}
pub(crate) fn scan(scanner: Option<&Path>, markdown: &str) -> Result<()> {
    if let Some(scanner) = scanner {
        let mut input = tempfile::tempfile()?;
        input.write_all(markdown.as_bytes())?;
        input.rewind()?;
        let status = Command::new(scanner)
            .stdin(input)
            .stdout(Stdio::null())
            .status()
            .with_context(|| format!("run scanner {}", scanner.display()))?;
        ensure!(
            status.success(),
            "scanner {} returned {status}",
            scanner.display()
        );
    }
    Ok(())
}
pub(crate) fn note_path(markdown: &str) -> String {
    format!(
        "{DIR}/decision-{}.md",
        blake3::hash(markdown.as_bytes()).to_hex()
    )
}
pub(crate) fn publish(root: &Path, markdown: &str) -> Result<String> {
    let dir = root.join(DIR);
    reject_symlink(&root.join(".whence"))?;
    reject_symlink(&dir)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let name = note_path(markdown);
    let dest = root.join(&name);
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    temp.write_all(markdown.as_bytes())?;
    temp.as_file().sync_all()?;
    if let Err(err) = temp.persist_noclobber(&dest) {
        if err.error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(err.into());
        }
        reject_symlink(&dest)?;
        ensure!(
            fs::read(&dest)? == markdown.as_bytes(),
            "existing note differs: {}",
            dest.display()
        );
    }
    Ok(name)
}

pub fn lookup(root: &Path, rel: &Path, line: usize) -> Result<Vec<(String, String)>> {
    // Projects with only a local journal can use why without Git.
    let dir = root.join(DIR);
    if !root.join(".git").try_exists()?
        || !dir.try_exists()?
        || fs::read_dir(&dir)?.next().transpose()?.is_none()
    {
        return Ok(Vec::new());
    }
    let Some(path) = rel.to_str() else {
        return Ok(Vec::new());
    };
    let listing = git(root, &["ls-files", "-z", "--", path])?;
    if listing.strip_suffix(&[0]) != Some(path.as_bytes()) {
        return Ok(Vec::new());
    }
    if !fs::symlink_metadata(root.join(rel))?.is_file() {
        return Ok(Vec::new());
    }
    // There can already be staged sources and decision notes on an unborn branch.
    let head = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()?;
    if head.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    ensure!(
        head.status.success(),
        "resolve Git HEAD: {}",
        String::from_utf8_lossy(&head.stderr)
    );
    let blame = git(
        root,
        &[
            "blame",
            "--line-porcelain",
            "-L",
            &format!("{line},{line}"),
            "--",
            path,
        ],
    )?;
    let blame = std::str::from_utf8(&blame)?;
    let mut header = blame
        .lines()
        .next()
        .context("missing blame header")?
        .split_whitespace();
    let commit = header.next().context("missing blame commit")?;
    if commit.bytes().all(|b| b == b'0') {
        return Ok(Vec::new());
    }
    let original: usize = header.next().context("missing blame line")?.parse()?;
    let filename = blame
        .lines()
        .find_map(|s| s.strip_prefix("filename "))
        .context("missing blame path")?;
    let files = git(
        root,
        &[
            "diff-tree",
            "--root",
            "-m",
            "-r",
            "--no-commit-id",
            "--no-renames",
            "--diff-filter=A",
            "--name-only",
            "-z",
            commit,
            "--",
            DIR,
        ],
    )?;
    let mut found = BTreeMap::new();
    for name in files
        .split(|&b| b == 0)
        .filter(|n| n.starts_with(b".whence/turns/decision-") && n.ends_with(b".md"))
    {
        let name = std::str::from_utf8(name)?;
        let bytes = git(root, &["cat-file", "blob", &format!("{commit}:{name}")])?;
        let md = std::str::from_utf8(&bytes)?;
        let (body, bindings) = parse_note(md).with_context(|| format!("parse {name}"))?;
        for (source, binding) in bindings {
            if (!filename.starts_with('"') && source != filename)
                || !binding
                    .ranges
                    .iter()
                    .any(|[a, b]| (*a..=*b).contains(&original))
            {
                continue;
            }
            // ls-tree and blame use the same Git quoting for unusual pathnames.
            let entry = git(root, &["ls-tree", commit, "--", &source])?;
            let entry = std::str::from_utf8(&entry)?.trim_end_matches('\n');
            if let Some((meta, path)) = entry.split_once('\t')
                && path == filename
                && meta.split_whitespace().nth(2) == Some(binding.blob.as_str())
            {
                found.insert(name.to_owned(), body.trim_end().to_owned());
            }
        }
    }
    Ok(found.into_iter().collect())
}
