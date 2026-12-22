//! Enforces the layer table in `docs/architecture.md`: a module may use modules in its own layer
//! or below, never above, unless the edge is listed in [`ALLOWED_UPWARD`] with its reason.
//!
//! The test reads every file under `src/` (except `main.rs` and test-only modules), resolves
//! each `crate::`, `super::`, `self::` and child-module path, including `use` trees, to the
//! module that owns it, and maps both ends to the most specific module named in the table.
//! It fails on an upward edge that is not allowed, on an allowed edge that no longer exists,
//! on a module the table does not place, and on a table entry with no source file.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Upward edges that remain on purpose: `(from, to, reason)`, named like the table entries.
const ALLOWED_UPWARD: &[(&str, &str, &str)] = &[
    (
        "planning",
        "taskwarrior",
        "planning checks operations against Taskwarrior's types and rules (`TwTask`, UUID and \
         project validation in taskwarrior::validation) and returns `TaskwarriorError`; moving \
         them down needs those types and a core error type in a lower layer",
    ),
    (
        "text",
        "taskwarrior",
        "keyword ranking and search read `TwTask` fields; it goes away when `TwTask` moves to \
         domain",
    ),
];

/// Groups of modules that depend on each other in a circle, which remain on purpose: the
/// modules of each group (sorted) and the reason. Any other circle fails the test.
const ALLOWED_CYCLES: &[(&[&str], &str)] = &[
    (
        &["history", "planning", "taskwarrior"],
        "`TaskwarriorError` (taskwarrior/error.rs) carries history's `UndoBatch` and \
         `UndoBatchReport` for partial batches and incomplete undos, while history records \
         through taskwarrior and planning, and planning uses taskwarrior (see ALLOWED_UPWARD); \
         splitting the error would change what callers match on",
    ),
    (
        &[
            "application",
            "doctor",
            "meeting",
            "perf::presentation",
            "settings",
            "ui",
        ],
        "ui/views.rs renders meeting and doctor data (ui -> meeting, ui -> doctor; package 2f \
         moves those renderers next to their owners, ARCH-4); application locks meeting sessions \
         when it commits or drops a meeting's items; doctor quotes paths with settings::shell_arg",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Layer(usize);

/// One row of the table: its position (lower rows depend on nothing above them) and the module
/// paths it names, e.g. `perf::presentation`; the crate root is `""`.
struct Table {
    layer_of: BTreeMap<String, Layer>,
    names: Vec<String>,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `../src/perf/presentation.rs` -> `perf::presentation`; `../src/ui/mod.rs` -> `ui`;
/// `../src/lib.rs` -> `""`; `../src/main.rs` -> `None` (the binary, not a library module).
fn module_of_file(relative: &str) -> Option<String> {
    let path = relative.strip_suffix(".rs")?;
    let path = path.strip_suffix("/mod").unwrap_or(path);
    match path {
        "lib" => Some(String::new()),
        "main" => None,
        _ => Some(path.replace('/', "::")),
    }
}

fn read_table() -> Table {
    let doc = fs::read_to_string(repo_root().join("docs/architecture.md")).unwrap();
    let mut rows = doc
        .lines()
        .skip_while(|line| !line.starts_with("| Layer | Modules |"))
        .skip(2)
        .take_while(|line| line.starts_with('|'));
    let mut layer_of = BTreeMap::new();
    let mut names = Vec::new();
    for (index, row) in rows.by_ref().enumerate() {
        let modules = row.split('|').nth(2).expect("a Modules column");
        for link in modules.split("](../src/").skip(1) {
            let file = &link[..link.find(')').expect("a closed link")];
            let Some(module) = module_of_file(file) else {
                continue;
            };
            assert!(
                layer_of.insert(module.clone(), Layer(index)).is_none(),
                "`{module}` appears twice in the layer table"
            );
            names.push(module);
        }
    }
    assert!(layer_of.len() > 10, "the layer table was not found");
    Table { layer_of, names }
}

impl Table {
    /// The most specific table entry that contains `module`.
    fn entry_for(&self, module: &str) -> Option<&str> {
        let mut candidate = module;
        loop {
            if let Some((name, _)) = self.layer_of.get_key_value(candidate) {
                return Some(name);
            }
            if candidate.is_empty() {
                return None;
            }
            candidate = candidate.rsplit_once("::").map_or("", |(parent, _)| parent);
        }
    }
}

// ---- Tokens -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    PathSep,
    Punct(char),
}

/// Identifiers, `::` and punctuation with their line numbers; comments, strings, character
/// literals and lifetimes are dropped.
fn tokenize(src: &str) -> Vec<(Tok, usize)> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut line = 1;
    let mut i = 0;
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if c == '"' || ((c == 'r' || c == 'b') && raw_or_byte_string_at(&chars, i)) {
            // Skip the prefix (`b`, `r`, `br`) and count the `#`s of a raw string.
            let mut raw = false;
            while chars[i] != '"' && chars[i] != '#' {
                raw |= chars[i] == 'r';
                i += 1;
            }
            let mut hashes = 0;
            while chars[i] == '#' {
                hashes += 1;
                i += 1;
            }
            i += 1; // opening quote
            loop {
                let c = chars[i];
                if c == '\n' {
                    line += 1;
                }
                if c == '\\' && !raw {
                    if chars[i + 1] == '\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                i += 1;
                if c == '"' && chars[i..].iter().take(hashes).all(|&h| h == '#') {
                    i += hashes;
                    break;
                }
            }
        } else if c == '\'' {
            if next == Some('\\') {
                i += 2;
                while chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                // A lifetime or label: drop the quote, keep the name out of the way.
                i += 1;
                while i < chars.len() && is_ident(chars[i]) {
                    i += 1;
                }
            }
        } else if is_ident(c) {
            let start = i;
            while i < chars.len() && is_ident(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let word = word.strip_prefix("r#").map(str::to_string).unwrap_or(word);
            out.push((Tok::Ident(word), line));
        } else if c == ':' && next == Some(':') {
            out.push((Tok::PathSep, line));
            i += 2;
        } else {
            out.push((Tok::Punct(c), line));
            i += 1;
        }
    }
    out
}

/// Whether a `b"`, `r"`, `r#"`, `br"` or `br#"` literal starts at `i` (and not an identifier
/// that merely ends in `b` or `r`).
fn raw_or_byte_string_at(chars: &[char], i: usize) -> bool {
    if i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_') {
        return false;
    }
    let mut j = i;
    if chars[j] == 'b' {
        j += 1;
    }
    if chars.get(j) == Some(&'r') {
        j += 1;
        while chars.get(j) == Some(&'#') {
            j += 1;
        }
    }
    j > i && chars.get(j) == Some(&'"')
}

// ---- References ---------------------------------------------------------------------------

/// A path used in a module: where, and the module path it names (`crate`-relative).
struct Reference {
    from: String,
    line: usize,
    path: Vec<String>,
}

fn ident(tokens: &[(Tok, usize)], i: usize) -> Option<&str> {
    match tokens.get(i) {
        Some((Tok::Ident(word), _)) => Some(word),
        _ => None,
    }
}

fn punct(tokens: &[(Tok, usize)], i: usize, c: char) -> bool {
    matches!(tokens.get(i), Some((Tok::Punct(p), _)) if *p == c)
}

fn path_sep(tokens: &[(Tok, usize)], i: usize) -> bool {
    matches!(tokens.get(i), Some((Tok::PathSep, _)))
}

/// Whether the attribute starting at `i` (`#`) is `#[cfg(...)]` that is only true in tests.
/// Returns the index after the attribute.
fn attribute(tokens: &[(Tok, usize)], i: usize) -> (usize, bool) {
    let mut j = i + 1;
    if punct(tokens, j, '!') {
        j += 1;
    }
    let mut depth = 0;
    let start = j;
    loop {
        match &tokens[j].0 {
            Tok::Punct('[') => depth += 1,
            Tok::Punct(']') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    let words: Vec<&str> = (start..j).filter_map(|k| ident(tokens, k)).collect();
    let test_only =
        words.first() == Some(&"cfg") && words.contains(&"test") && !words.contains(&"not");
    (j + 1, test_only)
}

/// The index after the item starting at `i`: its closing `;`, the end of its first block, or,
/// for a field, argument or statement inside a block, the `,` or `}` that ends it.
fn skip_item(tokens: &[(Tok, usize)], mut i: usize) -> usize {
    let mut depth = 0i32;
    let mut angle = 0i32;
    while i < tokens.len() {
        let after_arrow = i > 0 && matches!(tokens[i - 1].0, Tok::Punct('-' | '='));
        match tokens[i].0 {
            Tok::Punct('(' | '[' | '{') => depth += 1,
            Tok::Punct(')' | ']' | '}') if depth == 0 => return i,
            Tok::Punct(')' | ']') => depth -= 1,
            Tok::Punct('}') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            Tok::Punct('<') if depth == 0 => angle += 1,
            Tok::Punct('>') if depth == 0 && !after_arrow => angle -= 1,
            Tok::Punct(';') if depth == 0 => return i + 1,
            Tok::Punct(',') if depth == 0 && angle == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    i
}

/// Expand a `use` tree starting at `i` into full paths; returns the index after it.
fn use_tree(
    tokens: &[(Tok, usize)],
    mut i: usize,
    prefix: &[String],
    out: &mut Vec<Vec<String>>,
) -> usize {
    let mut path = prefix.to_vec();
    if path_sep(tokens, i) {
        i += 1;
    }
    loop {
        if punct(tokens, i, '{') {
            i += 1;
            while !punct(tokens, i, '}') {
                i = use_tree(tokens, i, &path, out);
                if punct(tokens, i, ',') {
                    i += 1;
                }
            }
            return i + 1;
        }
        if punct(tokens, i, '*') {
            out.push(path);
            return i + 1;
        }
        let Some(word) = ident(tokens, i) else {
            out.push(path);
            return i;
        };
        path.push(word.to_string());
        i += 1;
        if path_sep(tokens, i) {
            i += 1;
            continue;
        }
        if ident(tokens, i) == Some("as") {
            i += 2;
        }
        if !(path.len() == prefix.len() + 1 && path.last().is_some_and(|w| w == "self")) {
            out.push(path);
        } else {
            out.push(prefix.to_vec());
        }
        return i;
    }
}

/// Resolve a path written in `module` to a `crate`-relative path, or `None` for another crate.
fn resolve(
    module: &str,
    path: &[String],
    children: &BTreeMap<String, BTreeSet<String>>,
) -> Option<Vec<String>> {
    let mut base: Vec<String> = if module.is_empty() {
        Vec::new()
    } else {
        module.split("::").map(str::to_string).collect()
    };
    let mut rest = path;
    match rest.first().map(String::as_str) {
        Some("crate") => {
            base.clear();
            rest = &rest[1..];
        }
        Some("self") => rest = &rest[1..],
        Some("super") => {
            while rest.first().is_some_and(|w| w == "super") {
                base.pop();
                rest = &rest[1..];
            }
        }
        Some(first) => {
            if !children.get(module).is_some_and(|c| c.contains(first)) {
                return None;
            }
        }
        None => return None,
    }
    base.extend(rest.iter().cloned());
    Some(base)
}

/// Every path a file uses outside test-only code.
fn references(
    file_module: &str,
    src: &str,
    children: &BTreeMap<String, BTreeSet<String>>,
    test_modules: &mut BTreeSet<String>,
) -> Vec<Reference> {
    let tokens = tokenize(src);
    let mut refs = Vec::new();
    // Inline modules: (module path, brace depth at which it closes).
    let mut stack: Vec<(String, i32)> = vec![(file_module.to_string(), -1)];
    let mut depth = 0i32;
    let mut i = 0;
    while i < tokens.len() {
        let module = stack.last().unwrap().0.clone();
        let line = tokens[i].1;
        match &tokens[i].0 {
            Tok::Punct('#') => {
                let (after, test_only) = attribute(&tokens, i);
                i = after;
                if test_only {
                    while punct(&tokens, i, '#') {
                        i = attribute(&tokens, i).0;
                    }
                    let mut j = i;
                    while ident(&tokens, j).is_some_and(|w| w == "pub" || w == "crate")
                        || punct(&tokens, j, '(')
                        || punct(&tokens, j, ')')
                        || ident(&tokens, j).is_some_and(|w| w == "super" || w == "in")
                    {
                        j += 1;
                    }
                    if ident(&tokens, j) == Some("mod") && punct(&tokens, j + 2, ';') {
                        let name = ident(&tokens, j + 1).unwrap();
                        test_modules.insert(join(&module, name));
                    }
                    i = skip_item(&tokens, i);
                }
                continue;
            }
            Tok::Punct('{') => depth += 1,
            Tok::Punct('}') => {
                depth -= 1;
                if stack.last().unwrap().1 == depth {
                    stack.pop();
                }
            }
            Tok::Ident(word) if word == "mod" => {
                if let Some(name) = ident(&tokens, i + 1)
                    && punct(&tokens, i + 2, '{')
                {
                    stack.push((join(&module, name), depth));
                    depth += 1;
                    i += 3;
                    continue;
                }
            }
            Tok::Ident(word) if word == "use" => {
                let mut paths = Vec::new();
                i = use_tree(&tokens, i + 1, &[], &mut paths);
                for path in paths {
                    if let Some(path) = resolve(&module, &path, children) {
                        refs.push(Reference {
                            from: module.clone(),
                            line,
                            path,
                        });
                    }
                }
                continue;
            }
            Tok::Ident(word) if path_sep(&tokens, i + 1) && !path_sep_before(&tokens, i) => {
                let mut path = vec![word.clone()];
                let mut j = i + 1;
                while path_sep(&tokens, j)
                    && let Some(next) = ident(&tokens, j + 1)
                {
                    path.push(next.to_string());
                    j += 2;
                }
                if let Some(path) = resolve(&module, &path, children) {
                    refs.push(Reference {
                        from: module.clone(),
                        line,
                        path,
                    });
                }
                i = j;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    refs
}

fn path_sep_before(tokens: &[(Tok, usize)], i: usize) -> bool {
    i > 0 && path_sep(tokens, i - 1)
}

fn join(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_string()
    } else {
        format!("{module}::{name}")
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Module path -> (file shown in messages, source text).
type ModuleFiles = BTreeMap<String, (String, String)>;
/// Module path -> names of its child modules.
type Children = BTreeMap<String, BTreeSet<String>>;

/// The library's module files, keyed by module path, and the child modules of each module.
fn modules() -> (ModuleFiles, Children) {
    let src = repo_root().join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut modules = BTreeMap::new();
    let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in files {
        let relative = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let Some(module) = module_of_file(&relative) else {
            continue;
        };
        if let Some((parent, name)) = module.rsplit_once("::") {
            children
                .entry(parent.to_string())
                .or_default()
                .insert(name.to_string());
        } else if !module.is_empty() {
            children
                .entry(String::new())
                .or_default()
                .insert(module.clone());
        }
        let text = fs::read_to_string(&file).unwrap();
        modules.insert(module, (format!("src/{relative}"), text));
    }
    (modules, children)
}

/// The edges between table entries, each with the first place it is used.
fn edges(table: &Table) -> BTreeMap<(String, String), String> {
    let (modules, children) = modules();
    let mut test_modules = BTreeSet::new();
    let mut found = Vec::new();
    for (module, (file, text)) in &modules {
        for reference in references(module, text, &children, &mut test_modules) {
            found.push((file.clone(), reference));
        }
    }
    let is_test = |module: &str| {
        test_modules
            .iter()
            .any(|t| module == t || module.starts_with(&format!("{t}::")))
    };
    let mut edges = BTreeMap::new();
    for (module, (file, _)) in &modules {
        if is_test(module) {
            continue;
        }
        assert!(
            table.entry_for(module).is_some_and(|e| !e.is_empty()) || module.is_empty(),
            "{file}: module `{module}` is not placed in the layer table of docs/architecture.md"
        );
    }
    for (file, reference) in found {
        if is_test(&reference.from) {
            continue;
        }
        // The module a path names: its longest prefix that is a module file.
        let mut target = reference.path.as_slice();
        while !target.is_empty() && !modules.contains_key(&target.join("::")) {
            target = &target[..target.len() - 1];
        }
        let (Some(from), Some(to)) = (
            table.entry_for(&reference.from),
            table.entry_for(&target.join("::")),
        ) else {
            continue;
        };
        if from != to {
            edges
                .entry((from.to_string(), to.to_string()))
                .or_insert_with(|| format!("{file}:{}", reference.line));
        }
    }
    edges
}

#[test]
fn dependencies_follow_the_layer_table() {
    let table = read_table();
    for name in &table.names {
        let file = if name.is_empty() {
            "src/lib.rs".to_string()
        } else {
            format!("src/{}", name.replace("::", "/"))
        };
        assert!(
            repo_root().join(format!("{file}.rs")).is_file()
                || repo_root().join(&file).join("mod.rs").is_file()
                || name.is_empty(),
            "the layer table names `{name}`, which has no source file"
        );
    }
    let edges = edges(&table);
    let allowed: BTreeSet<(&str, &str)> = ALLOWED_UPWARD.iter().map(|(f, t, _)| (*f, *t)).collect();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for ((from, to), at) in &edges {
        if table.layer_of[to] > table.layer_of[from] {
            if allowed.contains(&(from.as_str(), to.as_str())) {
                seen.insert((from.as_str(), to.as_str()));
            } else {
                problems.push(format!(
                    "`{from}` uses `{to}`, a higher layer ({at}); move the code down, or list the \
                     edge in ALLOWED_UPWARD with its reason"
                ));
            }
        }
    }
    for (from, to, _) in ALLOWED_UPWARD {
        if !seen.contains(&(*from, *to)) {
            problems.push(format!(
                "ALLOWED_UPWARD lists `{from}` -> `{to}`, which is no longer an upward edge; remove it"
            ));
        }
    }
    let cycles = cycles(&edges);
    for cycle in &cycles {
        if !ALLOWED_CYCLES
            .iter()
            .any(|(allowed, _)| allowed == &cycle.as_slice())
        {
            problems.push(format!(
                "these modules depend on each other in a circle: {}; break the circle, or list \
                 it in ALLOWED_CYCLES with its reason",
                cycle.join(", ")
            ));
        }
    }
    for (allowed, _) in ALLOWED_CYCLES {
        if !cycles.iter().any(|cycle| cycle.as_slice() == *allowed) {
            problems.push(format!(
                "ALLOWED_CYCLES lists {}, which is no longer a circle; remove it",
                allowed.join(", ")
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The groups of two or more table entries that depend on each other in a circle (strongly
/// connected components), each sorted. The crate root is left out: it may use everything.
fn cycles(edges: &BTreeMap<(String, String), String>) -> Vec<Vec<&str>> {
    let mut graph: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (from, to) in edges.keys() {
        if !from.is_empty() && !to.is_empty() {
            graph.entry(from).or_default().push(to);
            graph.entry(to).or_default();
        }
    }
    // Tarjan's algorithm.
    struct State<'a> {
        index: BTreeMap<&'a str, usize>,
        low: BTreeMap<&'a str, usize>,
        stack: Vec<&'a str>,
        found: Vec<Vec<&'a str>>,
    }
    fn visit<'a>(node: &'a str, graph: &BTreeMap<&'a str, Vec<&'a str>>, s: &mut State<'a>) {
        let index = s.index.len();
        s.index.insert(node, index);
        s.low.insert(node, index);
        s.stack.push(node);
        for &next in &graph[node] {
            if !s.index.contains_key(next) {
                visit(next, graph, s);
                let low = s.low[node].min(s.low[next]);
                s.low.insert(node, low);
            } else if s.stack.contains(&next) {
                let low = s.low[node].min(s.index[next]);
                s.low.insert(node, low);
            }
        }
        if s.low[node] == s.index[node] {
            let mut group = Vec::new();
            loop {
                let member = s.stack.pop().unwrap();
                group.push(member);
                if member == node {
                    break;
                }
            }
            if group.len() > 1 {
                group.sort_unstable();
                s.found.push(group);
            }
        }
    }
    let mut state = State {
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        found: Vec::new(),
    };
    for &node in graph.keys() {
        if !state.index.contains_key(node) {
            visit(node, &graph, &mut state);
        }
    }
    state.found
}

/// The scanner sees through the syntax that could hide or fake a path.
#[test]
fn the_scanner_reads_paths_and_skips_text_and_test_code() {
    let src = r##"
use crate::{alpha, beta::{gamma::Thing, self}};
use super::sibling::*;
// crate::in_comment::x
/* crate::in_block /* nested */ crate::still_comment */
const S: &str = "crate::in_string";
const R: &str = r#"crate::in_raw "string""#;
fn f<'a>(x: &'a str) -> char { let _ = crate::delta::run(); '"' }
#[cfg(test)]
mod tests { use crate::epsilon; }
#[cfg(test)]
mod helpers;
#[cfg(not(test))]
use crate::zeta;
mod inner { use super::super::eta; }
"##;
    let children = BTreeMap::new();
    let mut test_modules = BTreeSet::new();
    let refs = references("parent::child", src, &children, &mut test_modules);
    let found: Vec<String> = refs.iter().map(|r| r.path.join("::")).collect();
    assert_eq!(
        found,
        [
            "alpha",
            "beta::gamma::Thing",
            "beta",
            "parent::sibling",
            "delta::run",
            "zeta",
            "parent::eta",
        ]
    );
    assert_eq!(
        test_modules.into_iter().collect::<Vec<_>>(),
        ["parent::child::helpers"]
    );
}
