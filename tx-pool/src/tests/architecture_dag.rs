//! Semantic static architecture guard enforcing:
//! 1. Strict 4-layer downward DAG (`service -> runtime -> policy -> core`)
//! 2. Zero cycles at layer, intra-layer module, and leaf submodule granularities
//!    (resolving parent `pub use` re-exports and cross-file inherent `impl` calls)
//! 3. Test-layer fixture & attachment boundaries (`common/{txs,store,policy}` and
//!    `core`-attached tests never import upper layers)
//! 4. Layer purity, safety lints (`#[expect(...)] <= 13`, 7 deny lints), and doc links

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
};

/// Single-struct split-`impl` directories whose `mod.rs` defines the primary
/// struct while sibling submodules split cohesive method groups. Parent `mod.rs`
/// <-> child edges are permitted only inside these declared units; sibling-to-
/// sibling edges inside every directory are strictly checked for zero cycles.
const SPLIT_IMPL_UNITS: &[&str] = &[
    "core::state",
    "core::store",
    "policy::packing",
    "runtime::block_assembler",
    "runtime::pool",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    DoubleColon,
    Punct(char),
    Literal,
}

fn tokenize(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let n = b.len();
    let (mut out, mut i) = (Vec::new(), 0usize);
    while i < n {
        match b[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'/' if i + 1 < n && b[i + 1] == b'/' => {
                i += 2;
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                let mut depth = 1usize;
                i += 2;
                while i < n && depth > 0 {
                    if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < n && b[i] == b'*' && b[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => {
                i += 1;
                while i < n && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(n);
                out.push(Token::Literal);
            }
            b'r' | b'b'
                if (b[i] == b'r' || (i + 1 < n && b[i + 1] == b'r')) && {
                    let mut j = i + if b[i] == b'b' { 2 } else { 1 };
                    while j < n && b[j] == b'#' {
                        j += 1;
                    }
                    j < n && b[j] == b'"'
                } =>
            {
                let mut j = i + if b[i] == b'b' { 2 } else { 1 };
                let hashes = b[j..].iter().take_while(|&&c| c == b'#').count();
                j += hashes + 1;
                let end = format!("\"{}", "#".repeat(hashes));
                i = src[j..].find(&end).map_or(n, |p| j + p + end.len());
                out.push(Token::Literal);
            }
            b'b' if i + 1 < n && matches!(b[i + 1], b'"' | b'\'') => {
                let q = b[i + 1];
                i += 2;
                while i < n && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(n);
                out.push(Token::Literal);
            }
            b'\'' => {
                if i + 2 < n && b[i + 1] == b'\\' {
                    i += 2;
                    while i < n && b[i] != b'\'' {
                        i += 1;
                    }
                    i = (i + 1).min(n);
                } else if i + 2 < n && b[i + 2] == b'\'' {
                    i += 3;
                } else {
                    i += 1;
                    while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                }
                out.push(Token::Literal);
            }
            b':' if i + 1 < n && b[i + 1] == b':' => {
                out.push(Token::DoubleColon);
                i += 2;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(src[start..i].to_owned()));
            }
            c if c.is_ascii_digit() => {
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Literal);
            }
            c => {
                out.push(Token::Punct(c as char));
                i += 1;
            }
        }
    }
    out
}

fn skip_balanced(tokens: &[Token], open_idx: usize, open: char, close: char) -> usize {
    let (mut i, mut depth) = (open_idx + 1, 1usize);
    while i < tokens.len() && depth > 0 {
        if tokens[i] == Token::Punct(open) {
            depth += 1;
        } else if tokens[i] == Token::Punct(close) {
            depth -= 1;
        }
        i += 1;
    }
    i
}

/// Strip `#[cfg(test)]` items (keeping `#[cfg(feature = "internal")]`).
fn strip_cfg_test(tokens: &[Token]) -> Vec<Token> {
    let (mut out, mut i, n) = (Vec::with_capacity(tokens.len()), 0usize, tokens.len());
    while i < n {
        if tokens[i] == Token::Punct('#') && tokens.get(i + 1) == Some(&Token::Punct('[')) {
            let (attr_start, mut j, mut is_cfg_test) = (i, i, false);
            while j + 1 < n && tokens[j] == Token::Punct('#') && tokens[j + 1] == Token::Punct('[')
            {
                let end = skip_balanced(tokens, j + 1, '[', ']');
                let inner = &tokens[j + 2..end.saturating_sub(1)];
                if matches!(
                    inner,
                    [
                        Token::Ident(cfg),
                        Token::Punct('('),
                        Token::Ident(t),
                        Token::Punct(')'),
                    ] if cfg == "cfg" && t == "test"
                ) {
                    is_cfg_test = true;
                }
                j = end;
            }
            if is_cfg_test {
                let mut k = j;
                while k < n {
                    if tokens[k] == Token::Punct(';') {
                        k += 1;
                        break;
                    }
                    if tokens[k] == Token::Punct('{') {
                        k = skip_balanced(tokens, k, '{', '}');
                        break;
                    }
                    k += 1;
                }
                i = k;
                continue;
            }
            out.extend_from_slice(&tokens[attr_start..j]);
            i = j;
        } else {
            out.push(tokens[i].clone());
            i += 1;
        }
    }
    out
}

struct UseItem {
    segs: Vec<String>,
    alias: Option<String>,
}

struct ExtractedPaths {
    uses: Vec<(bool, Vec<UseItem>)>,
    refs: Vec<Vec<String>>,
}

/// Parse a `use ...;` tree into `UseItem` entries.
fn parse_use_tree(tokens: &[Token], mut i: usize, prefix: &[String]) -> (Vec<UseItem>, usize) {
    let mut items = Vec::new();
    let n = tokens.len();
    while i < n && !matches!(tokens[i], Token::Punct(';') | Token::Punct('}')) {
        let (mut cur, mut alias, mut grouped) = (prefix.to_vec(), None, false);
        while i < n {
            match &tokens[i] {
                Token::DoubleColon => i += 1,
                Token::Ident(s) if s == "as" => {
                    if let Some(Token::Ident(a)) = tokens.get(i + 1) {
                        alias = Some(a.clone());
                    }
                    i = (i + 2).min(n);
                    break;
                }
                Token::Ident(s) => {
                    cur.push(s.clone());
                    i += 1;
                }
                Token::Punct('*') => {
                    cur.push("*".to_owned());
                    i += 1;
                    break;
                }
                Token::Punct('{') => {
                    let (sub, next) = parse_use_tree(tokens, i + 1, &cur);
                    items.extend(sub);
                    i = next + usize::from(tokens.get(next) == Some(&Token::Punct('}')));
                    grouped = true;
                    break;
                }
                _ => break,
            }
        }
        if !grouped && !cur.is_empty() {
            items.push(UseItem { segs: cur, alias });
        }
        if tokens.get(i) == Some(&Token::Punct(',')) {
            i += 1;
        } else {
            break;
        }
    }
    (items, i)
}

/// Normalize `crate::`/`super::`/`self::`/relative use paths against `src_mod`.
fn normalize_path(
    src_mod: &[String],
    segs: &[String],
    allow_relative: bool,
) -> Option<Vec<String>> {
    let mut abs = match segs.first().map(String::as_str)? {
        "crate" => segs[1..].to_vec(),
        "super" => {
            let mut cur = src_mod.to_vec();
            let mut k = 0;
            while k < segs.len() && segs[k] == "super" {
                cur.pop()?;
                k += 1;
            }
            cur.extend_from_slice(&segs[k..]);
            cur
        }
        "self" => {
            let mut cur = src_mod.to_vec();
            cur.extend_from_slice(&segs[1..]);
            cur
        }
        _ if allow_relative => {
            let mut cur = src_mod.to_vec();
            cur.extend_from_slice(segs);
            cur
        }
        _ => return None,
    };
    abs.retain(|s| s != "self");
    (!abs.is_empty()).then_some(abs)
}

/// Extract `use` declarations and qualified `crate::`/`super::` paths.
fn extract_paths(tokens: &[Token]) -> ExtractedPaths {
    let (mut uses, mut refs, mut i, n) = (Vec::new(), Vec::new(), 0usize, tokens.len());
    while i < n {
        let is_pub = matches!(&tokens[i], Token::Ident(s) if s == "pub");
        if is_pub {
            let mut j = i + 1;
            if tokens.get(j) == Some(&Token::Punct('(')) {
                j = skip_balanced(tokens, j, '(', ')');
            }
            if matches!(tokens.get(j), Some(Token::Ident(s)) if s == "use") {
                let (items, next) = parse_use_tree(tokens, j + 1, &[]);
                uses.push((true, items));
                i = next.saturating_add(1);
                continue;
            }
        }
        if matches!(&tokens[i], Token::Ident(s) if s == "use") {
            let (items, next) = parse_use_tree(tokens, i + 1, &[]);
            uses.push((false, items));
            i = next.saturating_add(1);
            continue;
        }
        if matches!(&tokens[i], Token::Ident(s) if s == "crate" || s == "super") {
            let Token::Ident(first) = &tokens[i] else {
                unreachable!();
            };
            let (mut cur, mut j) = (vec![first.clone()], i + 1);
            while j + 1 < n && tokens[j] == Token::DoubleColon {
                if let Token::Ident(seg) = &tokens[j + 1] {
                    cur.push(seg.clone());
                    j += 2;
                } else {
                    break;
                }
            }
            if cur.len() >= 2 {
                refs.push(cur);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    ExtractedPaths { uses, refs }
}

/// Extract inherent `impl TypeName { ... }` blocks as `(type_name, body_slice)`.
fn extract_inherent_impls(tokens: &[Token]) -> Vec<(String, &[Token])> {
    let (mut impls, mut i, n) = (Vec::new(), 0usize, tokens.len());
    while i < n {
        if matches!(&tokens[i], Token::Ident(s) if s == "impl") {
            let mut j = i + 1;
            if tokens.get(j) == Some(&Token::Punct('<')) {
                j = skip_balanced(tokens, j, '<', '>');
            }
            let (mut head_idents, mut is_trait_impl) = (Vec::new(), false);
            while j < n && tokens[j] != Token::Punct('{') {
                match &tokens[j] {
                    Token::Ident(s) if s == "for" => {
                        is_trait_impl = true;
                        break;
                    }
                    Token::Ident(s) if s == "where" => {
                        while j < n && tokens[j] != Token::Punct('{') {
                            j += 1;
                        }
                        break;
                    }
                    Token::Punct('<') => j = skip_balanced(tokens, j, '<', '>'),
                    Token::Ident(s) => {
                        head_idents.push(s.clone());
                        j += 1;
                    }
                    _ => j += 1,
                }
            }
            if !is_trait_impl && tokens.get(j) == Some(&Token::Punct('{')) {
                let end = skip_balanced(tokens, j, '{', '}');
                if let Some(ty) = head_idents.last() {
                    impls.push((ty.clone(), &tokens[j + 1..end.saturating_sub(1)]));
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    impls
}

/// Extract top-level `fn <name>` definitions inside an inherent `impl` body.
fn extract_impl_methods(body: &[Token]) -> Vec<String> {
    let (mut methods, mut i, mut depth) = (Vec::new(), 0usize, 0usize);
    while i < body.len() {
        match &body[i] {
            Token::Punct('{') => depth += 1,
            Token::Punct('}') => depth = depth.saturating_sub(1),
            Token::Ident(s) if depth == 0 && s == "fn" => {
                if let Some(Token::Ident(name)) = body.get(i + 1) {
                    methods.push(name.clone());
                }
            }
            _ => {}
        }
        i += 1;
    }
    methods
}

struct GraphReport {
    upward_violations: Vec<String>,
    top_edges: BTreeSet<(String, String)>,
    intra_layer: BTreeMap<String, BTreeSet<(String, String)>>,
    leaf_edges: BTreeSet<(String, String)>,
}

fn layer_rank(name: &str) -> Option<u8> {
    match name {
        "core" => Some(1),
        "policy" => Some(2),
        "runtime" => Some(3),
        "service" => Some(4),
        _ => None,
    }
}

/// Build semantic dependency graphs from `(module_path -> Rust source)` map.
/// Resolves:
/// - direct `crate::`/`super::` imports and qualified paths
/// - parent `pub(...) use` re-exports back to their true defining submodule
/// - cross-file inherent `impl Type` method calls (`self.m()`, `Self::m()`, `Type::m()`)
fn analyze_modules(modules: &BTreeMap<Vec<String>, String>) -> GraphReport {
    let known_mods: BTreeSet<Vec<String>> = modules.keys().cloned().collect();
    let split_units: BTreeSet<&str> = SPLIT_IMPL_UNITS.iter().copied().collect();

    let tokenized: BTreeMap<Vec<String>, Vec<Token>> = modules
        .iter()
        .map(|(m, src)| (m.clone(), strip_cfg_test(&tokenize(src))))
        .collect();

    // Pass 1: collect parent `pub(...) use` re-exports and inherent `impl` method owners.
    let mut reexports: BTreeMap<(Vec<String>, String), Vec<String>> = BTreeMap::new();
    let mut inherent_methods: BTreeMap<(Vec<String>, String, String), Vec<String>> =
        BTreeMap::new();

    for (src_mod, tokens) in &tokenized {
        let extracted = extract_paths(tokens);
        for (is_pub, items) in extracted.uses {
            if !is_pub {
                continue;
            }
            for UseItem { segs, alias } in items {
                let Some(abs) = normalize_path(src_mod, &segs, true) else {
                    continue;
                };
                if abs.last().map(String::as_str) == Some("*") {
                    continue;
                }
                if let Some(exported) = alias.or_else(|| abs.last().cloned()) {
                    reexports.insert((src_mod.clone(), exported), abs);
                }
            }
        }
        if let Some(parent_dir) = (src_mod.len() >= 2).then(|| {
            if known_mods
                .iter()
                .any(|m| m.len() > src_mod.len() && m.starts_with(src_mod))
            {
                src_mod.clone()
            } else {
                src_mod[..src_mod.len() - 1].to_vec()
            }
        }) {
            for (ty, body) in extract_inherent_impls(tokens) {
                for meth in extract_impl_methods(body) {
                    inherent_methods
                        .entry((parent_dir.clone(), ty.clone(), meth))
                        .or_insert_with(|| src_mod.clone());
                }
            }
        }
    }

    // Resolve an absolute path through re-exports to its true defining module.
    let resolve_target = |mut abs: Vec<String>| -> Option<Vec<String>> {
        for _ in 0..8 {
            if abs.len() >= 2 {
                let parent = abs[..abs.len() - 1].to_vec();
                let sym = abs[abs.len() - 1].clone();
                if let Some(next) = reexports.get(&(parent, sym))
                    && *next != abs
                {
                    abs = next.clone();
                    continue;
                }
            }
            break;
        }
        for len in (1..=abs.len()).rev() {
            let cand = abs[..len].to_vec();
            if known_mods.contains(&cand) {
                return Some(cand);
            }
        }
        None
    };

    let mut report = GraphReport {
        upward_violations: Vec::new(),
        top_edges: BTreeSet::new(),
        intra_layer: BTreeMap::new(),
        leaf_edges: BTreeSet::new(),
    };

    let record_edge =
        |report: &mut GraphReport, src_mod: &[String], target: &[String], via: &str| {
            if src_mod.is_empty() || target.is_empty() || src_mod == target {
                return;
            }
            if src_mod[0] != target[0] {
                if let (Some(sr), Some(tr)) = (layer_rank(&src_mod[0]), layer_rank(&target[0]))
                    && tr > sr
                {
                    report.upward_violations.push(format!(
                        "{} -> {} (via {via})",
                        src_mod.join("::"),
                        target.join("::")
                    ));
                }
                report
                    .top_edges
                    .insert((src_mod[0].clone(), target[0].clone()));
            }
            if layer_rank(&src_mod[0]).is_some()
                && src_mod[0] == target[0]
                && src_mod.len() >= 2
                && target.len() >= 2
                && src_mod[1] != target[1]
            {
                report
                    .intra_layer
                    .entry(src_mod[0].clone())
                    .or_default()
                    .insert((src_mod[1].clone(), target[1].clone()));
            }
            // Only skip parent <-> child edges inside explicitly declared split-impl units.
            let is_parent_to_child = src_mod.len() + 1 == target.len()
                && target.starts_with(src_mod)
                && split_units.contains(src_mod.join("::").as_str());
            let is_child_to_split_root = target.len() + 1 == src_mod.len()
                && src_mod.starts_with(target)
                && split_units.contains(target.join("::").as_str());
            if !is_parent_to_child && !is_child_to_split_root {
                report
                    .leaf_edges
                    .insert((src_mod.join("::"), target.join("::")));
            }
        };

    // Pass 2: emit semantic path, re-export, and cross-file inherent method edges.
    for (src_mod, tokens) in &tokenized {
        if src_mod.is_empty() {
            continue;
        }
        let ExtractedPaths { uses, refs } = extract_paths(tokens);
        for (is_pub, items) in uses {
            for UseItem { segs, .. } in items {
                // Skip `pub use child::...;` facade re-exports from `mod.rs` so a
                // parent facade doesn't add synthetic edges on top of real code.
                if is_pub && !matches!(segs.first().map(String::as_str), Some("crate" | "super")) {
                    continue;
                }
                let Some(abs) = normalize_path(src_mod, &segs, false) else {
                    continue;
                };
                if abs.last().map(String::as_str) == Some("*") {
                    let parent = abs[..abs.len() - 1].to_vec();
                    for tok in tokens {
                        if let Token::Ident(id) = tok
                            && let Some(reexp) = reexports.get(&(parent.clone(), id.clone()))
                            && let Some(target) = resolve_target(reexp.clone())
                        {
                            record_edge(&mut report, src_mod, &target, &format!("glob:{id}"));
                        }
                    }
                } else if let Some(target) = resolve_target(abs) {
                    record_edge(&mut report, src_mod, &target, &segs.join("::"));
                }
            }
        }
        for segs in refs {
            if let Some(abs) = normalize_path(src_mod, &segs, false)
                && let Some(target) = resolve_target(abs)
            {
                record_edge(&mut report, src_mod, &target, &segs.join("::"));
            }
        }
        if let Some(parent_dir) = (src_mod.len() >= 2).then(|| {
            if known_mods
                .iter()
                .any(|m| m.len() > src_mod.len() && m.starts_with(src_mod))
            {
                src_mod.clone()
            } else {
                src_mod[..src_mod.len() - 1].to_vec()
            }
        }) {
            for (ty, body) in extract_inherent_impls(tokens) {
                for w in body.windows(4) {
                    let callee = match w {
                        [
                            Token::Ident(s),
                            Token::Punct('.'),
                            Token::Ident(m),
                            Token::Punct('('),
                        ] if s == "self" => Some(m),
                        [
                            Token::Ident(s),
                            Token::DoubleColon,
                            Token::Ident(m),
                            Token::Punct('('),
                        ] if s == "Self" || s == &ty => Some(m),
                        _ => None,
                    };
                    if let Some(m) = callee
                        && let Some(owner) =
                            inherent_methods.get(&(parent_dir.clone(), ty.clone(), m.clone()))
                    {
                        record_edge(&mut report, src_mod, owner, &format!("method:{ty}::{m}"));
                    }
                }
            }
        }
    }

    report
}

fn assert_acyclic(scope: &str, edges: &BTreeSet<(String, String)>) {
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut indeg: BTreeMap<String, usize> = BTreeMap::new();
    for (u, v) in edges {
        if u == v {
            continue;
        }
        indeg.entry(u.clone()).or_default();
        if adj.entry(u.clone()).or_default().insert(v.clone()) {
            *indeg.entry(v.clone()).or_default() += 1;
        }
    }
    let mut queue: VecDeque<String> = indeg
        .iter()
        .filter(|&(_, &d)| d == 0)
        .map(|(n, _)| n.clone())
        .collect();
    while let Some(u) = queue.pop_front() {
        if let Some(targets) = adj.get(&u) {
            for v in targets {
                let d = indeg.get_mut(v).expect("node tracked");
                *d -= 1;
                if *d == 0 {
                    queue.push_back(v.clone());
                }
            }
        }
    }
    let cycle_nodes: BTreeSet<String> = indeg
        .into_iter()
        .filter_map(|(n, d)| (d > 0).then_some(n))
        .collect();
    if !cycle_nodes.is_empty() {
        let mut details = String::new();
        for u in &cycle_nodes {
            for v in adj.get(u).into_iter().flatten() {
                if cycle_nodes.contains(v) {
                    details.push_str(&format!("  {u} -> {v}\n"));
                }
            }
        }
        panic!("dependency cycle detected in {scope}:\n{details}");
    }
}

fn collect_files(dir: &Path, ext: &str, exclude_dir: Option<&Path>, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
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
    let mut parts: Vec<String> = file
        .strip_prefix(src_root)
        .expect("relative path")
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

#[test]
fn four_layer_module_dag_has_zero_cycles() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut prod_files = Vec::new();
    collect_files(
        &src_root,
        "rs",
        Some(&src_root.join("tests")),
        &mut prod_files,
    );
    assert!(!prod_files.is_empty());

    let modules: BTreeMap<Vec<String>, String> = prod_files
        .iter()
        .map(|f| {
            (
                file_to_module(&src_root, f),
                fs::read_to_string(f).expect("read source"),
            )
        })
        .collect();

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
                modules.contains_key(&vec![layer.to_owned(), (*sub).to_owned()]),
                "missing expected module {layer}::{sub}"
            );
        }
    }

    let report = analyze_modules(&modules);
    assert!(
        report.upward_violations.is_empty(),
        "upward layer dependencies forbidden:\n{}",
        report.upward_violations.join("\n")
    );
    assert_acyclic("top-level modules", &report.top_edges);
    for layer in ["core", "policy", "runtime", "service"] {
        if let Some(edges) = report.intra_layer.get(layer) {
            assert_acyclic(&format!("layer::{layer}"), edges);
        }
    }
    assert_acyclic("all leaf submodules", &report.leaf_edges);

    // Non-vacuity proof: confirm the semantic analyzer genuinely discovers the
    // real `core::state` sibling DAG via both `pub use` re-exports and
    // cross-file `impl AuthorityState` method calls.
    for (from, to) in [
        ("core::state::edits", "core::state::accounting"),
        ("core::state::edits", "core::state::descendants"),
        ("core::state::edits", "core::state::waiters"),
        ("core::state::accounting", "core::state::change"),
        ("core::state::descendants", "core::state::change"),
        ("core::state::waiters", "core::state::change"),
    ] {
        assert!(
            report
                .leaf_edges
                .contains(&(from.to_owned(), to.to_owned())),
            "expected semantic edge `{from} -> {to}` in leaf graph"
        );
    }
}

#[test]
fn test_layer_fixtures_and_core_tests_respect_boundaries() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let tests_auth = src_root.join("tests/authority");

    let check_file = |path: &Path, forbidden: &[&[&str]]| {
        let src =
            fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let ExtractedPaths { uses, refs } = extract_paths(&tokenize(&src));
        let all_paths = uses
            .into_iter()
            .flat_map(|(_, items)| items.into_iter().map(|item| item.segs))
            .chain(refs);
        let mut bad = Vec::new();
        for segs in all_paths {
            let trimmed: Vec<&str> = segs
                .iter()
                .map(String::as_str)
                .skip_while(|&s| s == "crate" || s == "super")
                .collect();
            for pref in forbidden {
                if trimmed.starts_with(pref) {
                    bad.push(segs.join("::"));
                }
            }
        }
        assert!(
            bad.is_empty(),
            "{} violates test-layer boundary: {bad:?}",
            path.display()
        );
    };

    check_file(
        &tests_auth.join("common/txs.rs"),
        &[
            &["core", "store"],
            &["core", "state"],
            &["policy"],
            &["runtime"],
            &["service"],
            &["tests", "common", "store"],
            &["tests", "common", "policy"],
            &["tests", "common", "runtime"],
        ],
    );
    check_file(
        &tests_auth.join("common/store.rs"),
        &[
            &["policy"],
            &["runtime"],
            &["service"],
            &["tests", "common", "policy"],
            &["tests", "common", "runtime"],
        ],
    );
    check_file(
        &tests_auth.join("common/policy.rs"),
        &[&["runtime"], &["service"], &["tests", "common", "runtime"]],
    );

    // Dynamically guard every `#[path = "..."]` test attached inside `src/core/`
    // plus `tests/authority/residency.rs`.
    let mut core_src_files = Vec::new();
    collect_files(&src_root.join("core"), "rs", None, &mut core_src_files);
    let mut core_test_files: BTreeSet<PathBuf> = [tests_auth.join("residency.rs")].into();
    for f in core_src_files {
        let txt = fs::read_to_string(&f).expect("read core file");
        for line in txt.lines() {
            if let Some(rest) = line.trim().strip_prefix("#[path = \"")
                && let Some(rel) = rest.strip_suffix("\"]")
            {
                core_test_files.insert(f.parent().expect("parent").join(rel));
            }
        }
    }
    assert!(
        core_test_files.len() >= 6,
        "expected core-attached test files"
    );
    for test_file in core_test_files {
        check_file(
            &test_file,
            &[
                &["policy"],
                &["runtime"],
                &["service"],
                &["tests", "common", "policy"],
                &["tests", "common", "runtime"],
            ],
        );
    }
}

#[test]
fn layer_purity_safety_lints_and_docs_links() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(
        !src_root.join("authority").exists(),
        "legacy authority/ must not exist"
    );

    let mut prod_files = Vec::new();
    collect_files(
        &src_root,
        "rs",
        Some(&src_root.join("tests")),
        &mut prod_files,
    );
    let (mut expect_count, mut violations) = (0usize, Vec::new());

    for file in &prod_files {
        let src_mod = file_to_module(&src_root, file);
        let tokens = strip_cfg_test(&tokenize(&fs::read_to_string(file).expect("read source")));
        expect_count += tokens
            .windows(4)
            .filter(|w| {
                matches!(
                    w,
                    [Token::Punct('#'), Token::Punct('['), Token::Ident(n), Token::Punct('(')]
                        if n == "expect"
                )
            })
            .count();
        match src_mod.first().map(String::as_str) {
            Some("core") => {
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
                if tokens
                    .windows(2)
                    .any(|w| matches!(w, [Token::Ident(t), Token::DoubleColon] if t == "thread"))
                {
                    violations.push(format!("{}: core references `thread::`", file.display()));
                }
            }
            Some("policy") => {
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
                if tokens.windows(3).any(|w| {
                    matches!(
                        w,
                        [Token::Ident(t), Token::DoubleColon, Token::Ident(s)]
                            if t == "thread" && s == "scope"
                    )
                }) {
                    violations.push(format!(
                        "{}: policy references `thread::scope`",
                        file.display()
                    ));
                }
            }
            _ => {}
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
        assert!(lib_src.contains(lint), "lib.rs must retain `{lint}`");
    }

    let mut md_files = Vec::new();
    collect_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("docs"),
        "md",
        None,
        &mut md_files,
    );
    assert!(!md_files.is_empty());
    let mut broken = Vec::new();
    for file in md_files {
        let base = file.parent().expect("doc dir");
        let text = fs::read_to_string(&file).expect("read doc");
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("](") {
            rest = &rest[pos + 2..];
            if let Some(end) = rest.find(')') {
                let raw = &rest[..end];
                if !raw.contains('\n')
                    && !raw.starts_with("http://")
                    && !raw.starts_with("https://")
                    && !raw.starts_with('#')
                {
                    let target = raw.split('#').next().unwrap_or("");
                    if !target.is_empty() && !base.join(target).exists() {
                        broken.push(format!("{}: broken link `{raw}`", file.display()));
                    }
                }
                rest = &rest[end + 1..];
            }
        }
    }
    assert!(
        broken.is_empty(),
        "broken doc links:\n{}",
        broken.join("\n")
    );
}

#[test]
fn dag_guard_catches_direct_reexport_and_method_cycles() {
    let mk = |items: &[(&[&str], &str)]| -> BTreeMap<Vec<String>, String> {
        items
            .iter()
            .map(|(p, s)| (p.iter().map(|x| (*x).to_owned()).collect(), (*s).to_owned()))
            .collect()
    };

    // 1. Direct reverse cycle (`core::a <-> core::b`) + upward layer edge + cfg(test) isolation.
    let direct = analyze_modules(&mk(&[
        (
            &["core", "a"],
            r##"
            use crate::core::b::B;
            #[cfg(test)] mod t { use crate::service::S; }
            /* nested /* crate::service::S */ */
            const RAW: &str = r#"crate::service::S"#;
            "##,
        ),
        (&["core", "b"], "use crate::core::a::A;"),
        (&["service"], "pub struct S;"),
    ]));
    assert!(
        direct.upward_violations.is_empty(),
        "cfg(test), comments, and raw strings must not trigger upward violations"
    );
    assert!(
        std::panic::catch_unwind(|| assert_acyclic("direct", &direct.intra_layer["core"])).is_err(),
        "must catch direct cycle core::a <-> core::b"
    );

    let upward = analyze_modules(&mk(&[
        (&["core", "bad"], "use crate::runtime::pool::Pool;"),
        (&["runtime", "pool"], "pub struct Pool;"),
    ]));
    assert!(
        !upward.upward_violations.is_empty(),
        "must catch upward layer edge core -> runtime"
    );

    // 2. Parent `pub use` re-export cycle (the exact blind spot that hid the old core/state cycle).
    let reexport_cycle = analyze_modules(&mk(&[
        (
            &["core", "state"],
            "pub(crate) use edits::OwnerEdit; pub(in crate::core) use accounting::UsageTransition;",
        ),
        (
            &["core", "state", "edits"],
            "use super::UsageTransition; pub struct OwnerEdit;",
        ),
        (
            &["core", "state", "accounting"],
            "use super::OwnerEdit; pub struct UsageTransition;",
        ),
    ]));
    assert!(
        std::panic::catch_unwind(|| assert_acyclic("reexport", &reexport_cycle.leaf_edges))
            .is_err(),
        "must catch sibling cycle routed through parent pub use re-exports"
    );

    // 3. Cross-file inherent `impl` method call cycle (`edits` calls `self.plan_edits()` in
    //    `accounting`, while `accounting` imports `super::OwnerEdit` re-exported from `edits`).
    let method_cycle = analyze_modules(&mk(&[
        (
            &["core", "state"],
            "pub struct AuthorityState; pub(crate) use edits::OwnerEdit;",
        ),
        (
            &["core", "state", "edits"],
            "use super::AuthorityState; pub struct OwnerEdit;
             impl AuthorityState { fn apply(&mut self) { self.plan_edits(); } }",
        ),
        (
            &["core", "state", "accounting"],
            "use super::{AuthorityState, OwnerEdit};
             impl AuthorityState { fn plan_edits(&mut self) -> OwnerEdit { OwnerEdit } }",
        ),
    ]));
    assert!(
        std::panic::catch_unwind(|| assert_acyclic("method", &method_cycle.leaf_edges)).is_err(),
        "must catch cross-file inherent impl method cycle"
    );
}
