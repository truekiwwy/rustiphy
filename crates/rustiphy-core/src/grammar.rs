//! Declarative tree-sitter extraction: one `.scm` query per language names the
//! definitions, calls and imports, this module gives them the same meaning
//! everywhere.
//!
//! Captures: `@def.<kind>` with `@name` (several are joined), `@body`, `@owner`
//! (type a method is attached to) and `@self` (its receiver variable);
//! `@scope` with `@name` for a body that extends a type; `@call` with
//! `@callee`, and `@receiver` (a value) or `@path` (a type or namespace);
//! `@new` for a constructed type; `@inherits` and `@implements`; `@import`, with
//! `@alias`; `@local` for a reference to a definition of the same file; `@doc`.
//! `(#set! prefix "x")` puts `x` before the name.
//!
//! A call is kept only when the file itself says what it refers to. A receiver
//! of unknown type, a builtin or an external package yields nothing.

// Each feature uses some of the options below; only `lang-all` uses them all.
#![cfg_attr(not(feature = "lang-all"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use tree_sitter::{Parser, Query, QueryCursor, StreamingIterator};

use crate::languages::Grammar;
use crate::model::{EdgeKind, MAX_PATH_BYTES, NodeKind};
use crate::outline::{
    FILE, PACKAGE, Parsed, RawDef, RefAt, SAME_DIR, Tree, file_import, file_module,
};

/// How a language maps onto the captures.
#[derive(Clone, Copy)]
pub(crate) struct QuerySpec {
    pub(crate) query: &'static str,
    /// Between a type and its members, in qualified names.
    pub(crate) sep: &'static str,
    pub(crate) bare: Bare,
    /// `f()` inside a type may call its method `f`.
    pub(crate) implicit_self: bool,
    /// `Foo.bar()` with a capital is a type by convention.
    pub(crate) type_receivers: bool,
    pub(crate) imports: ImportStyle,
    /// Bare functions of the language, never looked up in other files.
    pub(crate) builtins: &'static [&'static str],
    /// Consecutive definitions of one name are clauses of one function.
    pub(crate) clauses: bool,
    /// The first package segments may stand for any directory (PSR-4).
    pub(crate) mapped_packages: bool,
    /// A module runs until the next one (Dockerfile stages).
    pub(crate) sections: bool,
}

/// Where a bare `f()` that the file does not define may come from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bare {
    /// One global namespace: the only free function of that name.
    Global,
    /// Files imported by this one.
    Imported,
    /// Other files of the directory, which make one package.
    Directory,
    /// Nowhere else.
    Nowhere,
}

/// What the text of an `@import` means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportStyle {
    /// A path, relative or from some root.
    File,
    /// A dotted module name standing for a path.
    DottedFile,
    /// Ruby: the statement, `require_relative` being exact.
    Ruby,
    /// Dart: a URI.
    Dart,
    /// Go: an import path ending with the package directory.
    Go,
    /// The statement: symbols of packages laid out as directories.
    Package,
    /// The statement: names of modules or namespaces.
    Module,
}

pub(crate) const QUERY: QuerySpec = QuerySpec {
    query: "",
    sep: ".",
    bare: Bare::Nowhere,
    implicit_self: false,
    type_receivers: false,
    imports: ImportStyle::File,
    builtins: &[],
    clauses: false,
    mapped_packages: false,
    sections: false,
};

#[derive(Clone, Copy)]
enum Capture {
    Def(NodeKind),
    Name,
    Body,
    Owner,
    SelfName,
    Scope,
    Call,
    Callee,
    Receiver,
    Path,
    New,
    Inherits,
    Implements,
    Import,
    Alias,
    Local,
    Doc,
    Ignored,
}

/// A query compiled for its grammar.
pub(crate) struct Compiled {
    language: tree_sitter::Language,
    query: Query,
    captures: Vec<Capture>,
}

impl Compiled {
    pub(crate) fn new(language: tree_sitter::Language, source: &str) -> Result<Self, String> {
        let query = Query::new(&language, source).map_err(|e| e.to_string())?;
        let captures = query
            .capture_names()
            .iter()
            .map(|name| capture(name).ok_or_else(|| format!("unknown capture @{name}")))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            language,
            query,
            captures,
        })
    }
}

fn capture(name: &str) -> Option<Capture> {
    Some(match name {
        "name" => Capture::Name,
        "body" => Capture::Body,
        "owner" => Capture::Owner,
        "self" => Capture::SelfName,
        "scope" => Capture::Scope,
        "call" => Capture::Call,
        "callee" => Capture::Callee,
        "receiver" => Capture::Receiver,
        "path" => Capture::Path,
        "new" => Capture::New,
        "inherits" => Capture::Inherits,
        "implements" => Capture::Implements,
        "import" => Capture::Import,
        "alias" => Capture::Alias,
        "local" => Capture::Local,
        "doc" => Capture::Doc,
        _ if name.starts_with('_') => Capture::Ignored,
        _ => Capture::Def(match name.strip_prefix("def.")? {
            "module" => NodeKind::Module,
            "function" => NodeKind::Function,
            "method" => NodeKind::Method,
            "struct" => NodeKind::Struct,
            "class" => NodeKind::Class,
            "enum" => NodeKind::Enum,
            "trait" => NodeKind::Trait,
            "interface" => NodeKind::Interface,
            "type" => NodeKind::Type,
            "const" => NodeKind::Const,
            "macro" => NodeKind::Macro,
            _ => return None,
        }),
    })
}

struct Call {
    callee: String,
    receiver: Option<String>,
    /// The receiver is a type or namespace by syntax.
    path: bool,
    new: bool,
    at: usize,
}

/// What a name bound by an import stands for.
#[derive(Clone)]
enum Bound {
    /// A package of the standard library or the like.
    External,
    /// A file or package whose symbols are reached through the name.
    Module(String),
    /// One symbol, with the module that holds it.
    Symbol {
        target: String,
        hint: Option<String>,
        module: Option<String>,
    },
}

/// Runs the query of a language over `src`. `None` when the parser refuses it.
pub(crate) fn analyze(g: &Grammar, q: &QuerySpec, path: &str, src: &str) -> Option<(Tree, Parsed)> {
    let c = g.compiled(q);
    let mut parser = Parser::new();
    parser.set_language(&c.language).ok()?;
    let tree = parser.parse(src, None)?;

    let mut found = Parsed::default();
    let mut calls: Vec<Call> = Vec::new();
    let mut bound: HashMap<String, Bound> = HashMap::new();
    let mut selves: Vec<(Range<usize>, String)> = Vec::new();
    // Definition start -> pattern: a node matched twice keeps the first pattern of the query.
    let mut patterns: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    // `def run(x)` in Elixir: the head of a definition looks like a call.
    let mut heads: HashSet<usize> = HashSet::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&c.query, tree.root_node(), src.as_bytes());
    while let Some(m) = matches.next() {
        let mut def: Option<(NodeKind, Range<usize>)> = None;
        let mut names: Vec<&str> = Vec::new();
        let (mut body, mut owner, mut self_name, mut scope) = (None, None, None, None);
        let (mut call, mut callee, mut receiver, mut is_path) = (None, None, None, false);
        let (mut import, mut alias) = (None, None);
        for cap in m.captures() {
            let range = cap.node.byte_range();
            let text = &src[range.clone()];
            match c.captures[cap.index as usize] {
                Capture::Def(kind) => def = Some((kind, range)),
                Capture::Name => {
                    heads.insert(range.start);
                    names.push(text);
                }
                Capture::Body => body = Some(range),
                Capture::Owner => owner = Some(last_name(text)),
                Capture::SelfName => self_name = Some(text),
                Capture::Scope => scope = Some(range),
                Capture::Call => call = Some(range.start),
                Capture::Callee => callee = Some(text),
                Capture::Receiver => receiver = Some(text),
                Capture::Path => (receiver, is_path) = (Some(text), true),
                Capture::New => calls.push(Call {
                    callee: last_name(text).to_owned(),
                    receiver: None,
                    path: false,
                    new: true,
                    at: range.start,
                }),
                Capture::Inherits | Capture::Implements => {
                    let kind = match c.captures[cap.index as usize] {
                        Capture::Inherits => EdgeKind::Inherits,
                        _ => EdgeKind::Implements,
                    };
                    found
                        .refs
                        .push(RefAt::local(kind, last_name(text), range.start));
                }
                Capture::Import => import = Some((text, range.start)),
                Capture::Alias => alias = Some(text),
                Capture::Local => {
                    let name = unquote(text.trim_start_matches("--from="));
                    found
                        .refs
                        .push(RefAt::local(EdgeKind::Uses, name, range.start));
                }
                Capture::Doc => found.docs.push(range),
                Capture::Ignored => {}
            }
        }
        if let (Some((kind, range)), Some((last, before))) = (def, names.split_last()) {
            let settings = c.query.property_settings(m.pattern_index);
            let prefix = settings.iter().find(|p| &*p.key == "prefix");
            // An unexpanded C macro makes the return type part of the name.
            let last = match last.contains('\n') {
                true => last.split_whitespace().next_back().unwrap_or(last),
                false => last,
            };
            let (path_owner, name) = split_name(unquote(last));
            let mut owners: Vec<&str> = Vec::new();
            owners.extend(prefix.and_then(|p| p.value.as_deref()));
            owners.extend(before.iter().map(|n| unquote(n)));
            owners.extend(owner);
            owners.extend(path_owner.map(|o| o.trim_start_matches(['.', ':'])));
            // A container named in every member it holds would be copied into each.
            if owners.iter().map(|o| o.len()).sum::<usize>() > MAX_PATH_BYTES {
                owners.clear();
            }
            let key = (range.start, range.end);
            let item = RawDef {
                kind,
                name: name.to_owned(),
                owner: (!owners.is_empty()).then(|| normalize(&owners.join(q.sep), q.sep)),
                head: head(src, &range, body.as_ref()),
                range: range.clone(),
                body,
            };
            match patterns.get(&key) {
                // One statement may define several names: only a repeated name is a duplicate.
                Some(&(at, pattern)) if found.defs[at].name == item.name => {
                    if m.pattern_index < pattern {
                        found.defs[at] = item;
                        patterns.insert(key, (at, m.pattern_index));
                    }
                }
                _ => {
                    patterns.insert(key, (found.defs.len(), m.pattern_index));
                    found.defs.push(item);
                }
            }
            if let Some(name) = self_name {
                selves.push((range, name.to_owned()));
            }
        } else if let (Some(range), Some(name)) = (scope, names.last()) {
            found.scopes.push((last_name(name).to_owned(), range));
        }
        if let (Some(at), Some(callee)) = (call, callee) {
            let (inner, name) = split_name(callee);
            calls.push(Call {
                callee: clean(name).to_owned(),
                receiver: receiver.or(inner).map(str::to_owned),
                path: is_path || inner.is_some(),
                new: false,
                at,
            });
        }
        if let Some((text, at)) = import {
            let settings = c.query.property_settings(m.pattern_index);
            let style = match settings.iter().any(|p| &*p.key == "style") {
                true => ImportStyle::File,
                false => q.imports,
            };
            imports(style, path, text, alias, at, &mut found.refs, &mut bound);
        }
    }
    if q.clauses {
        merge_clauses(&mut found.defs, src);
    }
    // Ruby counts the comments before the first member in the head of a class.
    found.docs.sort_by_key(|d| d.start);
    for d in &mut found.defs {
        let from = found.docs.partition_point(|c| c.start < d.range.start);
        if let Some(doc) = found.docs.get(from).filter(|c| c.start < d.head) {
            let before = &src[d.range.start..doc.start];
            if before.matches('(').count() == before.matches(')').count() {
                d.head = doc.start;
            }
        }
    }
    if q.sections {
        extend_sections(&mut found.defs, src);
    }
    let items = Tree::of(
        std::mem::take(&mut found.defs),
        std::mem::take(&mut found.scopes),
    );
    let defined = Defined::of(&items);
    found.refs.retain_mut(|r| defined.settle(r, &bound));
    // `FROM golang AS golang` names an image, not itself.
    found.refs.retain(|r| {
        r.module.is_some()
            || items
                .enclosing(r.at)
                .is_none_or(|i| items.items[i].def.name != r.target)
    });
    let files = found
        .refs
        .iter()
        .any(|r| r.kind == EdgeKind::Imports && r.module.is_some());
    let resolved: Vec<RefAt> = calls
        .iter()
        .filter(|call| !heads.contains(&call.at))
        .filter_map(|call| resolve(q, call, &items, &defined, &bound, &selves, files))
        .collect();
    found.refs.extend(resolved);
    Some((items, found))
}

/// End of a signature: the body, or the end of the first line without one.
fn head(src: &str, range: &Range<usize>, body: Option<&Range<usize>>) -> usize {
    match body {
        Some(b) if b.start > range.start => b.start,
        _ => src[range.clone()]
            .find('\n')
            .map_or(range.end, |i| range.start + i),
    }
}

fn extend_sections(defs: &mut [RawDef], src: &str) {
    defs.sort_by_key(|d| d.range.start);
    let mut next = src.len();
    for d in defs.iter_mut().rev().filter(|d| d.kind == NodeKind::Module) {
        let start = d.range.start;
        d.range.end = start + src[start..next].trim_end().len();
        next = start;
    }
}

fn merge_clauses(defs: &mut Vec<RawDef>, src: &str) {
    defs.sort_by_key(|d| d.range.start);
    let mut out: Vec<RawDef> = Vec::with_capacity(defs.len());
    for d in defs.drain(..) {
        match out.last_mut() {
            Some(last)
                if last.kind == d.kind
                    && last.name == d.name
                    && last.range.end <= d.range.start
                    && src[last.range.end..d.range.start].trim().is_empty() =>
            {
                last.range.end = d.range.end;
                // Clauses are stubbed together, from the first body on.
                last.body = last.body.take().map(|b| b.start..d.range.end);
            }
            _ => out.push(d),
        }
    }
    *defs = out;
}

/// Names the file defines.
struct Defined<'t> {
    names: HashSet<&'t str>,
    /// Types and modules: receivers that need no guess.
    holders: HashSet<&'t str>,
    members: HashSet<(&'t str, &'t str)>,
}

impl<'t> Defined<'t> {
    fn of(tree: &'t Tree) -> Self {
        let mut out = Self {
            names: HashSet::new(),
            holders: HashSet::new(),
            members: HashSet::new(),
        };
        for item in &tree.items {
            let d = &item.def;
            if item.scope || d.kind.is_type_scope() || d.kind == NodeKind::Module {
                out.holders.insert(&d.name);
            }
            if !item.scope {
                out.names.insert(&d.name);
            }
            let owner = d.owner.as_deref().or_else(|| tree.owner(item.parent));
            if let Some(owner) = owner {
                out.members.insert((last_name(owner), &d.name));
                // `function M.run` makes `M` a receiver the file explains.
                out.holders.insert(last_name(owner));
            }
        }
        out
    }

    /// Points a base type at its import; drops references that lead nowhere.
    fn settle(&self, r: &mut RefAt, bound: &HashMap<String, Bound>) -> bool {
        match r.kind {
            EdgeKind::Imports => true,
            EdgeKind::Uses => {
                // `@local`: a dependency inside the file, such as a build stage.
                r.kind = EdgeKind::Imports;
                self.names.contains(r.target.as_str())
            }
            _ if self.names.contains(r.target.as_str()) => true,
            _ => match bound.get(&r.target) {
                Some(Bound::Symbol {
                    target,
                    hint,
                    module,
                }) => {
                    r.target.clone_from(target);
                    r.hint.clone_from(hint);
                    r.module.clone_from(module);
                    true
                }
                Some(_) => false,
                None => {
                    // The type says its own name: a unique one is the right one.
                    r.hint = Some(r.target.clone());
                    true
                }
            },
        }
    }
}

const SELF_WORDS: &[&str] = &["this", "self", "$this", "Self", "static", "__MODULE__"];

fn resolve(
    q: &QuerySpec,
    call: &Call,
    tree: &Tree,
    defined: &Defined,
    bound: &HashMap<String, Bound>,
    selves: &[(Range<usize>, String)],
    files: bool,
) -> Option<RefAt> {
    let name = call.callee.as_str();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let around = tree.enclosing(call.at);
    let mut out = RefAt::local(EdgeKind::Calls, name, call.at);
    let through = |b: &Bound, out: &mut RefAt| match b {
        Bound::External | Bound::Module(_) => false,
        Bound::Symbol {
            target,
            hint,
            module,
        } => {
            out.target.clone_from(target);
            out.hint.clone_from(hint);
            out.module.clone_from(module);
            true
        }
    };
    let owner = || tree.owner(around).map(last_name);
    let Some(receiver) = &call.receiver else {
        if !defined.names.contains(name) {
            if let Some(b) = bound.get(name) {
                return through(b, &mut out).then_some(out);
            }
        }
        // Kotlin, Swift and others construct a type by calling it.
        let constructed = call.new || q.type_receivers && is_type_name(name);
        if constructed && !defined.names.contains(name) {
            match q.bare {
                Bare::Directory if !q.type_receivers => out.module = Some(SAME_DIR.to_owned()),
                _ => out.hint = Some(name.to_owned()),
            }
            return Some(out);
        }
        if let Some(owner) =
            owner().filter(|o| q.implicit_self && defined.members.contains(&(*o, name)))
        {
            out.hint = Some(owner.to_owned());
            return Some(out);
        }
        if defined.names.contains(name) {
            return Some(out);
        }
        if q.builtins.contains(&name) {
            return None;
        }
        return match q.bare {
            Bare::Nowhere => None,
            Bare::Directory => {
                out.module = Some(SAME_DIR.to_owned());
                Some(out)
            }
            Bare::Global => Some(out),
            Bare::Imported => files.then_some(out),
        };
    };
    let own = SELF_WORDS.contains(&receiver.as_str())
        || selves
            .iter()
            .any(|(range, name)| name == receiver && range.contains(&call.at));
    if own {
        out.hint = Some(owner()?.to_owned());
        return Some(out);
    }
    let simple = last_name(receiver);
    if matches!(simple, "super" | "parent" | "base" | "std") {
        return None;
    }
    // `a.b.run()`: only a chain of types or packages leads somewhere known.
    let chained = simple != receiver && !call.path;
    if chained && !(q.type_receivers && is_type_name(simple)) {
        return None;
    }
    match bound
        .get(simple)
        .filter(|_| !defined.names.contains(simple))
    {
        Some(Bound::External) => return None,
        Some(Bound::Module(module)) => {
            out.module = Some(module.clone());
            return Some(out);
        }
        Some(Bound::Symbol { target, .. }) => {
            out.hint = Some(target.clone());
            return Some(out);
        }
        None => {}
    }
    if call.path || defined.holders.contains(simple) || q.type_receivers && is_type_name(simple) {
        out.hint = Some(simple.to_owned());
        return Some(out);
    }
    None
}

fn is_type_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_uppercase())
}

/// `a::B`, `A.B`, `M:f`, `A\B` -> what comes before the last separator, and the rest.
fn split_name(text: &str) -> (Option<&str>, &str) {
    // Generic arguments hold separators of their own, `operator==` is one name.
    let text = text.trim();
    let mut depth = 0i32;
    let mut cut = None;
    for (i, c) in text.char_indices() {
        match c {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ':' | '.' | '\\' if depth == 0 => cut = Some(i),
            'o' if depth == 0 && text[i..].starts_with("operator") => break,
            _ => {}
        }
    }
    match cut {
        Some(i) if i + 1 < text.len() => {
            let before = text[..i].trim_end_matches([':', '.', '\\', '?']);
            let before = Some(before).filter(|b| !b.is_empty());
            (before, &text[i + 1..])
        }
        _ => (None, text),
    }
}

/// Bare name of a type or receiver: no generics, pointers, path or quotes.
fn last_name(text: &str) -> &str {
    let text = clean(text);
    let text = text.trim_start_matches(['*', '&', '@']);
    let from = text.rfind([':', '.', '\\', '>']).map_or(0, |i| i + 1);
    text[from..].trim()
}

/// Drops generic arguments and call parentheses.
fn clean(text: &str) -> &str {
    let text = text.trim();
    let end = text.find(['<', '(', '[', '{']).filter(|&i| i > 0);
    text[..end.unwrap_or(text.len())].trim()
}

fn unquote(text: &str) -> &str {
    text.trim().trim_matches(['"', '\'', '`'])
}

fn normalize(owner: &str, sep: &str) -> String {
    let parts = owner.split([':', '.', '\\']).filter(|p| !p.is_empty());
    parts.map(clean).collect::<Vec<_>>().join(sep)
}

fn imports(
    style: ImportStyle,
    path: &str,
    text: &str,
    alias: Option<&str>,
    at: usize,
    refs: &mut Vec<RefAt>,
    bound: &mut HashMap<String, Bound>,
) {
    let mut file = |spec: &str, alias: Option<&str>| {
        if spec.is_empty()
            || spec.len() > MAX_PATH_BYTES
            || spec.contains("://")
            || spec.contains(char::is_whitespace)
        {
            return;
        }
        refs.push(file_import(path, spec, at));
        if let Some(alias) = alias {
            bound.insert(alias.to_owned(), Bound::Module(file_module(path, spec)));
        }
    };
    match style {
        ImportStyle::File => {
            let spec = unquote(text);
            // `$DIR/lib/a.sh`, `$(dirname "$0")/a.sh`: the variable part is unknown.
            let spec = match spec.rfind(['$', ')', '}', '"']) {
                Some(i) => spec[i..].split_once('/').map_or("", |(_, tail)| tail),
                None => spec,
            };
            // Zig packages (`@import("std")`) have no extension.
            if alias.is_none() || spec.contains('.') {
                file(spec, alias);
            } else if let Some(alias) = alias {
                bound.insert(alias.to_owned(), Bound::External);
            }
        }
        ImportStyle::DottedFile => file(&unquote(text).replace('.', "/"), alias),
        ImportStyle::Ruby => {
            let Some(spec) = text.split(['"', '\'']).nth(1) else {
                return;
            };
            if text.starts_with("require_relative") {
                file(&format!("./{spec}"), None);
            } else if spec.contains('/') {
                file(spec, None);
            }
        }
        ImportStyle::Dart => {
            let uri = unquote(text);
            let spec = match uri.split_once(':') {
                Some(("package", rest)) => rest.split_once('/').map(|(_, p)| p.to_owned()),
                Some(_) => None,
                None => Some(format!("./{uri}")),
            };
            match spec {
                Some(spec) => file(&spec, alias),
                None => {
                    if let Some(alias) = alias {
                        bound.insert(alias.to_owned(), Bound::External);
                    }
                }
            }
        }
        ImportStyle::Go => {
            let import = unquote(text);
            if import.len() > MAX_PATH_BYTES {
                return;
            }
            let last = import.rsplit('/').next().unwrap_or(import);
            // `example.com/app/v2` is the package `app`.
            let versioned = last.len() > 1
                && last.starts_with('v')
                && last[1..].bytes().all(|b| b.is_ascii_digit());
            let name = match versioned.then(|| import.rsplit('/').nth(1)).flatten() {
                Some(parent) => parent,
                None => last,
            };
            // Only paths starting with a domain are not the standard library.
            let local = import.split('/').next().is_some_and(|d| d.contains('.'));
            let module = format!("{PACKAGE}{import}");
            if local {
                refs.push(RefAt {
                    kind: EdgeKind::Imports,
                    target: name.to_owned(),
                    hint: None,
                    module: Some(module.clone()),
                    at,
                });
            }
            let value = if local {
                Bound::Module(module)
            } else {
                Bound::External
            };
            bound.insert(alias.unwrap_or(name).to_owned(), value);
        }
        ImportStyle::Package | ImportStyle::Module => {
            for (parts, local) in statement(text) {
                let Some((target, before)) = parts.split_last() else {
                    continue;
                };
                // A call through the local name copies all of this.
                if matches!(target.as_str(), "*" | "_")
                    || parts.iter().map(String::len).sum::<usize>() > MAX_PATH_BYTES
                {
                    continue;
                }
                let local = local.unwrap_or_else(|| target.clone());
                if STANDARD.contains(&parts[0].as_str()) {
                    bound.insert(local, Bound::External);
                    continue;
                }
                // `import a.B.f`: a member of the type `B`.
                if let Some((class, package)) = before.split_last().filter(|(c, _)| {
                    style == ImportStyle::Package
                        && !text.contains('\\')
                        && is_type_name(c)
                        && !is_type_name(target)
                }) {
                    let module = format!("{PACKAGE}{}", package.join("/"));
                    refs.push(RefAt {
                        kind: EdgeKind::Imports,
                        target: class.clone(),
                        hint: package.last().cloned(),
                        module: (!package.is_empty()).then_some(module),
                        at,
                    });
                    let member = Bound::Symbol {
                        target: target.clone(),
                        hint: Some(class.clone()),
                        module: None,
                    };
                    bound.insert(local, member);
                    continue;
                }
                let hint = before.last().cloned();
                let module = (style == ImportStyle::Package && !before.is_empty())
                    .then(|| format!("{PACKAGE}{}", before.join("/")));
                refs.push(RefAt {
                    kind: EdgeKind::Imports,
                    target: target.clone(),
                    hint: hint.clone(),
                    module: module.clone(),
                    at,
                });
                bound.insert(
                    local,
                    Bound::Symbol {
                        target: target.clone(),
                        hint,
                        module,
                    },
                );
            }
        }
    }
    debug_assert!(refs.iter().all(|r| r.module.as_deref() != Some(FILE)));
}

/// Root packages of the platforms, never part of a repository.
const STANDARD: &[&str] = &[
    "java",
    "javax",
    "jakarta",
    "kotlin",
    "kotlinx",
    "scala",
    "android",
    "androidx",
    "System",
    "Microsoft",
];

/// Names imported by a statement such as `import a.b.{C, D => E}`,
/// `use A\B as C;` or `using X = A.B;`, each with its local alias.
fn statement(text: &str) -> Vec<(Vec<String>, Option<String>)> {
    let mut rest = text.trim().trim_end_matches(';').trim();
    while let Some((word, tail)) = rest.split_once(char::is_whitespace) {
        let keyword = matches!(
            word,
            "import"
                | "using"
                | "use"
                | "alias"
                | "require"
                | "static"
                | "global"
                | "function"
                | "const"
        );
        if !keyword {
            break;
        }
        rest = tail.trim_start();
    }
    let segments = |s: &str| -> Vec<String> {
        s.split(['.', '\\', ':'])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let item = |prefix: &[String], item: &str| {
        let item = item.trim();
        let (name, alias) = [" as ", "=>", ", as:"]
            .iter()
            .find_map(|sep| item.split_once(sep))
            .map_or((item, None), |(n, a)| (n, Some(a.trim().to_owned())));
        // C#: `Alias = Name`.
        let (name, alias) = match name.split_once('=') {
            Some((a, n)) if alias.is_none() => (n, Some(a.trim().to_owned())),
            _ => (name, alias),
        };
        let mut parts = prefix.to_vec();
        parts.extend(segments(name));
        (parts, alias)
    };
    match rest.split_once('{') {
        // Each name of a group holds a copy of what precedes it.
        Some((prefix, _)) if prefix.len() > MAX_PATH_BYTES => Vec::new(),
        Some((prefix, group)) => {
            let prefix = segments(prefix);
            let group = group.split('}').next().unwrap_or("");
            let items = group.split(',').filter(|i| !i.trim().is_empty());
            items.map(|i| item(&prefix, i)).collect()
        }
        None if rest.contains(", as:") => vec![item(&[], rest)],
        // Elixir options (`import Foo, only: [..]`) follow a comma; so do more PHP names.
        None => rest
            .split(',')
            .filter(|i| !i.trim().is_empty() && !i.contains(": ") && !i.contains(['[', ']']))
            .map(|i| item(&[], i))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_statements_of_every_style() {
        let show = |text: &str| {
            let list = statement(text).into_iter();
            list.map(|(p, a)| {
                format!(
                    "{}{}",
                    p.join("/"),
                    a.map_or(String::new(), |a| format!("={a}"))
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
        };
        assert_eq!(
            show("import static com.acme.Util.format;"),
            "com/acme/Util/format"
        );
        assert_eq!(show("import a.b.format as fmt"), "a/b/format=fmt");
        assert_eq!(show("import a.b.{C, D => E}"), "a/b/C a/b/D=E");
        assert_eq!(
            show("use Acme\\Core\\Format as Fmt;"),
            "Acme/Core/Format=Fmt"
        );
        assert_eq!(show("use A\\B, C\\D;"), "A/B C/D");
        assert_eq!(show("using Fmt = Acme.Format;"), "Acme/Format=Fmt");
        assert_eq!(
            show("alias Acme.Core.{Repo, Util}"),
            "Acme/Core/Repo Acme/Core/Util"
        );
        assert_eq!(show("alias Acme.Repo, as: R"), "Acme/Repo=R");
        assert_eq!(show("import Ecto.Query, only: [from: 2]"), "Ecto/Query");
    }

    #[test]
    fn names_are_cut_at_their_last_separator() {
        assert_eq!(split_name("Shape::width"), (Some("Shape"), "width"));
        assert_eq!(split_name("M:method"), (Some("M"), "method"));
        assert_eq!(split_name("run"), (None, "run"));
        assert_eq!(last_name("*ns::Box<a::T>"), "Box");
        assert_eq!(last_name("$this->repo"), "repo");
        assert_eq!(last_name("[]byte"), "[]byte");
    }

    /// A query that does not match its grammar would silence a whole language.
    #[test]
    fn every_query_compiles_against_its_grammar() {
        for spec in crate::languages::LANGUAGES {
            let Some(g) = &spec.grammar else { continue };
            if let crate::languages::Extractor::Query(q) = &g.extractor {
                if let Err(e) = Compiled::new((g.language)(), q.query) {
                    panic!("{}: {e}", spec.id);
                }
            }
        }
    }
}
