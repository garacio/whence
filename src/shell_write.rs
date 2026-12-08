//! Static evidence of an intended write, never a reconstruction of its contents.
use anyhow::{Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};
use tree_sitter::{Language, Node, Parser, Tree};

fn parse(language: Language, source: &str) -> Result<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    parser.parse(source, None).context("parse recorded command")
}
fn children(node: Node<'_>) -> Vec<Node<'_>> {
    node.named_children(&mut node.walk())
        .filter(|n| n.kind() != "comment")
        .collect()
}
fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}
fn quoted(s: &str) -> Option<&str> {
    let q = s.chars().next()?;
    if !matches!(q, '\'' | '"') {
        return None;
    }
    let value = s.strip_prefix(q)?.strip_suffix(q)?;
    (!value.contains([q, '\\', '\n', '\r', '\0'])).then_some(value)
}
fn shell_literal<'a>(n: Node<'_>, source: &'a str) -> Option<&'a str> {
    let s = text(n, source);
    match n.kind() {
        "word"
            if !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"./_+-".contains(&b)) =>
        {
            Some(s)
        }
        "raw_string" => quoted(s),
        "string" if !s.contains(['$', '\x60']) => quoted(s),
        _ => None,
    }
}

type Variables<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;
fn literal<'a>(n: Node<'_>, src: &'a str) -> Option<&'a str> {
    (n.kind() == "string")
        .then(|| quoted(text(n, src)))
        .flatten()
}
fn values<'a>(n: Node<'_>, src: &'a str, vars: &Variables<'a>) -> BTreeSet<&'a str> {
    if n.kind() == "identifier" {
        vars.get(text(n, src)).cloned().unwrap_or_default()
    } else {
        literal(n, src).into_iter().collect()
    }
}
fn call<'n, 'a>(node: Node<'n>, src: &'a str) -> Option<(&'a str, Vec<Node<'n>>)> {
    if node.kind() != "call" {
        return None;
    }
    Some((
        text(node.child_by_field_name("function")?, src),
        children(node.child_by_field_name("arguments")?),
    ))
}
fn write_paths<'a>(n: Node<'_>, src: &'a str, vars: &Variables<'a>) -> BTreeSet<&'a str> {
    let Some((_, args)) = call(n, src) else {
        return BTreeSet::new();
    };
    let func = n.child_by_field_name("function").unwrap();
    let receiver = func.child_by_field_name("object");
    let method = func.child_by_field_name("attribute").map(|m| text(m, src));
    if matches!(method, Some("write_text" | "write_bytes"))
        && let Some(("Path" | "pathlib.Path", parts)) = receiver.and_then(|o| call(o, src))
        && let [path] = parts.as_slice()
    {
        return values(*path, src, vars);
    }
    let open = if method == Some("write") {
        receiver.and_then(|o| call(o, src))
    } else {
        Some((text(func, src), args))
    };
    if let Some(("open", args)) = open
        && let [path, mode, ..] = args.as_slice()
        && let Some(m) = literal(*mode, src)
        && matches!(m, "w" | "a" | "x" | "wt" | "at" | "xt" | "wb" | "ab" | "xb")
    {
        return values(*path, src, vars);
    }
    BTreeSet::new()
}

fn python_block<'a>(
    block: Node<'_>,
    src: &'a str,
    vars: &mut Variables<'a>,
    out: &mut BTreeSet<&'a str>,
) {
    for stmt in children(block) {
        match stmt.kind() {
            "expression_statement" => {
                for expr in children(stmt) {
                    if expr.kind() == "assignment" {
                        let (Some(lhs), Some(rhs)) = (
                            expr.child_by_field_name("left"),
                            expr.child_by_field_name("right"),
                        ) else {
                            continue;
                        };
                        out.extend(write_paths(rhs, src, vars));
                        if lhs.kind() == "identifier" {
                            let v = values(rhs, src, vars);
                            vars.insert(text(lhs, src), v);
                        } else {
                            vars.clear();
                        }
                    } else if expr.kind() == "augmented_assignment" {
                        vars.clear();
                    } else {
                        out.extend(write_paths(expr, src, vars));
                    }
                }
            }
            "for_statement" => {
                let (Some(lhs), Some(rhs), Some(body)) = (
                    stmt.child_by_field_name("left"),
                    stmt.child_by_field_name("right"),
                    stmt.child_by_field_name("body"),
                ) else {
                    continue;
                };
                // Resolve only explicit lists of literals (including a path column
                // in a list of tuples). Never evaluate a generator or path expression.
                let names = if lhs.kind() == "identifier" {
                    vec![lhs]
                } else {
                    children(lhs)
                };
                let mut nested = vars.clone();
                for name in &names {
                    nested.remove(text(*name, src));
                }
                if matches!(rhs.kind(), "list" | "tuple")
                    && names.iter().all(|n| n.kind() == "identifier")
                {
                    let rows = children(rhs);
                    for (i, name) in names.iter().enumerate() {
                        let paths: Option<BTreeSet<_>> = rows
                            .iter()
                            .map(|row| {
                                let cell = if lhs.kind() == "identifier" {
                                    *row
                                } else {
                                    if !matches!(row.kind(), "tuple" | "list")
                                        || row.named_child_count() != names.len()
                                    {
                                        return None;
                                    }
                                    row.named_child(i)?
                                };
                                literal(cell, src)
                            })
                            .collect();
                        if let Some(paths) = paths {
                            nested.insert(text(*name, src), paths);
                        }
                    }
                    if !rows.is_empty() {
                        python_block(body, src, &mut nested, out);
                    }
                } else {
                    vars.clear();
                    continue;
                }
                // Only retain bindings unaffected by the loop, including nested assignments.
                vars.retain(|key, value| {
                    nested.get(key) == Some(value) && !names.iter().any(|n| text(*n, src) == *key)
                });
            }
            "with_statement" => {
                if let Some(clause) = children(stmt)
                    .into_iter()
                    .find(|n| n.kind() == "with_clause")
                {
                    for item in children(clause) {
                        if let Some(mut v) = item.child_by_field_name("value") {
                            if v.kind() == "as_pattern"
                                && let Some(n) = v.named_child(0)
                            {
                                v = n;
                            }
                            out.extend(write_paths(v, src, vars));
                        }
                    }
                }
                vars.clear();
            }
            "assert_statement" | "pass_statement" => {}
            _ => vars.clear(),
        }
    }
}

pub fn paths(root: &Path, cwd: &Path, command: &str) -> Result<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    if !cwd.starts_with(root) {
        return Ok(out);
    }
    let tree = parse(tree_sitter_bash::LANGUAGE.into(), command)?;
    // Inspect the leading simple command only. Later commands may run with a
    // changed directory, reassigned variables, or under conditional control flow.
    let Some(stmt) = children(tree.root_node()).first().copied() else {
        return Ok(out);
    };
    if stmt.kind() != "redirected_statement"
        || stmt.has_error()
        || stmt.next_sibling().is_some_and(|n| n.kind() == "&")
    {
        return Ok(out);
    }
    let mut add = |name: &str| {
        let full = cwd.join(name);
        if let Ok(rel) = full.strip_prefix(root)
            && !rel.components().any(|c| c == Component::ParentDir)
            && rel.file_name().is_some()
        {
            out.insert(rel.components().collect());
        }
    };
    let Some(body) = stmt
        .child_by_field_name("body")
        .filter(|n| n.kind() == "command")
    else {
        return Ok(out);
    };
    for redir in stmt.children_by_field_name("redirect", &mut stmt.walk()) {
        match redir.kind() {
            "file_redirect" => {
                if redir
                    .children(&mut redir.walk())
                    .any(|n| matches!(n.kind(), ">" | ">>" | ">|"))
                    && let Some(path) = redir
                        .child_by_field_name("destination")
                        .and_then(|n| shell_literal(n, command))
                {
                    add(path);
                }
            }
            "heredoc_redirect"
                if redir.start_byte() >= body.start_byte()
                    && matches!(
                        command[body.start_byte()..redir.start_byte()]
                            .split_ascii_whitespace()
                            .collect::<Vec<_>>()
                            .as_slice(),
                        ["python3" | "python"] | ["python3" | "python", "-"]
                    ) =>
            {
                let parts = children(redir);
                let start = parts.iter().find(|n| n.kind() == "heredoc_start");
                let script = parts.iter().find(|n| n.kind() == "heredoc_body");
                if redir.child_by_field_name("descriptor").is_some()
                    || !start.is_some_and(|n| {
                        quoted(text(*n, command)).is_some()
                            && command[n.end_byte()..]
                                .split('\n')
                                .next()
                                .is_some_and(|s| s.trim().is_empty())
                    })
                {
                    continue;
                }
                if let Some(script) = script {
                    let source = text(*script, command);
                    let tree = parse(tree_sitter_python::LANGUAGE.into(), source)?;
                    if !tree.root_node().has_error() && !source.contains("chdir") {
                        let mut found = BTreeSet::new();
                        python_block(tree.root_node(), source, &mut BTreeMap::new(), &mut found);
                        for path in found {
                            add(path);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn found(cmd: &str) -> BTreeSet<PathBuf> {
        paths(Path::new("/project"), Path::new("/project/sub"), cmd).unwrap()
    }
    #[test]
    fn literal_destinations_and_python_loop() {
        let cmd = "python3 - <<'PY'\nfor p, ind in [('a', ' '*2), ('b','')]:\n    s=open(p).read()\n    for x in (s, ind):\n        assert x\n    open(p, 'w').write(s)\np='c'; s=open(p).read()\nopen(p,'w').write(s)\nPY\ncat elsewhere\n";
        assert_eq!(
            found(cmd),
            ["sub/a", "sub/b", "sub/c"].map(PathBuf::from).into()
        );
        assert_eq!(
            found("printf result >> 'out file'"),
            ["sub/out file"].map(PathBuf::from).into()
        );
    }
    #[test]
    fn reads_quotes_and_dynamic_destinations_are_not_writes() {
        for cmd in [
            "cat known",
            "echo 'open(\"known\", \"w\").write(data)'",
            "printf hi > \"$out\"",
            "cd sub && printf hi > known",
            "cat <<'PY'\nopen('known','w').write(s)\nPY",
            "python - <<'PY'\nprint(\"open('known', 'w')\")\nopen('known').read()\nPY",
            "python - <<'PY'\np='known'\np=f'{other}'\nopen(p,'w').write('v')\nPY",
            "echo hi > ../outside",
        ] {
            assert!(found(cmd).is_empty(), "{cmd}");
        }
    }
}
