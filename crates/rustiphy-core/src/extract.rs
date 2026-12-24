//! Per-file symbol and reference extraction over tree-sitter syntax trees.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use tree_sitter::Node as Ts;

use crate::imports::{self, Bindings, Export, Imports};
use crate::jsconfig::JsAliases;
use crate::lang::{Engine, Lang, LanguageRegistry};
use crate::model::{EdgeKind, Node, NodeKind};
use crate::outline::{self, Outline, Parsed, Tree};
use crate::scan::Stamp;
use crate::values::{Frame, Values, is_constant_name};

const MAX_SIGNATURE_CHARS: usize = 240;

/// Where a reference starts: a node of the same file, or a type named in a
/// Rust `impl` block whose definition lives elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefSource {
    Local(usize),
    Named(String),
}

/// An unresolved reference. `hint` is the last segment of the receiver or
/// module path (`auth` in `auth::verify`), used to disambiguate targets.
/// `member` marks a value receiver (`x.save()`) that may be an untyped local,
/// as opposed to a path (`a::b`) or `self`/`this`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRef {
    pub source: RefSource,
    pub kind: EdgeKind,
    pub target: String,
    pub hint: Option<String>,
    /// Module the target is imported from (Python, JavaScript): `/src/a/util`
    /// is exactly that file, `lib/util` any file whose path ends so. Other
    /// languages use the prefixes of [`crate::outline`].
    pub module: Option<String>,
    pub member: bool,
    /// Rust: `hint` is the inferred type of the receiver, trusted as-is.
    pub typed: bool,
}

/// Everything extracted from one file. `nodes[0]` is the file node and
/// `contains` holds `(parent, child)` indices into `nodes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub path: String,
    pub lang: Lang,
    pub engine: Engine,
    pub nodes: Vec<Node>,
    pub contains: Vec<(usize, usize)>,
    pub refs: Vec<RawRef>,
    pub exports: Vec<Export>,
    /// Disk state the file was read at, when known.
    pub stamp: Option<Stamp>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) hint: Option<String>,
    pub(crate) member: bool,
    pub(crate) typed: bool,
}

impl Target {
    fn into_ref(self, source: RefSource, kind: EdgeKind) -> RawRef {
        RawRef {
            source,
            kind,
            target: self.name,
            hint: self.hint,
            module: None,
            member: self.member,
            typed: self.typed,
        }
    }
}

enum Item {
    Def {
        kind: NodeKind,
        name: String,
        body_start: Option<usize>,
        heritage: Vec<(EdgeKind, Target)>,
    },
    Impl {
        ty: String,
        tr: Option<Target>,
    },
    Call(Target),
    Imports(Imports),
    /// Names a Rust parameter or `let` binds. `ty: None` means the type is not
    /// known, which ends any earlier type of those names.
    Bind {
        names: Vec<String>,
        ty: Option<String>,
    },
}

pub(crate) struct Scope {
    pub(crate) node: usize,
    prefix: String,
    /// Enclosing type name, substituted for `self`/`this` receivers.
    pub(crate) owner: Option<String>,
    in_type: bool,
    /// Inside a function body, where names are variables.
    pub(crate) local: bool,
    pub(crate) parent: Option<usize>,
    /// Rust local variable types, filled as parameters and `let`s are visited.
    types: HashMap<String, String>,
    /// Rust struct fields: type name -> field -> type name.
    fields: Rc<HashMap<String, HashMap<String, String>>>,
}

/// Extracts definitions and references from `src`. `path` must be the
/// root-relative `/`-separated path. Returns `None` if parsing fails.
pub fn extract(path: &str, lang: Lang, src: &str) -> Option<FileFacts> {
    LanguageRegistry::builtin().extract(path, lang, src, None)
}

impl LanguageRegistry {
    /// Symbols and references of one file, by the engine its language calls for.
    pub(crate) fn extract(
        &self,
        path: &str,
        lang: Lang,
        src: &str,
        aliases: Option<&JsAliases>,
    ) -> Option<FileFacts> {
        if lang.is_core() {
            return extract_with(path, lang, src, aliases);
        }
        let (tree, parsed) = self.parse_other(path, lang, src)?;
        let sep = self.query(lang).map_or(".", |q| q.sep);
        let engine = self.engine(lang);
        Some(outline::assemble(
            path,
            lang,
            engine,
            src,
            sep,
            &tree,
            parsed.refs,
        ))
    }

    /// Function bodies and comments of a file in a language without a dedicated
    /// extractor; `None` for the others, whose skeletons read the syntax tree.
    pub fn outline(&self, lang: Lang, src: &str) -> Option<Outline> {
        if lang.is_core() {
            return None;
        }
        let (tree, parsed) = self.parse_other("", lang, src)?;
        Some(Outline::of(&tree, parsed.docs))
    }

    fn parse_other(&self, path: &str, lang: Lang, src: &str) -> Option<(Tree, Parsed)> {
        if let (Some(q), None) = (self.query(lang), self.custom(lang)) {
            let grammar = lang.spec()?.grammar.as_ref()?;
            return crate::grammar::analyze(grammar, q, path, src);
        }
        let mut parsed = self.rules(lang).analyze(path, src);
        let tree = Tree::of(std::mem::take(&mut parsed.defs), Vec::new());
        Some((tree, parsed))
    }
}

pub(crate) fn extract_with(
    path: &str,
    lang: Lang,
    src: &str,
    aliases: Option<&JsAliases>,
) -> Option<FileFacts> {
    let tree = lang.parse(src)?;
    let sep = if lang == Lang::RUST { "::" } else { "." };
    let mut facts = FileFacts {
        path: path.to_owned(),
        lang,
        engine: Engine::TreeSitter,
        nodes: vec![outline::file_node(path, src)],
        contains: Vec::new(),
        refs: Vec::new(),
        exports: Vec::new(),
        stamp: None,
    };
    let mut bindings = Bindings::default();
    let mut seen: HashMap<String, u32> = HashMap::new();
    let fields = Rc::new(if lang == Lang::RUST {
        rust_fields(&tree, src)
    } else {
        HashMap::new()
    });
    let mut scopes = vec![Scope {
        node: 0,
        prefix: String::new(),
        owner: None,
        in_type: false,
        local: false,
        parent: None,
        types: HashMap::new(),
        fields,
    }];
    // Single cursor walk in preorder, no recursion (minified JS nests deeply).
    // `frames` holds the ancestors of the current node.
    let mut cursor = tree.walk();
    let mut frames: Vec<Frame> = Vec::new();
    let mut values = Values::default();
    // Bare-call refs with their scope and index in `facts.refs`, checked against
    // the shadowing names once the walk is over.
    let mut calls: Vec<(usize, usize)> = Vec::new();
    // Names of untyped Rust `let`s, with their scope and frame depth: they lose
    // their type when the `let` ends, after its initializer has been read.
    let mut pending: Vec<(usize, usize, Vec<String>)> = Vec::new();

    loop {
        let n = cursor.node();
        let s = frames.last().map_or(0, |f| f.scope);
        let at = cursor.field_name();
        let mut inner = s;
        let mut descend = true;
        let mut unbind: Vec<String> = Vec::new();
        let item = if n.is_named() {
            values.visit(lang, n, at, &frames, src, &scopes[s]);
            classify(lang, n, src, path, &scopes[s], &frames, aliases)
        } else {
            None
        };
        match item {
            Some(Item::Def {
                kind,
                name,
                body_start,
                heritage,
            }) => {
                let parent = &scopes[s];
                let kind = if kind == NodeKind::Function && parent.in_type {
                    NodeKind::Method
                } else {
                    kind
                };
                let qualified = join(&parent.prefix, sep, &name);
                let mut id = format!("{path}#{qualified}");
                let count = seen.entry(id.clone()).or_insert(0);
                *count += 1;
                if *count > 1 {
                    id = format!("{id}~{count}");
                }
                let idx = facts.nodes.len();
                facts.nodes.push(Node {
                    id,
                    kind,
                    name: name.clone(),
                    qualified_name: qualified.clone(),
                    path: path.to_owned(),
                    start_line: n.start_position().row as u32 + 1,
                    end_line: n.end_position().row as u32 + 1,
                    signature: signature(&src[n.start_byte()..body_start.unwrap_or(n.end_byte())]),
                    hash: hash(&src[n.byte_range()]),
                });
                facts.contains.push((parent.node, idx));
                facts.refs.extend(
                    heritage
                        .into_iter()
                        .map(|(kind, t)| t.into_ref(RefSource::Local(idx), kind)),
                );
                let owner = if kind.is_type_scope() {
                    Some(name)
                } else {
                    parent.owner.clone()
                };
                let local = parent.local || matches!(kind, NodeKind::Function | NodeKind::Method);
                let fields = Rc::clone(&parent.fields);
                scopes.push(Scope {
                    node: idx,
                    prefix: qualified,
                    owner,
                    in_type: kind.is_type_scope(),
                    local,
                    parent: Some(s),
                    types: HashMap::new(),
                    fields,
                });
                inner = scopes.len() - 1;
            }
            Some(Item::Impl { ty, tr }) => {
                let parent = &scopes[s];
                let local = facts
                    .nodes
                    .iter()
                    .position(|x| x.name == ty && x.kind.is_type_scope());
                if let Some(t) = tr {
                    let source =
                        local.map_or_else(|| RefSource::Named(ty.clone()), RefSource::Local);
                    facts.refs.push(t.into_ref(source, EdgeKind::Implements));
                }
                let fields = Rc::clone(&parent.fields);
                scopes.push(Scope {
                    node: local.unwrap_or(parent.node),
                    prefix: join(&parent.prefix, sep, &ty),
                    owner: Some(ty),
                    in_type: true,
                    local: parent.local,
                    parent: Some(s),
                    types: HashMap::new(),
                    fields,
                });
                inner = scopes.len() - 1;
            }
            Some(Item::Call(t)) => {
                calls.push((s, facts.refs.len()));
                facts.refs.push(t.into_ref(RefSource::Local(scopes[s].node), EdgeKind::Calls));
            }
            Some(Item::Bind { names, ty: Some(ty) }) => {
                if scopes[s].local {
                    for name in names {
                        scopes[s].types.insert(name, ty.clone());
                    }
                }
            }
            Some(Item::Bind { names, ty: None }) => unbind = names,
            Some(Item::Imports(found)) => {
                let source = scopes[s].node;
                // An `export` statement may wrap a definition.
                descend = found.list.is_empty();
                facts.exports.extend(found.exports);
                for import in found.list {
                    facts.refs.push(import.to_ref(source));
                    bindings.add(import);
                }
            }
            None => {}
        }
        if descend && cursor.goto_first_child() {
            frames.push(Frame {
                scope: inner,
                node: n,
                field: at,
            });
            if !unbind.is_empty() {
                pending.push((frames.len(), s, unbind));
            }
            continue;
        }
        for name in &unbind {
            scopes[s].types.remove(name);
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                // `f()` where `f` is a parameter or local calls that binding, not the import
                // or definition of the same name.
                let shadowed: HashSet<usize> = calls
                    .iter()
                    .filter(|&&(s, i)| {
                        let r = &facts.refs[i];
                        r.hint.is_none() && !r.member && values.shadowed(&scopes, s, &r.target)
                    })
                    .map(|&(_, i)| i)
                    .collect();
                let found = values.finish(&scopes);
                facts.refs.extend(
                    found.map(|(s, kind, t)| t.into_ref(RefSource::Local(scopes[s].node), kind)),
                );
                if !shadowed.is_empty() {
                    let mut index = 0_usize;
                    facts.refs.retain(|_| {
                        let keep = !shadowed.contains(&index);
                        index += 1;
                        keep
                    });
                }
                bindings.apply(lang, &facts.nodes, &mut facts.refs);
                // `f(user.name)` reads a property unless `user` is an import.
                facts.refs.retain(|r| r.kind != EdgeKind::Uses || !r.member);
                imports::link_exports(&bindings, &mut facts.exports);
                facts.exports.sort();
                facts.exports.dedup();
                return Some(facts);
            }
            // The `let`s whose frame ends here have read their initializers.
            while pending.last().is_some_and(|p| p.0 == frames.len()) {
                if let Some((_, scope, names)) = pending.pop() {
                    for name in &names {
                        scopes[scope].types.remove(name);
                    }
                }
            }
            frames.pop();
        }
    }
}

/// blake3 hex digest.
pub fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Name a file is imported by: its stem, or the directory for `mod.rs`,
/// `__init__.py` and `index.*`.
pub(crate) fn module_name(path: &str) -> String {
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    match stem {
        "mod" | "__init__" | "index" => parts.next().unwrap_or(stem).to_owned(),
        _ => stem.to_owned(),
    }
}

pub(crate) fn join(prefix: &str, sep: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}{sep}{name}")
    }
}

/// Collapses whitespace and drops the trailing body opener.
pub(crate) fn signature(head: &str) -> String {
    let joined = head.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = joined.as_str();
    s = s.strip_suffix("=>").unwrap_or(s);
    s = s.trim_end_matches(|c: char| matches!(c, '{' | ':' | ';' | '=') || c.is_whitespace());
    match s.char_indices().nth(MAX_SIGNATURE_CHARS) {
        Some((cut, _)) => format!("{}...", &s[..cut]),
        None => s.to_owned(),
    }
}

pub(crate) fn text<'s>(n: Ts, src: &'s str) -> &'s str {
    &src[n.byte_range()]
}

pub(crate) fn field<'t>(n: Ts<'t>, name: &str) -> Option<Ts<'t>> {
    n.child_by_field_name(name)
}

pub(crate) fn named_children(n: Ts) -> Vec<Ts> {
    let mut cursor = n.walk();
    n.named_children(&mut cursor).collect()
}

fn def(kind: NodeKind, n: Ts, src: &str) -> Option<Item> {
    Some(Item::Def {
        kind,
        name: text(field(n, "name")?, src).to_owned(),
        body_start: field(n, "body").map(|b| b.start_byte()),
        heritage: Vec::new(),
    })
}

/// A constant. Its value is part of the signature when it fits on one line.
fn constant(n: Ts, name: &str, value: Option<Ts>) -> Option<Item> {
    let one_line = n.start_position().row == n.end_position().row;
    Some(Item::Def {
        kind: NodeKind::Const,
        name: name.to_owned(),
        body_start: value.filter(|_| !one_line).map(|v| v.start_byte()),
        heritage: Vec::new(),
    })
}

fn classify(
    lang: Lang,
    n: Ts,
    src: &str,
    path: &str,
    scope: &Scope,
    frames: &[Frame],
    aliases: Option<&JsAliases>,
) -> Option<Item> {
    match lang {
        Lang::RUST => rust(n, src, scope),
        Lang::PYTHON => python(n, src, path, scope, frames),
        _ => js(n, src, path, scope, frames, aliases),
    }
}

/// Name and receiver hint of a callee, base class or trait expression.
pub(crate) fn target_of(f: Ts, src: &str, scope: &Scope) -> Option<Target> {
    let (name, recv) = match f.kind() {
        "identifier" | "type_identifier" | "shorthand_property_identifier" => (f, None),
        "field_expression" => (field(f, "field")?, field(f, "value")),
        "attribute" => (field(f, "attribute")?, field(f, "object")),
        "member_expression" => (field(f, "property")?, field(f, "object")),
        "scoped_identifier" | "scoped_type_identifier" => (field(f, "name")?, field(f, "path")),
        "nested_type_identifier" => (field(f, "name")?, field(f, "module")),
        "generic_type" | "generic_function" => {
            let inner = field(f, "name")
                .or_else(|| field(f, "type"))
                .or_else(|| field(f, "function"))?;
            return target_of(inner, src, scope);
        }
        _ => return None,
    };
    let member = matches!(
        f.kind(),
        "field_expression" | "attribute" | "member_expression"
    ) && recv.is_some_and(|r| !matches!(text(r, src), "self" | "this" | "cls"));
    let inferred = member
        .then(|| recv.and_then(|r| expr_type(r, src, scope)))
        .flatten();
    let typed = inferred.is_some();
    let hint = inferred.or_else(|| recv.and_then(|r| receiver(r, src, scope)));
    Some(Target {
        name: text(name, src).to_owned(),
        hint,
        member,
        typed,
    })
}

/// Base types are named through modules (`mixins.M`, `ns.Base`), never through locals.
fn heritage_of(f: Ts, src: &str, scope: &Scope) -> Option<Target> {
    target_of(f, src, scope).map(|t| Target {
        member: false,
        typed: false,
        ..t
    })
}

/// Rust type of a value expression: a typed local or a field of a known type.
fn expr_type(n: Ts, src: &str, scope: &Scope) -> Option<String> {
    match n.kind() {
        "self" | "Self" => scope.owner.clone(),
        "identifier" => scope.types.get(text(n, src)).cloned(),
        "field_expression" => {
            let base = expr_type(field(n, "value")?, src, scope)?;
            let owner = if base == "Self" {
                scope.owner.as_deref()?
            } else {
                base.as_str()
            };
            let name = text(field(n, "field")?, src);
            scope.fields.get(owner)?.get(name).cloned()
        }
        "generic_function" => field(n, "function").and_then(|f| expr_type(f, src, scope)),
        _ => None,
    }
}

/// Last segment of a receiver or path; `self`-like receivers map to the enclosing type.
pub(crate) fn receiver(n: Ts, src: &str, scope: &Scope) -> Option<String> {
    let last = match n.kind() {
        "field_expression" => field(n, "field"),
        "attribute" => field(n, "attribute"),
        "member_expression" => field(n, "property"),
        "scoped_identifier" | "scoped_type_identifier" => field(n, "name"),
        "identifier" | "type_identifier" | "self" | "this" | "crate" | "super" => Some(n),
        _ => None,
    }?;
    match text(last, src) {
        "self" | "Self" | "this" | "cls" => scope.owner.clone(),
        "crate" | "super" => None,
        s => Some(s.to_owned()),
    }
}

fn rust(n: Ts, src: &str, scope: &Scope) -> Option<Item> {
    let kind = match n.kind() {
        "function_item" | "function_signature_item" => NodeKind::Function,
        "struct_item" | "union_item" => NodeKind::Struct,
        "enum_item" => NodeKind::Enum,
        "trait_item" => NodeKind::Trait,
        "type_item" => NodeKind::Type,
        "mod_item" if field(n, "body").is_some() => NodeKind::Module,
        "impl_item" => {
            let ty = target_of(field(n, "type")?, src, scope)?.name;
            let tr = field(n, "trait").and_then(|t| heritage_of(t, src, scope));
            return Some(Item::Impl { ty, tr });
        }
        "const_item" | "static_item" => {
            let name = text(field(n, "name")?, src);
            // Function-local constants are details, and `const _` has no name.
            if scope.local || name == "_" {
                return None;
            }
            return constant(n, name, field(n, "value"));
        }
        "macro_definition" => {
            return Some(Item::Def {
                kind: NodeKind::Macro,
                name: format!("{}!", text(field(n, "name")?, src)),
                body_start: named_children(n).get(1).map(|rule| rule.start_byte()),
                heritage: Vec::new(),
            });
        }
        "macro_invocation" => {
            let mut target = target_of(field(n, "macro")?, src, scope)?;
            target.name.push('!');
            return Some(Item::Call(target));
        }
        "call_expression" => return target_of(field(n, "function")?, src, scope).map(Item::Call),
        "use_declaration" => return imports::rust(n, src, scope).map(Item::Imports),
        "parameter" => {
            let pattern = field(n, "pattern")?;
            let ty = field(n, "type").and_then(|t| type_name(t, src))?;
            let ty = if ty == "Self" {
                scope.owner.clone()?
            } else {
                ty
            };
            return Some(Item::Bind {
                names: vec![pattern_name(pattern, src)?],
                ty: Some(ty),
            });
        }
        "let_declaration" => {
            let pattern = field(n, "pattern")?;
            // Without a known type the `let` still rebinds its names, ending any earlier type.
            let ty = match field(n, "type") {
                Some(t) => type_name(t, src),
                None => field(n, "value").and_then(|v| constructor_type(v, src, scope)),
            }
            .and_then(|ty| {
                if ty == "Self" {
                    scope.owner.clone()
                } else {
                    Some(ty)
                }
            });
            let (names, ty) = match pattern_name(pattern, src) {
                Some(name) => (vec![name], ty),
                // A destructuring `let` gives its names no type.
                None => {
                    let mut names = Vec::new();
                    pattern_names(pattern, src, &mut names);
                    (names, None)
                }
            };
            return Some(Item::Bind { names, ty });
        }
        _ => return None,
    };
    def(kind, n, src)
}

/// Name bound by a simple Rust pattern (`x`, `mut x`).
fn pattern_name(n: Ts, src: &str) -> Option<String> {
    match n.kind() {
        "identifier" => Some(text(n, src).to_owned()),
        "mut_pattern" | "ref_pattern" | "reference_pattern" | "captured_pattern" => {
            named_children(n)
                .into_iter()
                .find_map(|c| pattern_name(c, src))
        }
        _ => None,
    }
}

/// Every name a destructuring Rust pattern binds, in order.
fn pattern_names(n: Ts, src: &str, out: &mut Vec<String>) {
    if n.kind() == "identifier" {
        out.push(text(n, src).to_owned());
    }
    for c in named_children(n) {
        pattern_names(c, src, out);
    }
}

/// Last segment of a Rust type annotation.
fn type_name(n: Ts, src: &str) -> Option<String> {
    match n.kind() {
        "type_identifier" | "primitive_type" => Some(text(n, src).to_owned()),
        "scoped_type_identifier" | "scoped_identifier" => {
            field(n, "name").map(|name| text(name, src).to_owned())
        }
        "generic_type" | "reference_type" | "pointer_type" => {
            field(n, "type").and_then(|t| type_name(t, src))
        }
        _ => None,
    }
}

/// Type of `let x = Type::new()` or `let x = Type { .. }`.
fn constructor_type(expr: Ts, src: &str, scope: &Scope) -> Option<String> {
    match expr.kind() {
        "call_expression" => {
            let target = target_of(field(expr, "function")?, src, scope)?;
            (target.name == "new").then_some(target.hint).flatten()
        }
        "struct_expression" => field(expr, "name").and_then(|n| type_name(n, src)),
        _ => None,
    }
}

/// Field types of every struct and union in a Rust file.
fn rust_fields(tree: &tree_sitter::Tree, src: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out = HashMap::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if matches!(n.kind(), "struct_item" | "union_item") {
            if let (Some(name), Some(body)) = (field(n, "name"), field(n, "body")) {
                let mut fields = HashMap::new();
                for c in named_children(body) {
                    if c.kind() != "field_declaration" {
                        continue;
                    }
                    if let (Some(fname), Some(fty)) = (field(c, "name"), field(c, "type")) {
                        if let Some(ty) = type_name(fty, src) {
                            fields.insert(text(fname, src).to_owned(), ty);
                        }
                    }
                }
                if !fields.is_empty() {
                    out.insert(text(name, src).to_owned(), fields);
                }
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

fn python(n: Ts, src: &str, path: &str, scope: &Scope, frames: &[Frame]) -> Option<Item> {
    match n.kind() {
        "function_definition" => def(NodeKind::Function, n, src),
        "class_definition" => {
            let mut item = def(NodeKind::Class, n, src)?;
            if let (Item::Def { heritage, .. }, Some(bases)) = (&mut item, field(n, "superclasses"))
            {
                heritage.extend(
                    named_children(bases)
                        .into_iter()
                        .filter_map(|b| heritage_of(b, src, scope))
                        .map(|t| (EdgeKind::Inherits, t)),
                );
            }
            Some(item)
        }
        "call" => target_of(field(n, "function")?, src, scope).map(Item::Call),
        "assignment" if frames.len() == 2 => {
            let left = field(n, "left").filter(|l| l.kind() == "identifier")?;
            let name = text(left, src);
            is_constant_name(name)
                .then(|| constant(n, name, field(n, "right")))
                .flatten()
        }
        "import_statement" | "import_from_statement" => {
            imports::python(n, src, path, scope.node == 0).map(Item::Imports)
        }
        _ => None,
    }
}

fn js(
    n: Ts,
    src: &str,
    path: &str,
    scope: &Scope,
    frames: &[Frame],
    aliases: Option<&JsAliases>,
) -> Option<Item> {
    let kind = match n.kind() {
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            NodeKind::Function
        }
        "method_definition" | "method_signature" | "abstract_method_signature" => NodeKind::Method,
        "class_declaration" | "abstract_class_declaration" | "class" => NodeKind::Class,
        "interface_declaration" => NodeKind::Interface,
        "enum_declaration" => NodeKind::Enum,
        "type_alias_declaration" => NodeKind::Type,
        "variable_declarator" | "public_field_definition" | "field_definition" => {
            let value = field(n, "value")?;
            let name = field(n, "name").or_else(|| field(n, "property"))?;
            let named = matches!(
                name.kind(),
                "identifier" | "property_identifier" | "private_property_identifier"
            );
            if !named {
                return None;
            }
            if !matches!(
                value.kind(),
                "arrow_function" | "function_expression" | "generator_function"
            ) {
                let top = n.kind() == "variable_declarator" && is_top_level_const(frames, src);
                return top
                    .then(|| constant(n, text(name, src), Some(value)))
                    .flatten();
            }
            return Some(Item::Def {
                kind: NodeKind::Function,
                name: text(name, src).to_owned(),
                body_start: field(value, "body").map(|b| b.start_byte()),
                heritage: Vec::new(),
            });
        }
        "call_expression" => return target_of(field(n, "function")?, src, scope).map(Item::Call),
        "new_expression" => return target_of(field(n, "constructor")?, src, scope).map(Item::Call),
        "import_statement" | "export_statement" => {
            return imports::js(n, src, path, aliases).map(Item::Imports);
        }
        _ => return None,
    };
    let name = match field(n, "name") {
        Some(name) => text(name, src).to_owned(),
        None if n.parent().is_some_and(|p| p.kind() == "export_statement") => "default".to_owned(),
        None => return None,
    };
    Some(Item::Def {
        kind,
        name,
        body_start: field(n, "body").map(|b| b.start_byte()),
        heritage: js_heritage(n, src, scope),
    })
}

/// Whether the innermost frame is a `const` statement of the module itself.
fn is_top_level_const(frames: &[Frame], src: &str) -> bool {
    let Some((declaration, outer)) = frames.split_last() else {
        return false;
    };
    text(declaration.node, src).starts_with("const")
        && outer
            .iter()
            .all(|f| matches!(f.node.kind(), "program" | "export_statement"))
}

fn js_heritage(n: Ts, src: &str, scope: &Scope) -> Vec<(EdgeKind, Target)> {
    let mut out = Vec::new();
    for clause in named_children(n)
        .into_iter()
        .filter(|c| matches!(c.kind(), "class_heritage" | "extends_type_clause"))
    {
        for h in named_children(clause) {
            let (kind, targets) = match h.kind() {
                "extends_clause" => {
                    let mut cursor = h.walk();
                    let values: Vec<Ts> = h.children_by_field_name("value", &mut cursor).collect();
                    (EdgeKind::Inherits, values)
                }
                "implements_clause" => (EdgeKind::Implements, named_children(h)),
                _ => (EdgeKind::Inherits, vec![h]),
            };
            out.extend(
                targets
                    .into_iter()
                    .filter_map(|t| heritage_of(t, src, scope))
                    .map(|t| (kind, t)),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(path: &str, src: &str) -> FileFacts {
        let lang = Lang::from_path(path.as_ref()).unwrap();
        extract(path, lang, src).unwrap()
    }

    fn defs(f: &FileFacts) -> Vec<(NodeKind, &str)> {
        f.nodes[1..]
            .iter()
            .map(|n| (n.kind, n.qualified_name.as_str()))
            .collect()
    }

    fn refs(f: &FileFacts, kind: EdgeKind) -> Vec<(String, &str, Option<&str>)> {
        f.refs
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| {
                let from = match &r.source {
                    RefSource::Local(i) => f.nodes[*i].qualified_name.clone(),
                    RefSource::Named(n) => format!("?{n}"),
                };
                (from, r.target.as_str(), r.hint.as_deref())
            })
            .collect()
    }

    fn sig<'f>(f: &'f FileFacts, qualified: &str) -> &'f str {
        &f.nodes
            .iter()
            .find(|n| n.qualified_name == qualified)
            .unwrap()
            .signature
    }

    const RUST: &str = r#"use crate::auth::{verify, Claims};
use std::io;
/// Doc
pub struct Foo<T> { x: T }
pub enum E { A }
pub trait Tr { fn req(&self) -> u8; fn def(&self) { helper(); } }
impl<T> Tr for Foo<T> where T: Clone { fn req(&self) -> u8 { self.go(); Self::make(); crate::x::y(); 1 } }
mod inner { pub fn f() {} }
fn helper() -> Result<(), io::Error> { println!("hi"); Ok(()) }
"#;

    #[test]
    fn rust_definitions() {
        let f = run("src/a.rs", RUST);
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Struct, "Foo"),
                (Enum, "E"),
                (Trait, "Tr"),
                (Method, "Tr::req"),
                (Method, "Tr::def"),
                (Method, "Foo::req"),
                (Module, "inner"),
                (Function, "inner::f"),
                (Function, "helper"),
            ]
        );
        assert_eq!(f.nodes[0].id, "src/a.rs");
        assert_eq!(f.nodes[0].name, "a");
        assert_eq!(f.nodes[6].id, "src/a.rs#Foo::req");
        assert_eq!((f.nodes[6].start_line, f.nodes[6].end_line), (7, 7));
        assert_eq!(sig(&f, "Foo"), "pub struct Foo<T>");
        assert_eq!(sig(&f, "Tr::req"), "fn req(&self) -> u8");
        assert_eq!(sig(&f, "helper"), "fn helper() -> Result<(), io::Error>");
        // The impl method hangs under the local struct, not the file.
        assert!(f.contains.contains(&(1, 6)));
    }

    #[test]
    fn rust_references() {
        let f = run("src/a.rs", RUST);
        assert_eq!(
            refs(&f, EdgeKind::Imports),
            [
                ("src/a.rs".into(), "verify", Some("auth")),
                ("src/a.rs".into(), "Claims", Some("auth")),
                ("src/a.rs".into(), "io", Some("std")),
            ]
        );
        assert_eq!(refs(&f, EdgeKind::Implements), [("Foo".into(), "Tr", None)]);
        assert_eq!(
            refs(&f, EdgeKind::Calls),
            [
                ("Tr::def".into(), "helper", None),
                ("Foo::req".into(), "go", Some("Foo")),
                ("Foo::req".into(), "make", Some("Foo")),
                ("Foo::req".into(), "y", Some("x")),
                ("helper".into(), "println!", None),
                ("helper".into(), "Ok", None),
            ]
        );
    }

    #[test]
    fn bare_call_of_a_parameter_or_local_is_not_a_call_of_the_import() {
        let import = "import { log } from './logger';\n";
        let shadowed = run("a.js", &format!("{import}function run(log) {{ log('x'); }}"));
        assert!(refs(&shadowed, EdgeKind::Calls).is_empty());
        let local = run(
            "a.js",
            &format!("{import}function run() {{ const log = make(); log('x'); }}"),
        );
        assert_eq!(refs(&local, EdgeKind::Calls), [("run".into(), "make", None)]);
        let rust = run(
            "src/a.rs",
            "use crate::logger::log;\nfn run(log: fn()) { log(); helper(); }",
        );
        assert_eq!(refs(&rust, EdgeKind::Calls), [("run".into(), "helper", None)]);
    }

    #[test]
    fn let_without_known_type_ends_the_earlier_type() {
        let f = run(
            "src/a.rs",
            "struct A;\nimpl A { fn pool(&self) -> A { A } fn go(&self) {} }\n\
             fn f(a: A) { let a = a.pool(); a.go(); }\n\
             fn g(a: A) { let (a, _) = (A, A); a.go(); }\n\
             fn h(a: A) { let a = A::new(); a.go(); }",
        );
        let calls: Vec<(String, String, bool)> = f
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| {
                let from = match &r.source {
                    RefSource::Local(i) => f.nodes[*i].qualified_name.clone(),
                    RefSource::Named(n) => n.clone(),
                };
                (from, r.target.clone(), r.typed)
            })
            .collect();
        // The initializer of a `let` still sees the type its name had before it.
        assert_eq!(
            calls,
            [
                ("f".into(), "pool".into(), true),
                ("f".into(), "go".into(), false),
                ("g".into(), "go".into(), false),
                ("h".into(), "new".into(), false),
                ("h".into(), "go".into(), true),
            ]
        );
    }

    #[test]
    fn rust_impl_of_foreign_type_is_named() {
        let f = run("b.rs", "impl Display for Other { fn fmt(&self) {} }");
        assert_eq!(
            refs(&f, EdgeKind::Implements),
            [("?Other".into(), "Display", None)]
        );
        assert_eq!(defs(&f), [(NodeKind::Method, "Other::fmt")]);
    }

    #[test]
    fn duplicate_ids_get_suffix() {
        let f = run(
            "d.rs",
            "struct A; impl A { fn new() {} } impl A { fn new() {} }",
        );
        let ids: Vec<&str> = f.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["d.rs", "d.rs#A", "d.rs#A::new", "d.rs#A::new~2"]);
    }

    #[test]
    fn python_extraction() {
        let src = r#"import os, a.b as ab
from .pkg.mod import thing, other as o
class Base: pass
class C(Base, mixins.M):
    """Doc."""
    @staticmethod
    def m(self, x: int) -> int:
        helper(x)
        self.n()
        return os.path.join(x)
async def helper(x):
    return C()
"#;
        let f = run("pkg/__init__.py", src);
        use NodeKind::*;
        assert_eq!(f.nodes[0].name, "pkg");
        assert_eq!(
            defs(&f),
            [
                (Class, "Base"),
                (Class, "C"),
                (Method, "C.m"),
                (Function, "helper")
            ]
        );
        assert_eq!(sig(&f, "C"), "class C(Base, mixins.M)");
        assert_eq!(sig(&f, "C.m"), "def m(self, x: int) -> int");
        assert_eq!(sig(&f, "helper"), "async def helper(x)");
        let file = "pkg/__init__.py".to_string();
        assert_eq!(
            refs(&f, EdgeKind::Imports),
            [
                (file.clone(), "os", None),
                (file.clone(), "b", Some("a")),
                (file.clone(), "thing", Some("mod")),
                (file.clone(), "other", Some("mod")),
            ]
        );
        assert_eq!(
            refs(&f, EdgeKind::Inherits),
            [
                ("C".into(), "Base", None),
                ("C".into(), "M", Some("mixins"))
            ]
        );
        assert_eq!(
            refs(&f, EdgeKind::Calls),
            [
                ("C.m".into(), "helper", None),
                ("C.m".into(), "n", Some("C")),
                ("C.m".into(), "join", Some("path")),
                ("helper".into(), "C", None),
            ]
        );
    }

    #[test]
    fn typescript_extraction() {
        let src = r#"import { a, b as c } from "./util";
import * as ns from "lib";
import def from "../x";
export interface I extends J { m(x: number): string; }
export abstract class K extends Base implements I, L { m(x: number): string { return helper(x); } }
export function helper(x: number): string { return new K().m(x); }
export const arrow = (y: string): number => ns.fn(y);
type T = { a: number };
enum En { A }
export default class { run() { this.go(); } }
"#;
        let f = run("src/k.ts", src);
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Interface, "I"),
                (Method, "I.m"),
                (Class, "K"),
                (Method, "K.m"),
                (Function, "helper"),
                (Function, "arrow"),
                (Type, "T"),
                (Enum, "En"),
                (Class, "default"),
                (Method, "default.run"),
            ]
        );
        assert_eq!(
            sig(&f, "K"),
            "abstract class K extends Base implements I, L"
        );
        assert_eq!(sig(&f, "arrow"), "arrow = (y: string): number");
        assert_eq!(sig(&f, "helper"), "function helper(x: number): string");
        let file = "src/k.ts".to_string();
        assert_eq!(
            refs(&f, EdgeKind::Imports),
            [
                (file.clone(), "a", Some("util")),
                (file.clone(), "b", Some("util")),
                (file.clone(), "lib", None),
                (file.clone(), "default", Some("x")),
            ]
        );
        assert_eq!(
            refs(&f, EdgeKind::Inherits),
            [("I".into(), "J", None), ("K".into(), "Base", None)]
        );
        assert_eq!(
            refs(&f, EdgeKind::Implements),
            [("K".into(), "I", None), ("K".into(), "L", None)]
        );
        assert_eq!(
            refs(&f, EdgeKind::Calls),
            [
                ("K.m".into(), "helper", None),
                ("helper".into(), "m", None),
                ("helper".into(), "K", None),
                ("arrow".into(), "fn", Some("lib")),
                ("default.run".into(), "go", Some("default")),
            ]
        );
    }

    #[test]
    fn javascript_extraction() {
        let src = r#"import y from "./y.js";
class A extends B { constructor() { super(); this.f(); } f() { g(); } }
function g() { return new A(); }
const h = function () { g(); };
"#;
        let f = run("a.js", src);
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Class, "A"),
                (Method, "A.constructor"),
                (Method, "A.f"),
                (Function, "g"),
                (Function, "h"),
            ]
        );
        assert_eq!(
            refs(&f, EdgeKind::Imports),
            [("a.js".into(), "default", Some("y"))]
        );
        assert_eq!(refs(&f, EdgeKind::Inherits), [("A".into(), "B", None)]);
        assert_eq!(
            refs(&f, EdgeKind::Calls),
            [
                ("A.constructor".into(), "f", Some("A")),
                ("A.f".into(), "g", None),
                ("g".into(), "A", None),
                ("h".into(), "g", None),
            ]
        );
    }

    /// Calls and uses as `from kind target`, sorted.
    fn links(f: &FileFacts) -> Vec<String> {
        let mut out: Vec<String> = [EdgeKind::Calls, EdgeKind::Uses]
            .into_iter()
            .flat_map(|k| {
                refs(f, k).into_iter().map(move |(from, to, hint)| {
                    let hint = hint.map(|h| format!("{h}/")).unwrap_or_default();
                    format!("{from} {} {hint}{to}", k.as_str())
                })
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn rust_constants_macros_and_values() {
        let f = run(
            "r.rs",
            r#"const LIMIT: u8 = 3;
const _: () = ();
static TABLE: [fn(); 1] = [
    go,
];
macro_rules! wrap { ($a:expr) => { inner($a) }; }
struct A;
impl A { const NN: u8 = LIMIT; fn m(&self) { check!(self.k(1), a.b(2), x::y(3), Self::NN); } }
#[cfg(all(test, unix))]
fn t(id: u8) {
    const HIDDEN: u8 = 1;
    let run = 1;
    wrap!(LIMIT);
    each(load, util::save, Self::k, id, run, |z| f(z));
    S { cb: load };
    match id { LIMIT => {} other => f(other) }
}
"#,
        );
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Const, "LIMIT"),
                (Const, "TABLE"),
                (Macro, "wrap!"),
                (Struct, "A"),
                (Const, "A::NN"),
                (Method, "A::m"),
                (Function, "t"),
            ]
        );
        assert_eq!(sig(&f, "LIMIT"), "const LIMIT: u8 = 3");
        assert_eq!(sig(&f, "TABLE"), "static TABLE: [fn(); 1]");
        assert_eq!(sig(&f, "wrap!"), "macro_rules! wrap");
        assert_eq!(
            links(&f),
            [
                "A::NN uses LIMIT",
                "A::m calls A/k",
                "A::m calls a/b",
                "A::m calls check!",
                "A::m calls x/y",
                "A::m uses A/NN",
                "TABLE uses go",
                "t calls each",
                "t calls f",
                "t calls f",
                "t calls wrap!",
                "t uses LIMIT",
                "t uses k",
                "t uses load",
                "t uses util/save",
                "wrap! calls inner",
            ]
        );
    }

    #[test]
    fn tsx_components_constants_and_values() {
        let f = run(
            "c.tsx",
            r#"import * as Ui from "./ui";
export const LIMIT = 3;
const Memo = memo(function Inner() {
  return 1;
});
const { a } = b;
let count = 0;
class K { static #n = 1; h = () => { this.g(); }; }
export function Page({ onClose, items }) {
  const Local = items.x;
  const save = () => {};
  on("x", handler, this.bound, user.name, onClose);
  use({ load, k: LIMIT });
  return <Ui.Card onClick={save} max={LIMIT}><Memo/><Local/><div/></Ui.Card>;
}
"#,
        );
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Const, "LIMIT"),
                (Const, "Memo"),
                (Class, "K"),
                (Method, "K.h"),
                (Function, "Page"),
                (Function, "Page.save"),
            ]
        );
        assert_eq!(sig(&f, "LIMIT"), "LIMIT = 3");
        assert_eq!(sig(&f, "Memo"), "Memo");
        assert_eq!(
            links(&f),
            [
                "K.h calls K/g",
                "Memo calls memo",
                "Page calls Memo",
                "Page calls on",
                "Page calls ui/Card",
                "Page calls use",
                "Page uses LIMIT",
                "Page uses bound",
                "Page uses handler",
                "Page uses load",
                "Page uses save",
            ]
        );
    }

    #[test]
    fn python_constants_and_values() {
        let f = run(
            "p.py",
            "import util\nLIMIT = 3\nname = 1\n\
             class C:\n    def m(self, cb, *rest):\n        LOCAL = 1\n        for x in rest:\n\
             \x20           each(run, cb, x, key=load, n=LIMIT, m=LOCAL)\n\
             \x20       Thread(target=self.go, args=util.work)\n\
             @wraps\ndef f(): pass\n",
        );
        use NodeKind::*;
        assert_eq!(
            defs(&f),
            [
                (Const, "LIMIT"),
                (Class, "C"),
                (Method, "C.m"),
                (Function, "f")
            ]
        );
        assert_eq!(
            links(&f),
            [
                "C.m calls Thread",
                "C.m calls each",
                "C.m uses C/go",
                "C.m uses LIMIT",
                "C.m uses load",
                "C.m uses run",
                "C.m uses util/work",
                "p.py uses wraps",
            ]
        );
    }

    #[test]
    fn hashes_track_content() {
        let a = run("a.rs", "fn f() { 1; }\nfn g() {}");
        let b = run("a.rs", "fn f() { 2; }\nfn g() {}");
        assert_ne!(a.nodes[1].hash, b.nodes[1].hash);
        assert_eq!(a.nodes[2].hash, b.nodes[2].hash);
        assert_ne!(a.nodes[0].hash, b.nodes[0].hash);
    }

    #[test]
    fn signature_is_bounded() {
        let long = format!("fn f({}) {{}}", "a: u8, ".repeat(100));
        let s = &run("a.rs", &long).nodes[1].signature;
        assert!(s.ends_with("...") && s.chars().count() == MAX_SIGNATURE_CHARS + 3);
    }

    #[test]
    fn member_flag_marks_value_receivers_only() {
        let f = run(
            "m.rs",
            "struct A; impl A { fn go(&self, x: B) { x.save(); self.step(); A::new(); run(); } }\n\
             struct C(Base);",
        );
        let calls: Vec<(&str, bool)> = f
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| (r.target.as_str(), r.member))
            .collect();
        assert_eq!(
            calls,
            [
                ("save", true),
                ("step", false),
                ("new", false),
                ("run", false)
            ]
        );
        let py = run("c.py", "class C(mixins.M):\n    pass\n");
        assert!(py.refs.iter().all(|r| !r.member));
    }
}
