//! Automated static architecture guard enforcing:
//! 1. Strict 4-layer downward DAG (`service -> runtime -> policy -> core`)
//! 2. Zero cycles at layer and architectural-unit granularities (contracting
//!    each cohesive unit while retaining all outbound edges, resolving `pub use`
//!    re-exports) plus explicit internal DAG checks for `core::state` (including
//!    cross-file inherent `impl AuthorityState` method calls)
//! 3. Recursive 4-layer test & fixture boundary closure (`common/{txs,store,
//!    policy,runtime}` and all `#[path]`-attached tests including nested and
//!    `feature = "internal"` fixtures)
//! 4. Layer purity, safety lints (`#[expect(...)] <= 13`, 7 deny lints), and doc links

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

struct UseItem {
    segs: Vec<String>,
    alias: Option<String>,
}

struct ExtractedPaths {
    uses: Vec<(bool, Vec<UseItem>)>,
    refs: Vec<Vec<String>>,
}

struct GraphReport {
    upward_violations: Vec<String>,
    top_edges: BTreeSet<(String, String)>,
    intra_layer: BTreeMap<String, BTreeSet<(String, String)>>,
    state_edges: BTreeSet<(String, String)>,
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

/// Strip `#[cfg(test)]` items while keeping `#[cfg(feature = "internal")]`.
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
                    [Token::Ident(cfg), Token::Punct('('), Token::Ident(t), Token::Punct(')')]
                        if cfg == "cfg" && t == "test"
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

fn parse_use_tree(tokens: &[Token], mut i: usize, prefix: &[String]) -> (Vec<UseItem>, usize) {
    let (mut items, n) = (Vec::new(), tokens.len());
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

fn extract_paths(tokens: &[Token]) -> ExtractedPaths {
    let (mut uses, mut refs, mut i, n) = (Vec::new(), Vec::new(), 0usize, tokens.len());
    while i < n {
        if matches!(&tokens[i], Token::Ident(s) if s == "pub") {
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

fn extract_inherent_impls<'a>(tokens: &'a [Token], target_type: &str) -> Vec<&'a [Token]> {
    let (mut bodies, mut i, n) = (Vec::new(), 0usize, tokens.len());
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
                        head_idents.push(s.as_str());
                        j += 1;
                    }
                    _ => j += 1,
                }
            }
            if !is_trait_impl && tokens.get(j) == Some(&Token::Punct('{')) {
                let end = skip_balanced(tokens, j, '{', '}');
                if head_idents.last().copied() == Some(target_type) {
                    bodies.push(&tokens[j + 1..end.saturating_sub(1)]);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    bodies
}

/// Analyze production modules across three honest granularities:
/// 1. 4-layer downward hierarchy (`service -> runtime -> policy -> core`)
/// 2. Architectural-unit contraction (every file inside a unit contributes all
///    outbound edges to other units, resolving `pub use` re-exports)
/// 3. Explicit internal layering of `core::state::{change,accounting,descendants,
///    waiters,edits}` (resolving both parent `pub use` and `impl AuthorityState`
///    cross-file method calls)
fn analyze_modules(modules: &BTreeMap<Vec<String>, String>) -> GraphReport {
    let mut known_mods: BTreeSet<Vec<String>> = modules.keys().cloned().collect();
    for m in modules.keys() {
        for len in 1..m.len() {
            known_mods.insert(m[..len].to_vec());
        }
    }
    let tokenized: BTreeMap<Vec<String>, Vec<Token>> = modules
        .iter()
        .map(|(m, src)| (m.clone(), strip_cfg_test(&tokenize(src))))
        .collect();

    let mut reexports: BTreeMap<(Vec<String>, String), Vec<String>> = BTreeMap::new();
    let mut state_methods: BTreeMap<String, String> = BTreeMap::new();

    for (src_mod, tokens) in &tokenized {
        for (is_pub, items) in extract_paths(tokens).uses {
            if !is_pub {
                continue;
            }
            for UseItem { segs, alias } in items {
                let Some(abs) = normalize_path(src_mod, &segs, true) else {
                    continue;
                };
                if abs.last().map(String::as_str) != Some("*")
                    && let Some(exported) = alias.or_else(|| abs.last().cloned())
                {
                    reexports.insert((src_mod.clone(), exported), abs);
                }
            }
        }
        if src_mod.len() == 3 && src_mod[0] == "core" && src_mod[1] == "state" {
            for body in extract_inherent_impls(tokens, "AuthorityState") {
                let mut depth = 0usize;
                for (k, tok) in body.iter().enumerate() {
                    match tok {
                        Token::Punct('{') => depth += 1,
                        Token::Punct('}') => depth = depth.saturating_sub(1),
                        Token::Ident(s) if depth == 0 && s == "fn" => {
                            if let Some(Token::Ident(name)) = body.get(k + 1) {
                                state_methods
                                    .entry(name.clone())
                                    .or_insert_with(|| src_mod[2].clone());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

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
        (1..=abs.len())
            .rev()
            .map(|len| abs[..len].to_vec())
            .find(|cand| known_mods.contains(cand))
    };

    let mut report = GraphReport {
        upward_violations: Vec::new(),
        top_edges: BTreeSet::new(),
        intra_layer: BTreeMap::new(),
        state_edges: BTreeSet::new(),
    };

    let record_edge =
        |report: &mut GraphReport, src_mod: &[String], target: &[String], via: &str| {
            if src_mod.is_empty() || target.is_empty() || src_mod == target {
                return;
            }
            // Tier 1 & 2: Top-level / cross-layer edges (unit-contracted).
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
            // Tier 2: Intra-layer architectural-unit edges (every file in unit U
            // projects its outbound dependencies onto U -> V for V != U).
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
            // Tier 3: Explicit `core::state` sibling submodule DAG.
            if src_mod.len() == 3
                && target.len() == 3
                && src_mod[..2] == ["core", "state"]
                && target[..2] == ["core", "state"]
                && src_mod[2] != target[2]
            {
                report
                    .state_edges
                    .insert((src_mod[2].clone(), target[2].clone()));
            }
        };

    for (src_mod, tokens) in &tokenized {
        if src_mod.is_empty() {
            continue;
        }
        let ExtractedPaths { uses, refs } = extract_paths(tokens);
        for (_, items) in uses {
            for UseItem { segs, .. } in items {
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
        if src_mod.len() == 3 && src_mod[0] == "core" && src_mod[1] == "state" {
            for body in extract_inherent_impls(tokens, "AuthorityState") {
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
                        ] if s == "Self" || s == "AuthorityState" => Some(m),
                        _ => None,
                    };
                    if let Some(m) = callee
                        && let Some(owner) = state_methods.get(m)
                        && owner != &src_mod[2]
                    {
                        report
                            .state_edges
                            .insert((src_mod[2].clone(), owner.clone()));
                    }
                }
            }
        }
    }

    report
}

fn assert_acyclic(scope: &str, edges: &BTreeSet<(String, String)>) {
    let (mut adj, mut indeg): (BTreeMap<String, BTreeSet<String>>, BTreeMap<String, usize>) =
        Default::default();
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
        for v in adj.get(&u).into_iter().flatten() {
            let d = indeg.get_mut(v).expect("tracked node");
            *d -= 1;
            if *d == 0 {
                queue.push_back(v.clone());
            }
        }
    }
    let cycle: BTreeSet<String> = indeg
        .into_iter()
        .filter_map(|(n, d)| (d > 0).then_some(n))
        .collect();
    if !cycle.is_empty() {
        let mut details = String::new();
        for u in &cycle {
            for v in adj.get(u).into_iter().flatten() {
                if cycle.contains(v) {
                    details.push_str(&format!("  {u} -> {v}\n"));
                }
            }
        }
        panic!("dependency cycle detected in {scope}:\n{details}");
    }
}

fn check_test_source(max_rank: u8, forbid_store_state: bool, src: &str) -> Vec<String> {
    let ExtractedPaths { uses, refs } = extract_paths(&tokenize(src));
    let all_paths = uses
        .into_iter()
        .flat_map(|(_, items)| items.into_iter().map(|item| item.segs))
        .chain(refs);
    let common_rank = |name: &str| match name {
        "txs" => Some(0u8),
        "store" => Some(1),
        "policy" => Some(2),
        "runtime" => Some(3),
        "service" => Some(4),
        _ => None,
    };
    let mut violations = Vec::new();
    for segs in all_paths {
        let trimmed: Vec<&str> = segs
            .iter()
            .map(String::as_str)
            .skip_while(|&s| s == "crate" || s == "super")
            .collect();
        if let Some(first) = trimmed.first().copied() {
            if let Some(r) = layer_rank(first)
                && r > max_rank
            {
                violations.push(segs.join("::"));
            }
            if forbid_store_state && matches!(trimmed.as_slice(), ["core", "store" | "state", ..]) {
                violations.push(segs.join("::"));
            }
            if let Some(pos) = trimmed.iter().position(|&s| s == "common") {
                match trimmed.get(pos + 1).copied() {
                    Some("*") if max_rank < 4 => violations.push(segs.join("::")),
                    Some(sub)
                        if common_rank(sub).is_some_and(|r| {
                            r > max_rank || (forbid_store_state && sub == "store")
                        }) =>
                    {
                        violations.push(segs.join("::"));
                    }
                    _ => {}
                }
            }
        }
    }
    violations
}

fn discover_attached_tests_recursive(roots: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut discovered = BTreeSet::new();
    let mut stack: Vec<PathBuf> = roots.to_vec();
    while let Some(file) = stack.pop() {
        let Ok(txt) = fs::read_to_string(&file) else {
            continue;
        };
        for line in txt.lines() {
            if let Some(rest) = line.trim().strip_prefix("#[path = \"")
                && let Some(rel) = rest.strip_suffix("\"]")
                && let Ok(canon) = file.parent().expect("parent").join(rel).canonicalize()
                && discovered.insert(canon.clone())
            {
                stack.push(canon);
            }
        }
    }
    discovered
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
fn four_layer_unit_dag_and_state_submodules_have_zero_cycles() {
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
                "missing expected unit {layer}::{sub}"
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
            assert_acyclic(&format!("layer::{layer} units"), edges);
        }
    }
    assert_acyclic("core::state sibling DAG", &report.state_edges);

    // Non-vacuity proof: semantic analyzer genuinely discovers `core::state`
    // sibling edges via both `pub use` re-exports and `impl AuthorityState` calls.
    for (from, to) in [
        ("edits", "accounting"),
        ("edits", "descendants"),
        ("edits", "waiters"),
        ("accounting", "change"),
        ("descendants", "change"),
        ("waiters", "change"),
    ] {
        assert!(
            report
                .state_edges
                .contains(&(from.to_owned(), to.to_owned())),
            "expected semantic edge `core::state::{from} -> {to}`"
        );
    }
}

#[test]
fn all_four_layers_tests_and_common_fixtures_respect_downward_boundaries() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let common_dir = src_root.join("tests/authority/common");

    for (file, max_rank, forbid_store_state) in [
        (common_dir.join("txs.rs"), 1u8, true),
        (common_dir.join("store.rs"), 1, false),
        (common_dir.join("policy.rs"), 2, false),
        (common_dir.join("runtime.rs"), 3, false),
    ] {
        let src = fs::read_to_string(&file).expect("read fixture/test");
        let bad = check_test_source(max_rank, forbid_store_state, &src);
        assert!(
            bad.is_empty(),
            "{} violates layer boundary: {bad:?}",
            file.display()
        );
    }

    // Check every plain `mod <name>;` registered in `tests/authority/mod.rs` so
    // non-`#[path]` test modules can never slip past layer boundary checks.
    let mod_rs = fs::read_to_string(src_root.join("tests/authority/mod.rs"))
        .expect("read tests/authority/mod.rs");
    let plain_mod_ranks: BTreeMap<&str, u8> = BTreeMap::from([
        ("oracle", 1),
        ("residency", 1),
        ("contracts", 2),
        ("entry_metrics", 2),
        ("membership", 2),
        ("membership_aggregates", 2),
        ("waiting", 2),
        ("ingress_contracts", 3),
    ]);
    let mut seen_plain_mods = BTreeSet::new();
    for line in mod_rs.lines() {
        let trimmed = line.trim();
        let mod_name = trimmed
            .strip_prefix("pub(crate) mod ")
            .or_else(|| trimmed.strip_prefix("mod "))
            .and_then(|rest| rest.strip_suffix(';'));
        let Some(name) = mod_name else { continue };
        if matches!(name, "architecture_dag" | "common") {
            continue;
        }
        let rank = *plain_mod_ranks.get(name).unwrap_or_else(|| {
            panic!("unclassified plain mod `{name}` in tests/authority/mod.rs; assign its max layer rank")
        });
        seen_plain_mods.insert(name);
        let file = src_root.join(format!("tests/authority/{name}.rs"));
        let src = fs::read_to_string(&file).expect("read plain mod test");
        let bad = check_test_source(rank, false, &src);
        assert!(
            bad.is_empty(),
            "plain-mod test {} (rank {rank}) violates layer boundary: {bad:?}",
            file.display()
        );
    }
    assert_eq!(
        seen_plain_mods.len(),
        plain_mod_ranks.len(),
        "plain_mod_ranks out of sync with tests/authority/mod.rs"
    );

    // Recursively discover every `#[path = "..."]` test & `internal` fixture
    // attached under `core`, `policy`, and `runtime` (including nested modules).
    for (layer, rank, min_expected) in
        [("core", 1u8, 6usize), ("policy", 2, 11), ("runtime", 3, 17)]
    {
        let mut prod_files = Vec::new();
        collect_files(&src_root.join(layer), "rs", None, &mut prod_files);
        let attached = discover_attached_tests_recursive(&prod_files);
        assert!(
            attached.len() >= min_expected,
            "expected >= {min_expected} recursive test attachments under {layer}, found {}",
            attached.len()
        );
        for test_file in attached {
            let src = fs::read_to_string(&test_file).expect("read attached test");
            let bad = check_test_source(rank, false, &src);
            assert!(
                bad.is_empty(),
                "{layer}-attached test {} violates layer boundary: {bad:?}",
                test_file.display()
            );
        }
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
        let (forbidden_idents, forbidden_pair): (&[&str], Option<(&str, &str)>) =
            match src_mod.first().map(String::as_str) {
                Some("core") => (
                    &["block_offload", "ComputePool", "Endpoints", "Publisher"],
                    Some(("thread", "")),
                ),
                Some("policy") => (
                    &[
                        "block_offload",
                        "ComputePool",
                        "Endpoints",
                        "Publisher",
                        "Pool",
                    ],
                    Some(("thread", "scope")),
                ),
                _ => continue,
            };
        for tok in &tokens {
            if let Token::Ident(id) = tok
                && forbidden_idents.contains(&id.as_str())
            {
                violations.push(format!(
                    "{}: {} references `{id}`",
                    file.display(),
                    src_mod[0]
                ));
            }
        }
        if let Some((a, b)) = forbidden_pair {
            let hit = if b.is_empty() {
                tokens
                    .windows(2)
                    .any(|w| matches!(w, [Token::Ident(t), Token::DoubleColon] if t == a))
            } else {
                tokens.windows(3).any(|w| {
                    matches!(w, [Token::Ident(t), Token::DoubleColon, Token::Ident(s)] if t == a && s == b)
                })
            };
            if hit {
                violations.push(format!(
                    "{}: {} references `{a}::{b}`",
                    file.display(),
                    src_mod[0]
                ));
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
fn dag_guard_catches_unit_reexport_method_and_test_layer_violations() {
    let mk = |items: &[(&[&str], &str)]| -> BTreeMap<Vec<String>, String> {
        items
            .iter()
            .map(|(p, s)| (p.iter().map(|x| (*x).to_owned()).collect(), (*s).to_owned()))
            .collect()
    };

    // 1. Direct reverse cycle between architectural units + cfg(test)/comment/string isolation.
    let direct = analyze_modules(&mk(&[
        (&["core", "a"], "mod sub; pub struct A;"),
        (
            &["core", "a", "sub"],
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
    assert!(direct.upward_violations.is_empty());
    assert!(
        std::panic::catch_unwind(|| assert_acyclic("unit", &direct.intra_layer["core"])).is_err(),
        "unit contraction must retain outbound edges from nested files and catch core::a <-> core::b"
    );

    // 2. Upward production layer edge (`core -> runtime`).
    let upward = analyze_modules(&mk(&[
        (&["core", "bad"], "use crate::runtime::pool::Pool;"),
        (&["runtime", "pool"], "pub struct Pool;"),
    ]));
    assert!(
        !upward.upward_violations.is_empty(),
        "must catch core -> runtime"
    );

    // 3. Cross-unit cycle hidden behind parent `pub use` re-exports.
    let reexport_unit = analyze_modules(&mk(&[
        (&["core"], "pub(crate) use a::A; pub(crate) use b::B;"),
        (&["core", "a"], "use super::B; pub struct A;"),
        (&["core", "b"], "use super::A; pub struct B;"),
    ]));
    assert!(
        std::panic::catch_unwind(|| assert_acyclic(
            "reexport_unit",
            &reexport_unit.intra_layer["core"]
        ))
        .is_err(),
        "must catch cross-unit cycle routed through parent pub use"
    );

    // 4. `core::state` sibling cycle via cross-file inherent `impl AuthorityState` method + re-export.
    let state_cycle = analyze_modules(&mk(&[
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
        std::panic::catch_unwind(|| assert_acyclic("state", &state_cycle.state_edges)).is_err(),
        "must catch core::state method + re-export cycle"
    );

    // 5. Policy -> Runtime test-layer violation (direct import, common::runtime, or wildcard common::*).
    assert!(
        !check_test_source(2, false, "use crate::runtime::jobs::resolve;").is_empty(),
        "must reject Policy test importing crate::runtime"
    );
    assert!(
        !check_test_source(2, false, "use crate::tests::common::runtime::start_bg;").is_empty(),
        "must reject Policy test importing common::runtime"
    );
    assert!(
        !check_test_source(2, false, "use crate::tests::common::*;").is_empty(),
        "must reject Policy test using wildcard common::*"
    );

    // 6. Runtime -> Service test-layer violation (direct import or common::service).
    assert!(
        !check_test_source(3, false, "use crate::service::TxPoolController;").is_empty(),
        "must reject Runtime test importing crate::service"
    );
    assert!(
        !check_test_source(
            3,
            false,
            "use crate::tests::common::service::ServiceHarness;"
        )
        .is_empty(),
        "must reject Runtime test importing common::service"
    );

    // 7. Plain-mod regression counterexamples (entry_metrics rank 2, ingress_contracts rank 3).
    assert!(
        !check_test_source(2, false, "use crate::service::ChainReorgArgs;").is_empty(),
        "must reject entry_metrics (rank 2) importing crate::service::ChainReorgArgs"
    );
    assert!(
        !check_test_source(3, false, "use crate::service::TxVerificationResult;").is_empty(),
        "must reject ingress_contracts (rank 3) importing crate::service::TxVerificationResult"
    );
}
