//! Per-file symbol and reference extraction over tree-sitter syntax trees.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use tree_sitter::Node as Ts;

use crate::imports::{self, Bindings, Export, Imports};
use crate::jsconfig::JsAliases;
use crate::lang::{Engine, Lang, LanguageRegistry};
use crate::model::{EdgeKind, MAX_NAME_BYTES, MAX_PATH_BYTES, Node, NodeKind};
use crate::outline::{self, Outline, Parsed, Tree};
use crate::scan::Stamp;
use crate::values::{Frame, Values, is_constant_name};

const MAX_SIGNATURE_CHARS: usize = 240;
/// Generic bounds followed from one annotation: they can form a cycle.
const MAX_BOUND_HOPS: usize = 8;

/// Where a reference starts: a node of the same file, or a type named in a
/// Rust `impl` block whose definition lives elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefSource {
    Local(usize),
    Named(String),
}

/// An unresolved reference. `hint` is the last segment of the receiver or
/// module path (`auth` in `auth::verify`), used to disambiguate targets.
/// `member` marks a value receiver (`x.save()`) that may be an untyped local,
/// as opposed to a path (`a::b`) or `self`/`this`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// `hint` is the inferred type of the receiver, trusted as-is (Rust, and
    /// class fields in JavaScript, where `module` is what the type comes from).
    pub typed: bool,
    /// Field names followed from the type named by `hint` before looking up
    /// `target`, for member chains such as `this.pt.volumes.open()`.
    pub via: Vec<String>,
}

/// A type name written in a JS/TS file, rewritten through that file's imports
/// like a typed reference so resolution can find it from another file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldType {
    pub name: String,
    pub module: Option<String>,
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
    /// JS/TS class name -> field name -> declared type.
    pub fields: BTreeMap<String, BTreeMap<String, FieldType>>,
    /// JS/TS type alias name -> the type it stands for, rewritten through imports.
    pub aliases: BTreeMap<String, FieldType>,
    /// Disk state the file was read at, when known.
    pub stamp: Option<Stamp>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) hint: Option<String>,
    pub(crate) member: bool,
    pub(crate) typed: bool,
    pub(crate) via: Vec<String>,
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
            via: self.via,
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
    Bind {
        name: String,
        ty: String,
    },
}

pub(crate) struct Scope {
    pub(crate) node: usize,
    lang: Lang,
    prefix: String,
    /// Enclosing type name, substituted for `self`/`this` receivers.
    pub(crate) owner: Option<String>,
    in_type: bool,
    /// Inside a function body, where names are variables.
    pub(crate) local: bool,
    pub(crate) parent: Option<usize>,
    /// Rust local variable types, filled as parameters and `let`s are visited.
    types: Rc<HashMap<String, String>>,
    /// Fields of Rust structs and JavaScript classes: type name -> field -> type name.
    fields: Rc<HashMap<String, HashMap<String, String>>>,
}

/// Drops repeated references, keeping the first of each. Resolution builds a set
/// of edges, so a repeat only costs memory and index size.
fn dedup_refs(refs: &mut Vec<RawRef>) {
    let mut seen = HashSet::with_capacity(refs.len());
    let first: Vec<bool> = refs.iter().map(|r| seen.insert(r)).collect();
    let mut first = first.into_iter();
    refs.retain(|_| first.next() == Some(true));
    refs.shrink_to_fit();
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
        fields: BTreeMap::new(),
        aliases: BTreeMap::new(),
        stamp: None,
    };
    let mut bindings = Bindings::default();
    let mut seen: HashMap<String, u32> = HashMap::new();
    let fields = Rc::new(match lang {
        Lang::RUST => rust_fields(&tree, src),
        Lang::PYTHON => HashMap::new(),
        _ => js_fields(&tree, src),
    });
    let module_types = if is_js(lang) {
        js_module_types(&tree, src)
    } else {
        HashMap::new()
    };
    let mut scopes = vec![Scope {
        node: 0,
        lang,
        prefix: String::new(),
        owner: None,
        in_type: false,
        local: false,
        parent: None,
        types: Rc::new(module_types),
        fields,
    }];
    // Single cursor walk in preorder, no recursion (minified JS nests deeply).
    // `frames` holds the ancestors of the current node.
    let mut cursor = tree.walk();
    let mut frames: Vec<Frame> = Vec::new();
    let mut values = Values::default();

    loop {
        let n = cursor.node();
        let s = frames.last().map_or(0, |f| f.scope);
        let at = cursor.field_name();
        let mut inner = s;
        let mut descend = true;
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
            }) if name.len() <= MAX_NAME_BYTES
                && bounded_join(&scopes[s].prefix, sep, &name).is_some() =>
            {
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
                let types = if is_js(lang) {
                    Rc::clone(&parent.types)
                } else {
                    Rc::new(HashMap::new())
                };
                scopes.push(Scope {
                    node: idx,
                    lang,
                    prefix: qualified,
                    owner,
                    in_type: kind.is_type_scope(),
                    local,
                    parent: Some(s),
                    types,
                    fields,
                });
                inner = scopes.len() - 1;
            }
            // Too long to name what it holds, which then stays with the enclosing scope.
            Some(Item::Def { .. }) => {}
            Some(Item::Impl { ty, tr })
                if ty.len() <= MAX_NAME_BYTES
                    && bounded_join(&scopes[s].prefix, sep, &ty).is_some() =>
            {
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
                let types = if is_js(lang) {
                    Rc::clone(&parent.types)
                } else {
                    Rc::new(HashMap::new())
                };
                scopes.push(Scope {
                    node: local.unwrap_or(parent.node),
                    lang,
                    prefix: join(&parent.prefix, sep, &ty),
                    owner: Some(ty),
                    in_type: true,
                    local: parent.local,
                    parent: Some(s),
                    types,
                    fields,
                });
                inner = scopes.len() - 1;
            }
            Some(Item::Impl { .. }) => {}
            Some(Item::Call(t)) => facts
                .refs
                .push(t.into_ref(RefSource::Local(scopes[s].node), EdgeKind::Calls)),
            Some(Item::Bind { name, ty }) => {
                if scopes[s].local || is_js(lang) {
                    Rc::make_mut(&mut scopes[s].types).insert(name, ty);
                }
            }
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
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                let found = values.finish(&scopes);
                facts.refs.extend(
                    found.map(|(s, kind, t)| t.into_ref(RefSource::Local(scopes[s].node), kind)),
                );
                bindings.apply(lang, &facts.nodes, &mut facts.refs);
                // `f(user.name)` reads a property unless `user` is an import.
                facts.refs.retain(|r| r.kind != EdgeKind::Uses || !r.member);
                dedup_refs(&mut facts.refs);
                imports::link_exports(&bindings, &mut facts.exports);
                facts.exports.sort();
                facts.exports.dedup();
                if is_js(lang) {
                    facts.fields = bindings.normalized_types(&facts.nodes, &scopes[0].fields);
                    let raw = js_aliases(&tree, src);
                    facts.aliases = bindings.normalized_aliases(&facts.nodes, &raw);
                }
                return Some(facts);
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

/// [`join`], unless the result passes [`MAX_PATH_BYTES`].
pub(crate) fn bounded_join(prefix: &str, sep: &str, name: &str) -> Option<String> {
    (prefix.len() + sep.len() + name.len() <= MAX_PATH_BYTES).then(|| join(prefix, sep, name))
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
    let (hint, via) = match inferred {
        Some(path) => (Some(path.base), path.fields),
        None => (recv.and_then(|r| receiver(r, src, scope)), Vec::new()),
    };
    Some(Target {
        name: text(name, src).to_owned(),
        hint,
        member,
        typed,
        via,
    })
}

/// Base types are named through modules (`mixins.M`, `ns.Base`), never through locals.
fn heritage_of(f: Ts, src: &str, scope: &Scope) -> Option<Target> {
    target_of(f, src, scope).map(|t| Target {
        member: false,
        typed: false,
        via: Vec::new(),
        ..t
    })
}

/// A type whose fields are read one after another.
struct TypePath {
    base: String,
    fields: Vec<String>,
}

impl TypePath {
    fn plain(base: String) -> Self {
        Self {
            base,
            fields: Vec::new(),
        }
    }
}

fn is_js(lang: Lang) -> bool {
    lang == Lang::JAVASCRIPT || lang == Lang::TYPESCRIPT || lang == Lang::TSX
}

/// Type of a value expression: a field of a known type or a typed local.
/// Field names left after the base type are followed across files at resolution.
fn expr_type(n: Ts, src: &str, scope: &Scope) -> Option<TypePath> {
    match n.kind() {
        "self" | "Self" | "this" => scope.owner.clone().map(TypePath::plain),
        "identifier" => scope.types.get(text(n, src)).cloned().map(TypePath::plain),
        "member_expression" => {
            let mut path = expr_type(field(n, "object")?, src, scope)?;
            let name = text(field(n, "property")?, src);
            if path.fields.is_empty() {
                if let Some(ty) = scope.fields.get(&path.base).and_then(|f| f.get(name)) {
                    return Some(TypePath::plain(ty.clone()));
                }
                if !is_js(scope.lang) {
                    return None;
                }
            }
            path.fields.push(short(name)?);
            Some(path)
        }
        "field_expression" => {
            let path = expr_type(field(n, "value")?, src, scope)?;
            let owner = if path.base == "Self" {
                scope.owner.as_deref()?
            } else {
                path.base.as_str()
            };
            let name = text(field(n, "field")?, src);
            scope
                .fields
                .get(owner)?
                .get(name)
                .cloned()
                .map(TypePath::plain)
        }
        "generic_function" => field(n, "function").and_then(|f| expr_type(f, src, scope)),
        "parenthesized_expression" | "non_null_expression" if is_js(scope.lang) => {
            expr_type(named_children(n).first().copied()?, src, scope)
        }
        "as_expression" => js_type(named_children(n).last().copied()?, src).map(TypePath::plain),
        "new_expression" => js_new_type(n, src).map(TypePath::plain),
        "string" | "template_string" if is_js(scope.lang) => Some(TypePath::plain("string".into())),
        "array" if is_js(scope.lang) => Some(TypePath::plain("Array".into())),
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
        s => short(s),
    }
}

/// `name` when it is short enough to be copied around.
fn short(name: &str) -> Option<String> {
    (name.len() <= MAX_NAME_BYTES).then(|| name.to_owned())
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
                name: pattern_name(pattern, src)?,
                ty,
            });
        }
        "let_declaration" => {
            let pattern = field(n, "pattern")?;
            let name = pattern_name(pattern, src)?;
            let ty = match field(n, "type") {
                Some(t) => type_name(t, src)?,
                None => constructor_type(field(n, "value")?, src, scope)?,
            };
            let ty = if ty == "Self" {
                scope.owner.clone()?
            } else {
                ty
            };
            return Some(Item::Bind { name, ty });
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

/// Last segment of a Rust type annotation.
fn type_name(n: Ts, src: &str) -> Option<String> {
    match n.kind() {
        "type_identifier" | "primitive_type" => short(text(n, src)),
        "scoped_type_identifier" | "scoped_identifier" => {
            field(n, "name").and_then(|name| short(text(name, src)))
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

/// Field types of every class in a JavaScript or TypeScript file: what a field or
/// constructor property declares, else the one class it is assigned an instance of.
fn js_fields(tree: &tree_sitter::Tree, src: &str) -> HashMap<String, HashMap<String, String>> {
    let mut declared: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut assigned: HashMap<(String, String), Option<String>> = HashMap::new();
    // Classes around the cursor, with their depth.
    let mut classes: Vec<(usize, String)> = Vec::new();
    let mut depth = 0;
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        while classes.last().is_some_and(|(d, _)| *d >= depth) {
            classes.pop();
        }
        if matches!(
            n.kind(),
            "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "interface_declaration"
                | "type_alias_declaration"
        ) {
            let name = field(n, "name").map_or("default", |name| text(name, src));
            classes.push((depth, name.to_owned()));
        } else if let Some((_, class)) = classes.last() {
            // `orders: { get(): Order }`: the nested members are recorded on the type itself.
            let nested = (n.kind() == "property_signature")
                .then(|| field(n, "type")?.named_child(0))
                .flatten()
                .is_some_and(|t| t.kind() == "object_type");
            if nested {
                if let Some(name) = field(n, "name") {
                    let fields = declared.entry(class.clone()).or_default();
                    fields.insert(text(name, src).to_owned(), class.clone());
                }
            } else if let Some((name, annotated, ty)) = js_field(n, src) {
                let name = text(name, src).to_owned();
                if annotated {
                    declared.entry(class.clone()).or_default().insert(name, ty);
                } else {
                    assigned
                        .entry((class.clone(), name))
                        .and_modify(|seen| {
                            if seen.as_ref() != Some(&ty) {
                                *seen = None;
                            }
                        })
                        .or_insert(Some(ty.clone()));
                }
            }
        }
        if cursor.goto_first_child() {
            depth += 1;
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                for ((class, name), ty) in assigned {
                    if let Some(ty) = ty {
                        let fields = declared.entry(class).or_default();
                        fields.entry(name).or_insert(ty);
                    }
                }
                return declared;
            }
            depth -= 1;
        }
    }
}

/// Name and type of the class field `n` declares or assigns, and whether the type is annotated.
fn js_field<'t>(n: Ts<'t>, src: &str) -> Option<(Ts<'t>, bool, String)> {
    let (name, value) = match n.kind() {
        "public_field_definition" | "field_definition" => (
            field(n, "name").or_else(|| field(n, "property"))?,
            field(n, "value"),
        ),
        // Not those of an object type nested in a field.
        "property_signature" => {
            n.parent().filter(|p| {
                p.kind() == "interface_body"
                    || p.kind() == "object_type"
                        && p.parent()
                            .is_some_and(|a| a.kind() == "type_alias_declaration")
            })?;
            (field(n, "name")?, None)
        }
        // `constructor(private client: Client)` declares a field.
        "required_parameter" | "optional_parameter" => {
            let mut cursor = n.walk();
            n.children(&mut cursor)
                .any(|c| matches!(c.kind(), "accessibility_modifier" | "readonly"))
                .then_some((field(n, "pattern")?, None))?
        }
        "assignment_expression" => {
            let left = field(n, "left").filter(|l| l.kind() == "member_expression")?;
            field(left, "object").filter(|o| o.kind() == "this")?;
            (field(left, "property")?, field(n, "right"))
        }
        _ => return None,
    };
    if let Some(ty) = field(n, "type").and_then(|t| js_type(t, src)) {
        return Some((name, true, ty));
    }
    let class = field(
        value.filter(|v| v.kind() == "new_expression")?,
        "constructor",
    )?;
    let class = (class.kind() == "identifier").then(|| short(text(class, src)))??;
    Some((name, false, class))
}

/// The one named type of an annotation, `null` and `undefined` aside.
fn js_type(n: Ts, src: &str) -> Option<String> {
    bounded_js_type(n, src, MAX_BOUND_HOPS)
}

fn bounded_js_type(n: Ts, src: &str, hops: usize) -> Option<String> {
    let inner = |n: Ts| bounded_js_type(n, src, hops);
    match n.kind() {
        "type_identifier" => match js_type_parameter(n, src) {
            // `T extends Base` has the members of `Base`.
            Some(parameter) => {
                let bound = field(parameter, "constraint")?;
                let base = named_children(bound).first().copied()?;
                bounded_js_type(base, src, hops.checked_sub(1)?)
            }
            None => short(text(n, src)),
        },
        "generic_type" => {
            let name = field(n, "name")?;
            let argument = || {
                let arguments = field(n, "type_arguments")?;
                named_children(arguments).first().copied()
            };
            match text(name, src) {
                // These keep the members of their first argument.
                "Pick" | "Omit" | "Partial" | "Required" | "Readonly" | "NonNullable"
                | "Awaited" => inner(argument()?),
                // The functions nested in a factory stand for the members of its result.
                "ReturnType" => {
                    let query = argument().filter(|a| a.kind() == "type_query")?;
                    let factory = named_children(query).first().copied()?;
                    (factory.kind() == "identifier").then(|| short(text(factory, src)))?
                }
                _ => inner(name),
            }
        }
        "predefined_type" => {
            matches!(text(n, src), "string" | "number" | "boolean").then(|| text(n, src).to_owned())
        }
        "array_type" | "tuple_type" => Some("Array".to_owned()),
        "parenthesized_type" => inner(named_children(n).first().copied()?),
        // A qualified name is never a generic parameter.
        "nested_type_identifier" => short(text(field(n, "name")?, src)),
        "type_annotation" | "union_type" => {
            let mut types = named_children(n)
                .into_iter()
                .filter(|t| !matches!(text(*t, src), "null" | "undefined"));
            let one = types.next()?;
            types.next().is_none().then(|| inner(one))?
        }
        _ => None,
    }
}

/// Declaration of the generic parameter `n` names, looked up outwards.
fn js_type_parameter<'t>(n: Ts<'t>, src: &str) -> Option<Ts<'t>> {
    let mut at = n.parent();
    while let Some(p) = at {
        let found = field(p, "type_parameters").and_then(|list| {
            named_children(list).into_iter().find(|t| {
                t.kind() == "type_parameter"
                    && field(*t, "name").is_some_and(|name| text(name, src) == text(n, src))
            })
        });
        if found.is_some() {
            return found;
        }
        at = p.parent();
    }
    None
}

/// The class an expression instantiates with `new Class()`, when it is a plain name.
fn js_new_type(value: Ts, src: &str) -> Option<String> {
    if value.kind() != "new_expression" {
        return None;
    }
    let ctor = field(value, "constructor")?;
    (ctor.kind() == "identifier")
        .then(|| short(text(ctor, src)))
        .flatten()
}

/// Declared type of a JavaScript variable declarator, from its annotation or
/// the one class it constructs.
fn js_var_type(n: Ts, src: &str) -> Option<String> {
    field(n, "type")
        .and_then(|t| js_type(t, src))
        .or_else(|| field(n, "value").and_then(|v| js_new_type(v, src)))
}

fn js_param_name(n: Ts, src: &str) -> Option<String> {
    let pattern = field(n, "pattern")?;
    match pattern.kind() {
        "identifier" => short(text(pattern, src)),
        "assignment_pattern" => {
            let left = field(pattern, "left")?;
            (left.kind() == "identifier").then(|| short(text(left, src)))?
        }
        _ => None,
    }
}

/// Types of variables declared directly at the top level of a JavaScript file.
fn js_module_types(tree: &tree_sitter::Tree, src: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if n.kind() == "variable_declarator" && is_module_declaration(n) {
            if let Some(name) = field(n, "name").filter(|name| name.kind() == "identifier") {
                if let Some(ty) = js_var_type(n, src) {
                    if name.byte_range().len() <= MAX_NAME_BYTES {
                        out.insert(text(name, src).to_owned(), ty);
                    }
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

fn is_module_declaration(n: Ts) -> bool {
    let mut current = n.parent();
    while let Some(p) = current {
        match p.kind() {
            "program" => return true,
            "lexical_declaration" | "variable_declaration" | "export_statement" => {
                current = p.parent();
            }
            _ => return false,
        }
    }
    false
}

/// Raw target names of `type Alias = Target` declarations.
fn js_aliases(tree: &tree_sitter::Tree, src: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut cursor = tree.walk();
    loop {
        let n = cursor.node();
        if n.kind() == "type_alias_declaration" {
            if let (Some(name), Some(value)) = (field(n, "name"), field(n, "value")) {
                let name = text(name, src);
                if name.len() <= MAX_NAME_BYTES {
                    if let Some(ty) = js_type(value, src) {
                        out.insert(name.to_owned(), ty);
                    }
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
        "variable_declarator" => {
            let name = field(n, "name")?;
            if name.kind() != "identifier" {
                return None;
            }
            let value = field(n, "value");
            if value.is_some_and(|v| {
                matches!(
                    v.kind(),
                    "arrow_function" | "function_expression" | "generator_function"
                )
            }) {
                return Some(Item::Def {
                    kind: NodeKind::Function,
                    name: text(name, src).to_owned(),
                    body_start: value.and_then(|v| field(v, "body")).map(|b| b.start_byte()),
                    heritage: Vec::new(),
                });
            }
            if is_top_level_const(frames, src) {
                return value.and_then(|v| constant(n, text(name, src), Some(v)));
            }
            return js_var_type(n, src).map(|ty| Item::Bind {
                name: text(name, src).to_owned(),
                ty,
            });
        }
        "public_field_definition" | "field_definition" => {
            let value = field(n, "value")?;
            let name = field(n, "name").or_else(|| field(n, "property"))?;
            let named = matches!(
                name.kind(),
                "identifier" | "property_identifier" | "private_property_identifier"
            );
            if !named
                || !matches!(
                    value.kind(),
                    "arrow_function" | "function_expression" | "generator_function"
                )
            {
                return None;
            }
            return Some(Item::Def {
                kind: NodeKind::Function,
                name: text(name, src).to_owned(),
                body_start: field(value, "body").map(|b| b.start_byte()),
                heritage: Vec::new(),
            });
        }
        "required_parameter" | "optional_parameter" => {
            let name = js_param_name(n, src)?;
            let ty = field(n, "type")
                .and_then(|t| js_type(t, src))
                .or_else(|| field(n, "value").and_then(|v| js_new_type(v, src)))?;
            return Some(Item::Bind { name, ty });
        }
        "assignment_pattern" => {
            let left = field(n, "left").filter(|l| l.kind() == "identifier")?;
            let ty = js_new_type(field(n, "right")?, src)?;
            return Some(Item::Bind {
                name: text(left, src).to_owned(),
                ty,
            });
        }
        "call_expression" => {
            let mut callee = field(n, "function")?;
            // The grammar reads `await f<T>()` as a call of `await f`.
            if callee.kind() == "await_expression" {
                callee = callee.named_child(0)?;
            }
            return target_of(callee, src, scope).map(Item::Call);
        }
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

    #[test]
    fn repeated_references_are_kept_once() {
        let f = run("a.rs", "fn f() { g(); g(); g(); }\nfn h() { g(); }\n");
        let calls: Vec<String> = refs(&f, EdgeKind::Calls).into_iter().map(|c| c.0).collect();
        assert_eq!(calls, ["f", "h"]);
    }

    #[test]
    fn cyclic_generic_bounds_do_not_recurse_forever() {
        for src in [
            "const f = <Fields extends a.Fields>(x: Fields) => x.g();",
            "function f<A extends B, B extends A>(x: A) { x.g(); }",
            "function f<T extends Partial<T>>(x: T) { x.g(); }",
        ] {
            run("a.ts", src);
        }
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
export const waits = async () => await helper<T>(1);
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
                (Function, "waits"),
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
                ("helper".into(), "m", Some("K")),
                ("helper".into(), "K", None),
                ("arrow".into(), "fn", Some("lib")),
                ("waits".into(), "helper", None),
                ("default.run".into(), "go", Some("default")),
            ]
        );
    }

    #[test]
    fn typescript_binding_alias_and_field_types() {
        let src = r#"import { Platinum } from "./sdk";
import { Client as Api } from "@demo/api";
type Client = Platinum;
type Other = Api;
export class Store {
  private pt: Client;
  private api?: Other | null;
  load(client: Api) {
    const local = new Client();
    const direct = new Platinum();
    local.open();
    direct.open();
    this.pt.open();
    client.fetch();
    this.api?.fetch();
    local.close();
  }
}
"#;
        let f = run("src/store.ts", src);
        assert_eq!(
            f.aliases.get("Client"),
            Some(&FieldType {
                name: "Platinum".into(),
                module: Some("/src/sdk".into()),
            })
        );
        assert_eq!(
            f.aliases.get("Other"),
            Some(&FieldType {
                name: "Client".into(),
                module: Some("demo/api".into()),
            })
        );
        let fields = f.fields.get("Store").unwrap();
        assert_eq!(
            fields.get("pt"),
            Some(&FieldType {
                name: "Client".into(),
                module: None,
            })
        );
        assert_eq!(
            fields.get("api"),
            Some(&FieldType {
                name: "Other".into(),
                module: None,
            })
        );
        let calls: Vec<(&str, Option<&str>, Option<&str>, bool)> = f
            .refs
            .iter()
            .filter(|r| r.kind == EdgeKind::Calls)
            .map(|r| {
                (
                    r.target.as_str(),
                    r.hint.as_deref(),
                    r.module.as_deref(),
                    r.typed,
                )
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("Client", None, None, false),
                ("Platinum", Some("sdk"), Some("/src/sdk"), false),
                ("open", Some("Client"), None, true),
                ("open", Some("Platinum"), Some("/src/sdk"), true),
                ("fetch", Some("Client"), Some("demo/api"), true),
                ("fetch", Some("Other"), None, true),
                ("close", Some("Client"), None, true),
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

    #[test]
    fn a_name_past_the_limit_is_left_out_not_cut() {
        let fits = "é".repeat(MAX_NAME_BYTES / 2);
        let long = format!("{fits}é");
        let src = format!("mod {long} {{ fn a() {{}} }}\nmod {fits} {{ fn b() {{}} }}");
        let f = run("a.rs", &src);
        let inner = format!("{fits}::b");
        assert_eq!(
            defs(&f),
            [
                (NodeKind::Function, "a"),
                (NodeKind::Module, fits.as_str()),
                (NodeKind::Function, inner.as_str()),
            ]
        );
    }

    #[test]
    fn nesting_cannot_grow_a_qualified_name_past_the_limit() {
        let m = "m".repeat(150);
        let open = format!("mod {m} {{ ").repeat(8);
        let f = run("a.rs", &format!("{open}fn deep() {{}}{}", " }".repeat(8)));
        assert_eq!(f.nodes.len(), 1 + 3 + 1);
        assert!(
            f.nodes[1..]
                .iter()
                .all(|n| n.qualified_name.len() <= MAX_PATH_BYTES)
        );
    }

    #[test]
    fn no_language_copies_an_oversized_name() {
        let n = "n".repeat(MAX_PATH_BYTES + 1);
        for (path, src) in [
            ("a.rs", "mod N { fn a() {} }"),
            ("a.rs", "impl N { fn a(&self) { self.b(); } }"),
            ("a.rs", "fn a(x: N) { x.b(); x.c(); }"),
            ("a.py", "from N.m import b, c\ndef a():\n    b()\n    c()\n"),
            ("a.py", "import N.m as x\ndef a():\n    x.b()\n    x.c()\n"),
            ("a.ts", "class N { a() { this.b(); } }"),
            (
                "a.ts",
                "import { b, c } from 'N';\nfunction a() { b(); c(); }",
            ),
            (
                "a.ts",
                "import { N as b } from './m';\nfunction a() { b(); }",
            ),
            (
                "a.ts",
                "import { T } from './m';\nclass C { a(v: T) { v.N.b(); } }",
            ),
            (
                "a.ts",
                "import { T } from './m';\ntype N = T;\nclass C { a(v: N) { v.b(); } }",
            ),
            (
                "a.go",
                "package p\nimport x \"example.com/N\"\nfunc a() { x.B() }\n",
            ),
            ("A.java", "import p.N.B;\nclass A { void a() { B.b(); } }"),
            ("a.dart", "extension on N { void a() { this.b(); } }"),
        ] {
            let f = run(path, &src.replace('N', &n));
            let nodes = f.nodes[1..]
                .iter()
                .flat_map(|x| [x.name.len(), x.qualified_name.len()]);
            // An import names its target once; only what it is called through is copied.
            let refs = f.refs.iter().flat_map(|r| {
                let target = (r.kind != EdgeKind::Imports).then_some(&r.target);
                [target, r.hint.as_ref(), r.module.as_ref()]
                    .into_iter()
                    .flatten()
                    .chain(r.via.iter())
                    .map(String::len)
            });
            let types = f
                .fields
                .iter()
                .flat_map(|(class, members)| {
                    std::iter::once(class.len()).chain(members.iter().flat_map(|(field, ft)| {
                        [
                            field.len(),
                            ft.name.len(),
                            ft.module.as_ref().map_or(0, String::len),
                        ]
                    }))
                })
                .chain(f.aliases.iter().flat_map(|(name, ft)| {
                    [
                        name.len(),
                        ft.name.len(),
                        ft.module.as_ref().map_or(0, String::len),
                    ]
                }));
            assert!(
                nodes
                    .chain(refs)
                    .chain(types)
                    .all(|len| len <= MAX_PATH_BYTES),
                "{path}: {src}"
            );
            assert!(f.nodes[1..].iter().any(|x| x.name == "a"), "{path}: {src}");
        }
    }
}
