//! Automated full-path static guard enforcing the 4-layer 0-cycle crate
//! architecture (`service -> runtime -> policy -> core`), layer purity,
//! safety lint preservation, and documentation link integrity.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    DoubleColon,
    Punct(char),
    Literal,
}

fn tokenize_rust(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < n {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // String literal
        if b == b'"' {
            i += 1;
            while i < n && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(n);
            tokens.push(Token::Literal);
            continue;
        }
        // Raw string / raw byte string: r#"..."# or br#"..."#
        if b == b'r' || (b == b'b' && i + 1 < n && bytes[i + 1] == b'r') {
            let mut j = i + if b == b'b' { 2 } else { 1 };
            let mut hashes = 0usize;
            while j < n && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                i = j + 1;
                let mut end = String::with_capacity(1 + hashes);
                end.push('"');
                for _ in 0..hashes {
                    end.push('#');
                }
                if let Some(pos) = src[i..].find(&end) {
                    i += pos + end.len();
                } else {
                    i = n;
                }
                tokens.push(Token::Literal);
                continue;
            }
        }
        // Byte string b"..."
        if b == b'b' && i + 1 < n && bytes[i + 1] == b'"' {
            i += 2;
            while i < n && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(n);
            tokens.push(Token::Literal);
            continue;
        }
        // Byte char b'...'
        if b == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
            i += 2;
            while i < n && bytes[i] != b'\'' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(n);
            tokens.push(Token::Literal);
            continue;
        }
        // Char literal vs lifetime
        if b == b'\'' {
            if i + 2 < n && bytes[i + 1] == b'\\' {
                i += 2;
                while i < n && bytes[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(n);
                tokens.push(Token::Literal);
                continue;
            }
            if i + 2 < n && bytes[i + 2] == b'\'' {
                i += 3;
                tokens.push(Token::Literal);
                continue;
            }
            i += 1;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Literal);
            continue;
        }
        if b == b':' && i + 1 < n && bytes[i + 1] == b':' {
            tokens.push(Token::DoubleColon);
            i += 2;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Ident(src[start..i].to_owned()));
            continue;
        }
        if b.is_ascii_digit() {
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Literal);
            continue;
        }
        tokens.push(Token::Punct(b as char));
        i += 1;
    }
    tokens
}

/// Remove `#[cfg(test)]` annotated items (including stacked attributes on the
/// same item) so analysis reflects non-test production code across both default
/// and `--features internal` builds.
fn strip_cfg_test_items(tokens: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let n = tokens.len();
    let mut i = 0usize;
    while i < n {
        if tokens[i] == Token::Punct('#') && i + 1 < n && tokens[i + 1] == Token::Punct('[') {
            let attr_start = i;
            let mut j = i;
            let mut is_cfg_test = false;
            while j < n
                && tokens[j] == Token::Punct('#')
                && j + 1 < n
                && tokens[j + 1] == Token::Punct('[')
            {
                let mut k = j + 2;
                let mut depth = 1usize;
                let mut attr_idents = Vec::new();
                while k < n && depth > 0 {
                    match &tokens[k] {
                        Token::Punct('[') => depth += 1,
                        Token::Punct(']') => depth -= 1,
                        Token::Ident(s) if depth == 1 => attr_idents.push(s.as_str()),
                        Token::Punct(c) if depth == 1 => match c {
                            '(' => attr_idents.push("("),
                            ')' => attr_idents.push(")"),
                            ',' => attr_idents.push(","),
                            _ => {}
                        },
                        _ => {}
                    }
                    k += 1;
                }
                if attr_idents == ["cfg", "(", "test", ")"] {
                    is_cfg_test = true;
                }
                j = k;
            }
            if is_cfg_test {
                let mut k = j;
                while k < n {
                    if tokens[k] == Token::Punct(';') {
                        k += 1;
                        break;
                    }
                    if tokens[k] == Token::Punct('{') {
                        let mut depth = 1usize;
                        k += 1;
                        while k < n && depth > 0 {
                            match tokens[k] {
                                Token::Punct('{') => depth += 1,
                                Token::Punct('}') => depth -= 1,
                                _ => {}
                            }
                            k += 1;
                        }
                        break;
                    }
                    k += 1;
                }
                i = k;
                continue;
            }
            out.extend_from_slice(&tokens[attr_start..j]);
            i = j;
            continue;
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

fn parse_use_tree(tokens: &[Token], mut i: usize, prefix: &[String]) -> (Vec<Vec<String>>, usize) {
    let mut paths = Vec::new();
    let n = tokens.len();
    while i < n {
        if matches!(tokens[i], Token::Punct(';') | Token::Punct('}')) {
            break;
        }
        let mut cur = prefix.to_vec();
        let mut emitted_group = false;
        while i < n {
            match &tokens[i] {
                Token::DoubleColon => i += 1,
                Token::Ident(seg) if seg == "as" => {
                    i = (i + 2).min(n);
                    break;
                }
                Token::Ident(seg) => {
                    cur.push(seg.clone());
                    i += 1;
                }
                Token::Punct('*') => {
                    cur.push("*".to_owned());
                    i += 1;
                    break;
                }
                Token::Punct('{') => {
                    let (sub, next) = parse_use_tree(tokens, i + 1, &cur);
                    paths.extend(sub);
                    i = next;
                    if i < n && tokens[i] == Token::Punct('}') {
                        i += 1;
                    }
                    emitted_group = true;
                    break;
                }
                _ => break,
            }
        }
        if !emitted_group && !cur.is_empty() {
            paths.push(cur);
        }
        if i < n && tokens[i] == Token::Punct(',') {
            i += 1;
            continue;
        }
        break;
    }
    (paths, i)
}

fn extract_crate_and_super_paths(tokens: &[Token]) -> Vec<Vec<String>> {
    let mut paths = Vec::new();
    let n = tokens.len();
    let mut i = 0usize;
    while i < n {
        if matches!(&tokens[i], Token::Ident(s) if s == "use") {
            let (sub, next) = parse_use_tree(tokens, i + 1, &[]);
            paths.extend(sub);
            i = next.saturating_add(1);
            continue;
        }
        if matches!(&tokens[i], Token::Ident(s) if s == "crate" || s == "super") {
            let Token::Ident(first) = &tokens[i] else {
                unreachable!();
            };
            let mut cur = vec![first.clone()];
            let mut j = i + 1;
            while j + 1 < n && tokens[j] == Token::DoubleColon {
                if let Token::Ident(seg) = &tokens[j + 1] {
                    cur.push(seg.clone());
                    j += 2;
                } else {
                    break;
                }
            }
            if cur.len() >= 2 {
                paths.push(cur);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    paths
}

fn collect_files(dir: &Path, ext: &str, exclude_dir: Option<&Path>, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if exclude_dir.is_some_and(|ex| path == ex) {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, ext, exclude_dir, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

fn file_to_module(src_root: &Path, file: &Path) -> Vec<String> {
    let rel = file.strip_prefix(src_root).expect("relative path");
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(last) = parts.last_mut()
        && let Some(stem) = last.strip_suffix(".rs")
    {
        *last = stem.to_owned();
    }
    if parts.last().map(String::as_str) == Some("mod") {
        parts.pop();
    }
    if parts == ["lib"] {
        parts.clear();
    }
    parts
}

fn resolve_module_path(
    src_mod: &[String],
    segs: &[String],
    known_mods: &BTreeSet<Vec<String>>,
) -> Option<Vec<String>> {
    let abs: Vec<String> = match segs.first().map(String::as_str)? {
        "crate" => segs[1..].to_vec(),
        "super" => {
            let mut cur = src_mod.to_vec();
            let mut k = 0usize;
            while k < segs.len() && segs[k] == "super" {
                cur.pop()?;
                k += 1;
            }
            cur.extend_from_slice(&segs[k..]);
            cur
        }
        _ => return None,
    };
    let clean: Vec<String> = abs
        .into_iter()
        .filter(|s| s != "self" && s != "*")
        .collect();
    if clean.is_empty() {
        return None;
    }
    for len in (1..=clean.len().min(3)).rev() {
        let cand = clean[..len].to_vec();
        if known_mods.contains(&cand) {
            return Some(cand);
        }
    }
    let top = vec![clean[0].clone()];
    known_mods.contains(&top).then_some(top)
}

fn assert_acyclic(scope: &str, edges: &BTreeSet<(String, String)>) {
    let mut nodes: BTreeSet<String> = BTreeSet::new();
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (u, v) in edges {
        if u == v {
            continue;
        }
        nodes.insert(u.clone());
        nodes.insert(v.clone());
        adj.entry(u.clone()).or_default().insert(v.clone());
    }
    let mut indeg: BTreeMap<String, usize> = nodes.iter().map(|n| (n.clone(), 0)).collect();
    for targets in adj.values() {
        for v in targets {
            *indeg.entry(v.clone()).or_default() += 1;
        }
    }
    let mut queue: VecDeque<String> = indeg
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(node, _)| node.clone())
        .collect();
    while let Some(u) = queue.pop_front() {
        if let Some(targets) = adj.get(&u) {
            for v in targets {
                let entry = indeg.get_mut(v).expect("node in map");
                *entry -= 1;
                if *entry == 0 {
                    queue.push_back(v.clone());
                }
            }
        }
    }
    let cycle_nodes: BTreeSet<String> = indeg
        .into_iter()
        .filter_map(|(node, deg)| (deg > 0).then_some(node))
        .collect();
    if !cycle_nodes.is_empty() {
        let mut details = String::new();
        for u in &cycle_nodes {
            if let Some(targets) = adj.get(u) {
                for v in targets {
                    if cycle_nodes.contains(v) {
                        details.push_str(&format!("  {u} -> {v}\n"));
                    }
                }
            }
        }
        panic!("dependency cycle detected in {scope}:\n{details}");
    }
}

#[test]
fn four_layer_module_dag_has_zero_cycles() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let tests_dir = src_root.join("tests");
    let mut prod_files = Vec::new();
    collect_files(&src_root, "rs", Some(&tests_dir), &mut prod_files);
    assert!(
        !prod_files.is_empty(),
        "expected production .rs files under {}",
        src_root.display()
    );

    let known_mods: BTreeSet<Vec<String>> = prod_files
        .iter()
        .map(|f| file_to_module(&src_root, f))
        .collect();

    // Confirm expected 4-layer module populations exist.
    for (layer, expected) in [
        (
            "core",
            &[
                "capture", "entry", "graph", "limits", "outbox", "queue", "ranks", "state", "store",
            ][..],
        ),
        (
            "policy",
            &[
                "chain",
                "eviction",
                "ingress",
                "membership",
                "packing",
                "query",
                "waiting",
            ][..],
        ),
        (
            "runtime",
            &[
                "block_assembler",
                "compute",
                "jobs",
                "pool",
                "publisher",
                "relay",
                "template",
                "verification",
            ][..],
        ),
        ("service", &["builder", "controller", "gate", "message"][..]),
    ] {
        for sub in expected {
            assert!(
                known_mods.contains(&vec![layer.to_owned(), (*sub).to_owned()]),
                "missing expected module {layer}::{sub}"
            );
        }
    }

    let layer_rank = |name: &str| -> Option<u8> {
        match name {
            "core" => Some(1),
            "policy" => Some(2),
            "runtime" => Some(3),
            "service" => Some(4),
            _ => None,
        }
    };

    let mut top_edges: BTreeSet<(String, String)> = BTreeSet::new();
    let mut intra_layer: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut leaf_edges: BTreeSet<(String, String)> = BTreeSet::new();
    let mut upward_violations: Vec<String> = Vec::new();

    for file in &prod_files {
        let src_mod = file_to_module(&src_root, file);
        if src_mod.is_empty() {
            continue;
        }
        let source = fs::read_to_string(file).expect("read source file");
        let tokens = strip_cfg_test_items(&tokenize_rust(&source));
        for segs in extract_crate_and_super_paths(&tokens) {
            let Some(target) = resolve_module_path(&src_mod, &segs, &known_mods) else {
                continue;
            };
            if src_mod[0] != target[0] {
                if let (Some(src_rank), Some(tgt_rank)) =
                    (layer_rank(&src_mod[0]), layer_rank(&target[0]))
                    && tgt_rank > src_rank
                {
                    upward_violations.push(format!(
                        "{} ({}) -> {} (via {})",
                        src_mod.join("::"),
                        file.display(),
                        target.join("::"),
                        segs.join("::")
                    ));
                }
                top_edges.insert((src_mod[0].clone(), target[0].clone()));
            }
            if layer_rank(&src_mod[0]).is_some()
                && src_mod[0] == target[0]
                && src_mod.len() >= 2
                && target.len() >= 2
                && src_mod[1] != target[1]
            {
                intra_layer
                    .entry(src_mod[0].clone())
                    .or_default()
                    .insert((src_mod[1].clone(), target[1].clone()));
            }
            let is_ancestor =
                src_mod.len() < target.len() && target[..src_mod.len()] == src_mod[..];
            let is_descendant =
                target.len() < src_mod.len() && src_mod[..target.len()] == target[..];
            if src_mod != target && !is_ancestor && !is_descendant {
                leaf_edges.insert((src_mod.join("::"), target.join("::")));
            }
        }
    }

    assert!(
        upward_violations.is_empty(),
        "upward layer dependencies forbidden:\n{}",
        upward_violations.join("\n")
    );
    assert_acyclic("top-level modules", &top_edges);
    for layer in ["core", "policy", "runtime", "service"] {
        let edges = intra_layer.remove(layer).unwrap_or_default();
        assert_acyclic(&format!("layer::{layer}"), &edges);
    }
    assert_acyclic("all leaf submodules", &leaf_edges);
}

#[test]
fn layer_purity_and_safety_invariants() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(
        !src_root.join("authority").exists(),
        "legacy flat authority/ directory must not exist"
    );

    let tests_dir = src_root.join("tests");
    let mut prod_files = Vec::new();
    collect_files(&src_root, "rs", Some(&tests_dir), &mut prod_files);

    let mut expect_count = 0usize;
    let mut violations = Vec::new();
    for file in &prod_files {
        let src_mod = file_to_module(&src_root, file);
        let source = fs::read_to_string(file).expect("read source file");
        let tokens = strip_cfg_test_items(&tokenize_rust(&source));

        // Count non-test `#[expect(` attributes.
        for window in tokens.windows(4) {
            if matches!(
                window,
                [
                    Token::Punct('#'),
                    Token::Punct('['),
                    Token::Ident(name),
                    Token::Punct('('),
                ] if name == "expect"
            ) {
                expect_count += 1;
            }
        }

        let Some(layer) = src_mod.first().map(String::as_str) else {
            continue;
        };
        if layer == "core" {
            for tok in &tokens {
                if let Token::Ident(id) = tok
                    && matches!(
                        id.as_str(),
                        "block_offload" | "ComputePool" | "Endpoints" | "Publisher"
                    )
                {
                    violations.push(format!("{}: core references `{id}`", file.display()));
                }
            }
            for window in tokens.windows(2) {
                if matches!(window, [Token::Ident(t), Token::DoubleColon] if t == "thread") {
                    violations.push(format!("{}: core references `thread::`", file.display()));
                }
            }
        }
        if layer == "policy" {
            for tok in &tokens {
                if let Token::Ident(id) = tok
                    && matches!(
                        id.as_str(),
                        "block_offload" | "ComputePool" | "Endpoints" | "Publisher" | "Pool"
                    )
                {
                    violations.push(format!("{}: policy references `{id}`", file.display()));
                }
            }
            for window in tokens.windows(3) {
                if matches!(
                    window,
                    [Token::Ident(t), Token::DoubleColon, Token::Ident(s)]
                        if t == "thread" && s == "scope"
                ) {
                    violations.push(format!(
                        "{}: policy references `thread::scope`",
                        file.display()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "layer purity violations:\n{}",
        violations.join("\n")
    );
    assert!(
        expect_count <= 13,
        "non-test #[expect(...)] count regressed: {expect_count} > 13"
    );

    let lib_src = fs::read_to_string(src_root.join("lib.rs")).expect("read lib.rs");
    for lint in [
        "clippy::arithmetic_side_effects",
        "clippy::await_holding_lock",
        "clippy::expect_used",
        "clippy::indexing_slicing",
        "clippy::panic",
        "clippy::unreachable",
        "clippy::unwrap_used",
    ] {
        assert!(
            lib_src.contains(lint),
            "lib.rs must retain safety lint `{lint}`"
        );
    }
}

#[test]
fn docs_relative_links_resolve() {
    let docs_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let mut md_files = Vec::new();
    collect_files(&docs_root, "md", None, &mut md_files);
    assert!(!md_files.is_empty(), "expected docs under tx-pool/docs");

    let mut broken = Vec::new();
    for file in &md_files {
        let base = file.parent().expect("doc parent dir");
        let text = fs::read_to_string(file).expect("read markdown");
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i + 2 < bytes.len() {
            if bytes[i] == b']' && bytes[i + 1] == b'(' {
                let start = i + 2;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b')' && bytes[end] != b'\n' {
                    end += 1;
                }
                if end < bytes.len() && bytes[end] == b')' {
                    let raw = &text[start..end];
                    if !raw.starts_with("http://")
                        && !raw.starts_with("https://")
                        && !raw.starts_with('#')
                    {
                        let target = raw.split('#').next().unwrap_or("");
                        if !target.is_empty() && !base.join(target).exists() {
                            broken.push(format!("{}: broken link `{raw}`", file.display()));
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
            i += 1;
        }
    }
    assert!(
        broken.is_empty(),
        "broken documentation links:\n{}",
        broken.join("\n")
    );
}

#[test]
fn dag_guard_parser_self_check() {
    let sample = r##"
        use crate::{
            core::{entry::Error, store::Store},
            policy::ingress,
        };
        #[cfg(feature = "internal")]
        fn internal_only() {
            let _ = super::sibling::item();
        }
        #[cfg(test)]
        mod tests {
            use crate::service::TxPoolController;
        }
        /* nested /* comment with crate::service::Fake */ */
        const LITERAL: &str = "crate::service::Fake";
        const RAW: &str = r#"crate::service::Fake"#;
    "##;
    let tokens = strip_cfg_test_items(&tokenize_rust(sample));
    let paths = extract_crate_and_super_paths(&tokens);
    let rendered: BTreeSet<String> = paths.into_iter().map(|p| p.join("::")).collect();
    assert!(rendered.contains("crate::core::entry::Error"));
    assert!(rendered.contains("crate::core::store::Store"));
    assert!(rendered.contains("crate::policy::ingress"));
    assert!(rendered.contains("super::sibling::item"));
    assert!(
        !rendered.iter().any(|p| p.contains("service")),
        "cfg(test), comments, and strings must not leak into production paths: {rendered:?}"
    );

    // Verify cycle detection trips on a 2-node cycle.
    let cyclic: BTreeSet<(String, String)> = [
        ("a".to_owned(), "b".to_owned()),
        ("b".to_owned(), "a".to_owned()),
    ]
    .into_iter()
    .collect();
    let caught = std::panic::catch_unwind(|| assert_acyclic("synthetic", &cyclic)).is_err();
    assert!(caught, "assert_acyclic must panic on cycles");
}
