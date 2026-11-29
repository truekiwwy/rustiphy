//! Per-file symbol and reference extraction over tree-sitter syntax trees.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tree_sitter::Node as Ts;

use crate::lang::Lang;
use crate::model::{EdgeKind, Node, NodeKind};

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
    pub member: bool,
}

/// Everything extracted from one file. `nodes[0]` is the file node and
/// `contains` holds `(parent, child)` indices into `nodes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub path: String,
    pub lang: Lang,
    pub nodes: Vec<Node>,
    pub contains: Vec<(usize, usize)>,
    pub refs: Vec<RawRef>,
}

struct Target {
    name: String,
    hint: Option<String>,
    member: bool,
}

impl Target {
    fn path(name: &str, hint: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            hint,
            member: false,
        }
    }

    fn into_ref(self, source: RefSource, kind: EdgeKind) -> RawRef {
        RawRef {
            source,
            kind,
            target: self.name,
            hint: self.hint,
            member: self.member,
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
    Imports(Vec<Target>),
}

struct Scope {
    node: usize,
    prefix: String,
    /// Enclosing type name, substituted for `self`/`this` receivers.
    owner: Option<String>,
    in_type: bool,
}

/// Extracts definitions and references from `src`. `path` must be the
/// root-relative `/`-separated path. Returns `None` if parsing fails.
pub fn extract(path: &str, lang: Lang, src: &str) -> Option<FileFacts> {
    let tree = lang.parse(src)?;
    let sep = if lang == Lang::Rust { "::" } else { "." };
    let mut facts = FileFacts {
        path: path.to_owned(),
        lang,
        nodes: vec![Node {
            id: path.to_owned(),
            kind: NodeKind::File,
            name: module_name(path),
            qualified_name: path.to_owned(),
            path: path.to_owned(),
            start_line: 1,
            end_line: src.lines().count().max(1) as u32,
            signature: String::new(),
            hash: hash(src),
        }],
        contains: Vec::new(),
        refs: Vec::new(),
    };
    let mut seen: HashMap<String, u32> = HashMap::new();
    let mut scopes = vec![Scope {
        node: 0,
        prefix: String::new(),
        owner: None,
        in_type: false,
    }];
    // Single cursor walk in preorder, no recursion (minified JS nests deeply).
    // `depth_scope[d]` is the scope of the nodes at depth `d` on the current path.
    let mut cursor = tree.walk();
    let mut depth_scope = vec![0usize];

    loop {
        let n = cursor.node();
        let s = *depth_scope.last().expect("root scope");
        let mut inner = s;
        let mut descend = true;
        let item = if n.is_named() {
            classify(lang, n, src, &scopes[s])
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
                scopes.push(Scope {
                    node: idx,
                    prefix: qualified,
                    owner,
                    in_type: kind.is_type_scope(),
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
                scopes.push(Scope {
                    node: local.unwrap_or(parent.node),
                    prefix: join(&parent.prefix, sep, &ty),
                    owner: Some(ty),
                    in_type: true,
                });
                inner = scopes.len() - 1;
            }
            Some(Item::Call(t)) => facts
                .refs
                .push(t.into_ref(RefSource::Local(scopes[s].node), EdgeKind::Calls)),
            Some(Item::Imports(list)) => {
                let source = scopes[s].node;
                facts.refs.extend(
                    list.into_iter()
                        .map(|t| t.into_ref(RefSource::Local(source), EdgeKind::Imports)),
                );
                descend = false;
            }
            None => {}
        }
        if descend && cursor.goto_first_child() {
            depth_scope.push(inner);
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(facts);
            }
            depth_scope.pop();
        }
    }
}

/// blake3 hex digest.
pub fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Name a file is imported by: its stem, or the directory for `mod.rs`,
/// `__init__.py` and `index.*`.
fn module_name(path: &str) -> String {
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    match stem {
        "mod" | "__init__" | "index" => parts.next().unwrap_or(stem).to_owned(),
        _ => stem.to_owned(),
    }
}

fn join(prefix: &str, sep: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}{sep}{name}")
    }
}

/// Collapses whitespace and drops the trailing body opener.
fn signature(head: &str) -> String {
    let joined = head.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = joined.as_str();
    s = s.strip_suffix("=>").unwrap_or(s);
    s = s.trim_end_matches(|c: char| matches!(c, '{' | ':' | ';' | '=') || c.is_whitespace());
    match s.char_indices().nth(MAX_SIGNATURE_CHARS) {
        Some((cut, _)) => format!("{}...", &s[..cut]),
        None => s.to_owned(),
    }
}

fn text<'s>(n: Ts, src: &'s str) -> &'s str {
    &src[n.byte_range()]
}

fn field<'t>(n: Ts<'t>, name: &str) -> Option<Ts<'t>> {
    n.child_by_field_name(name)
}

fn named_children(n: Ts) -> Vec<Ts> {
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

fn classify(lang: Lang, n: Ts, src: &str, scope: &Scope) -> Option<Item> {
    match lang {
        Lang::Rust => rust(n, src, scope),
        Lang::Python => python(n, src, scope),
        Lang::JavaScript | Lang::TypeScript | Lang::Tsx => js(n, src, scope),
    }
}

/// Name and receiver hint of a callee, base class or trait expression.
fn target_of(f: Ts, src: &str, scope: &Scope) -> Option<Target> {
    let (name, recv) = match f.kind() {
        "identifier" | "type_identifier" => (f, None),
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
    Some(Target {
        name: text(name, src).to_owned(),
        hint: recv.and_then(|r| receiver(r, src, scope)),
        member,
    })
}

/// Base types are named through modules (`mixins.M`, `ns.Base`), never through locals.
fn heritage_of(f: Ts, src: &str, scope: &Scope) -> Option<Target> {
    target_of(f, src, scope).map(|t| Target { member: false, ..t })
}

/// Last segment of a receiver or path; `self`-like receivers map to the enclosing type.
fn receiver(n: Ts, src: &str, scope: &Scope) -> Option<String> {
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
        "call_expression" => return target_of(field(n, "function")?, src, scope).map(Item::Call),
        "use_declaration" => {
            let mut out = Vec::new();
            rust_use(field(n, "argument")?, src, scope, None, &mut out);
            return Some(Item::Imports(out));
        }
        _ => return None,
    };
    def(kind, n, src)
}

fn rust_use(n: Ts, src: &str, scope: &Scope, hint: Option<String>, out: &mut Vec<Target>) {
    match n.kind() {
        "identifier" => out.push(Target::path(text(n, src), hint)),
        "scoped_identifier" => {
            if let Some(name) = field(n, "name") {
                let hint = field(n, "path").and_then(|p| receiver(p, src, scope));
                out.push(Target::path(text(name, src), hint));
            }
        }
        "use_as_clause" => {
            if let Some(path) = field(n, "path") {
                rust_use(path, src, scope, hint, out);
            }
        }
        "scoped_use_list" => {
            let hint = field(n, "path")
                .and_then(|p| receiver(p, src, scope))
                .or(hint);
            if let Some(list) = field(n, "list") {
                rust_use(list, src, scope, hint, out);
            }
        }
        "use_list" => {
            for c in named_children(n) {
                rust_use(c, src, scope, hint.clone(), out);
            }
        }
        _ => {}
    }
}

fn python(n: Ts, src: &str, scope: &Scope) -> Option<Item> {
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
        "import_statement" => {
            let mut cursor = n.walk();
            let names = n
                .children_by_field_name("name", &mut cursor)
                .filter_map(|c| {
                    let segs = py_segments(c, src);
                    let (last, rest) = segs.split_last()?;
                    Some(Target::path(last, rest.last().map(|s| s.to_string())))
                })
                .collect();
            Some(Item::Imports(names))
        }
        "import_from_statement" => {
            let hint = field(n, "module_name")
                .and_then(|m| py_segments(m, src).last().map(|s| s.to_string()));
            let mut cursor = n.walk();
            let names = n
                .children_by_field_name("name", &mut cursor)
                .filter_map(|c| {
                    py_segments(c, src)
                        .last()
                        .map(|s| Target::path(s, hint.clone()))
                })
                .collect();
            Some(Item::Imports(names))
        }
        _ => None,
    }
}

/// Identifiers of a `dotted_name`, unwrapping aliases and relative imports.
fn py_segments<'s>(n: Ts, src: &'s str) -> Vec<&'s str> {
    let dotted = match n.kind() {
        "aliased_import" => field(n, "name"),
        "relative_import" => named_children(n)
            .into_iter()
            .find(|c| c.kind() == "dotted_name"),
        _ => Some(n),
    };
    dotted
        .map(|d| {
            named_children(d)
                .into_iter()
                .filter(|c| c.kind() == "identifier")
                .map(|c| text(c, src))
                .collect()
        })
        .unwrap_or_default()
}

fn js(n: Ts, src: &str, scope: &Scope) -> Option<Item> {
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
            let value = field(n, "value")?;
            if !matches!(
                value.kind(),
                "arrow_function" | "function_expression" | "generator_function"
            ) {
                return None;
            }
            let name = field(n, "name").filter(|x| x.kind() == "identifier")?;
            return Some(Item::Def {
                kind: NodeKind::Function,
                name: text(name, src).to_owned(),
                body_start: field(value, "body").map(|b| b.start_byte()),
                heritage: Vec::new(),
            });
        }
        "call_expression" => return target_of(field(n, "function")?, src, scope).map(Item::Call),
        "new_expression" => return target_of(field(n, "constructor")?, src, scope).map(Item::Call),
        "import_statement" => return js_import(n, src),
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

fn js_import(n: Ts, src: &str) -> Option<Item> {
    let spec = text(field(n, "source")?, src).trim_matches(['"', '\'', '`']);
    let file = spec.rsplit('/').next().unwrap_or(spec);
    let stem = file.split('.').next().unwrap_or(file);
    let hint = (!stem.is_empty()).then(|| stem.to_owned());
    let mut out = Vec::new();
    for clause in named_children(n)
        .into_iter()
        .filter(|c| c.kind() == "import_clause")
    {
        for c in named_children(clause) {
            match c.kind() {
                "identifier" => out.push(Target::path(text(c, src), hint.clone())),
                "named_imports" => out.extend(
                    named_children(c)
                        .into_iter()
                        .filter_map(|s| field(s, "name"))
                        .map(|s| Target::path(text(s, src), hint.clone())),
                ),
                _ => {}
            }
        }
    }
    Some(Item::Imports(out))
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
                (file.clone(), "def", Some("x")),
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
                ("arrow".into(), "fn", Some("ns")),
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
            [("a.js".into(), "y", Some("y"))]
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
