//! What every non-dedicated analyzer produces, and how it becomes graph facts:
//! definitions as byte ranges, nested by containment, plus references by position.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::extract::{FileFacts, RawRef, RefSource, bounded_join, hash, module_name, signature};
use crate::lang::{Engine, Lang};
use crate::model::{EdgeKind, MAX_NAME_BYTES, Node, NodeKind};

/// Prefix of [`RawRef::module`] for an import that names a file:
/// `file:/src/a.h` is exactly that file, `file:util/a.h` a file next to the
/// importing one, else the only one whose path ends so.
pub(crate) const FILE: &str = "file:";
/// Prefix for a symbol of a package laid out as directories: `pkg:com/acme/core`.
pub(crate) const PACKAGE: &str = "pkg:";
/// A symbol of the package made by the importing file's own directory.
pub(crate) const SAME_DIR: &str = "dir:";

/// A definition found in a file.
#[derive(Debug)]
pub(crate) struct RawDef {
    pub(crate) kind: NodeKind,
    pub(crate) name: String,
    /// Type or module named by the definition itself (`func (s *Server) Run`).
    pub(crate) owner: Option<String>,
    pub(crate) range: Range<usize>,
    /// End of the signature.
    pub(crate) head: usize,
    pub(crate) body: Option<Range<usize>>,
}

/// A reference and the byte it starts at.
#[derive(Debug)]
pub(crate) struct RefAt {
    pub(crate) kind: EdgeKind,
    pub(crate) target: String,
    pub(crate) hint: Option<String>,
    pub(crate) module: Option<String>,
    pub(crate) at: usize,
}

impl RefAt {
    pub(crate) fn local(kind: EdgeKind, target: &str, at: usize) -> Self {
        Self {
            kind,
            target: target.to_owned(),
            hint: None,
            module: None,
            at,
        }
    }
}

/// Reference to the file `spec`, as written in the file `path`.
pub(crate) fn file_import(path: &str, spec: &str, at: usize) -> RefAt {
    let module = file_module(path, spec);
    RefAt {
        kind: EdgeKind::Imports,
        target: module_name(&module[FILE.len()..]),
        hint: None,
        module: Some(module),
        at,
    }
}

/// `./x` and `../x` are resolved from `path` once and for all.
pub(crate) fn file_module(path: &str, spec: &str) -> String {
    if spec.starts_with("./") || spec.starts_with("../") {
        if let Some(exact) = join_path(path, spec) {
            return format!("{FILE}/{exact}");
        }
    }
    format!("{FILE}{}", spec.trim_start_matches("./"))
}

/// `spec` followed from the directory of the file `path`; `None` above the root.
pub(crate) fn join_path(path: &str, spec: &str) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for s in spec.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Everything an analyzer found in one file.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub(crate) defs: Vec<RawDef>,
    /// Bodies that belong to a type defined elsewhere (`extension Foo { .. }`):
    /// they name the owner of what they hold, but are no symbol themselves.
    pub(crate) scopes: Vec<(String, Range<usize>)>,
    pub(crate) refs: Vec<RefAt>,
    /// Comments, in order.
    pub(crate) docs: Vec<Range<usize>>,
}

/// Definitions and scopes nested by containment.
pub(crate) struct Tree {
    pub(crate) items: Vec<Item>,
}

pub(crate) struct Item {
    pub(crate) def: RawDef,
    /// Not a symbol, see [`Parsed::scopes`].
    pub(crate) scope: bool,
    pub(crate) parent: Option<usize>,
}

impl Item {
    fn holds_methods(&self) -> bool {
        self.scope || self.def.kind.is_type_scope()
    }
}

impl Tree {
    pub(crate) fn of(defs: Vec<RawDef>, scopes: Vec<(String, Range<usize>)>) -> Self {
        let scopes = scopes
            .into_iter()
            .filter(|(name, _)| name.len() <= MAX_NAME_BYTES);
        let scopes = scopes.map(|(name, range)| Item {
            def: RawDef {
                kind: NodeKind::Module,
                name,
                owner: None,
                head: range.start,
                range,
                body: None,
            },
            scope: true,
            parent: None,
        });
        let defs = defs.into_iter().map(|def| Item {
            def,
            scope: false,
            parent: None,
        });
        let mut items: Vec<Item> = defs
            .filter(|i| !i.def.name.is_empty() && i.def.name.len() <= MAX_NAME_BYTES)
            .chain(scopes)
            .collect();
        items.sort_by_key(|i| (i.def.range.start, Reverse(i.def.range.end)));
        let mut open: Vec<usize> = Vec::new();
        for i in 0..items.len() {
            let range = items[i].def.range.clone();
            while open.last().is_some_and(|&p| {
                items[p].def.range.end < range.end || items[p].def.range.end <= range.start
            }) {
                open.pop();
            }
            items[i].parent = open.last().copied();
            // Constants hold values, not members: nested HTML ids stay flat.
            if items[i].def.kind != NodeKind::Const {
                open.push(i);
            }
        }
        Self { items }
    }

    /// Innermost item around the byte `at`.
    pub(crate) fn enclosing(&self, at: usize) -> Option<usize> {
        let before = self.items.partition_point(|i| i.def.range.start <= at);
        let mut found = before.checked_sub(1);
        while let Some(i) = found {
            if at < self.items[i].def.range.end {
                return found;
            }
            found = self.items[i].parent;
        }
        None
    }

    /// Name of the type or module whose members `item` sits among.
    pub(crate) fn owner(&self, item: Option<usize>) -> Option<&str> {
        let mut at = item;
        while let Some(i) = at {
            let item = &self.items[i];
            if let Some(owner) = &item.def.owner {
                return Some(owner);
            }
            if item.holds_methods() || item.def.kind == NodeKind::Module {
                return Some(&item.def.name);
            }
            at = item.parent;
        }
        None
    }

    fn in_function(&self, item: usize) -> bool {
        let mut at = self.items[item].parent;
        while let Some(i) = at {
            if matches!(
                self.items[i].def.kind,
                NodeKind::Function | NodeKind::Method
            ) {
                return true;
            }
            at = self.items[i].parent;
        }
        false
    }
}

/// Turns nested definitions and resolved-to-a-name references into facts.
pub(crate) fn assemble(
    path: &str,
    lang: Lang,
    engine: Engine,
    src: &str,
    sep: &str,
    tree: &Tree,
    refs: Vec<RefAt>,
) -> FileFacts {
    let lines = Lines::of(src);
    let mut nodes = vec![file_node(path, src)];
    let mut qualified: Vec<String> = Vec::with_capacity(tree.items.len());
    let mut fits: Vec<bool> = Vec::with_capacity(tree.items.len());
    for item in &tree.items {
        let d = &item.def;
        let outer = item.parent.map_or("", |p| qualified[p].as_str());
        let prefix = match &d.owner {
            // `Service.named` inside `class Service` already sits in its owner.
            Some(owner) if outer.rsplit(sep).next() == Some(owner) => Some(outer.to_owned()),
            Some(owner) => bounded_join(outer, sep, owner),
            None => Some(outer.to_owned()),
        };
        let name = prefix.and_then(|p| bounded_join(&p, sep, &d.name));
        fits.push(name.is_some());
        // Too long to be a symbol: what it holds keeps the enclosing name.
        qualified.push(name.unwrap_or_else(|| outer.to_owned()));
    }
    // Function-local constants are details.
    let kept: Vec<bool> = (0..tree.items.len())
        .map(|i| {
            let item = &tree.items[i];
            !item.scope && fits[i] && !(item.def.kind == NodeKind::Const && tree.in_function(i))
        })
        .collect();
    let mut node_of: Vec<Option<usize>> = Vec::with_capacity(kept.len());
    let mut next = 1;
    for &k in &kept {
        node_of.push(k.then_some(next));
        next += usize::from(k);
    }
    let mut types: HashMap<&str, usize> = HashMap::new();
    for (item, node) in tree.items.iter().zip(&node_of) {
        if let Some(node) = node.filter(|_| item.def.kind.is_type_scope()) {
            types.entry(&item.def.name).or_insert(node);
        }
    }
    let mut holder: Vec<usize> = Vec::with_capacity(kept.len());
    let mut contains = Vec::new();
    let mut seen: HashMap<String, u32> = HashMap::new();
    for (i, item) in tree.items.iter().enumerate() {
        let d = &item.def;
        let outer = item.parent.map_or(0, |p| holder[p]);
        let name = &qualified[i];
        let parent = d
            .owner
            .as_deref()
            .and_then(|o| types.get(o).copied())
            .unwrap_or(outer);
        let Some(node) = node_of[i] else {
            // What a scope holds belongs to its type when the file defines it.
            holder.push(
                types
                    .get(d.name.as_str())
                    .copied()
                    .filter(|_| item.scope)
                    .unwrap_or(outer),
            );
            continue;
        };
        let mut id = format!("{path}#{name}");
        let count = seen.entry(id.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            id = format!("{id}~{count}");
        }
        let method = d.kind == NodeKind::Function
            && (d.owner.is_some() || item.parent.is_some_and(|p| tree.items[p].holds_methods()));
        let text = src[d.range.clone()].trim_end();
        nodes.push(Node {
            id,
            kind: if method { NodeKind::Method } else { d.kind },
            name: d.name.clone(),
            qualified_name: name.clone(),
            path: path.to_owned(),
            start_line: lines.at(d.range.start),
            end_line: lines.at(d.range.start + text.len().saturating_sub(1)),
            signature: signature(&src[d.range.start..d.head.clamp(d.range.start, d.range.end)]),
            hash: hash(text),
        });
        contains.push((parent, node));
        holder.push(node);
    }
    let mut unique = HashSet::new();
    let refs = refs
        .into_iter()
        .map(|r| {
            let source = tree
                .enclosing(r.at)
                .filter(|_| r.kind != EdgeKind::Imports || r.module.is_none())
                .map_or(0, |i| holder[i]);
            RawRef {
                source: RefSource::Local(source),
                kind: r.kind,
                target: r.target,
                hint: r.hint,
                module: r.module,
                member: false,
                typed: false,
                via: Vec::new(),
            }
        })
        .filter(|r| unique.insert(format!("{r:?}")))
        .collect();
    FileFacts {
        path: path.to_owned(),
        lang,
        engine,
        nodes,
        contains,
        refs,
        exports: Vec::new(),
        fields: std::collections::BTreeMap::new(),
        aliases: std::collections::BTreeMap::new(),
        stamp: None,
    }
}

pub(crate) fn file_node(path: &str, src: &str) -> Node {
    Node {
        id: path.to_owned(),
        kind: NodeKind::File,
        name: module_name(path),
        qualified_name: path.to_owned(),
        path: path.to_owned(),
        start_line: 1,
        end_line: src.lines().count().max(1) as u32,
        signature: String::new(),
        hash: hash(src),
    }
}

/// Byte offset to 1-based line.
struct Lines(Vec<usize>);

impl Lines {
    fn of(src: &str) -> Self {
        let breaks = src.bytes().enumerate().filter(|(_, b)| *b == b'\n');
        Self(breaks.map(|(i, _)| i).collect())
    }

    fn at(&self, byte: usize) -> u32 {
        self.0.partition_point(|&b| b < byte) as u32 + 1
    }
}

/// Parts of a file a skeleton shortens.
#[derive(Debug, Default)]
pub struct Outline {
    pub functions: Vec<FunctionSpan>,
    pub docs: Vec<Range<usize>>,
}

/// A function with a body.
#[derive(Debug)]
pub struct FunctionSpan {
    pub name: String,
    pub owner: Option<String>,
    pub range: Range<usize>,
    pub body: Range<usize>,
}

impl Outline {
    pub(crate) fn of(tree: &Tree, docs: Vec<Range<usize>>) -> Self {
        let functions = tree.items.iter().filter(|i| {
            !i.scope
                && matches!(
                    i.def.kind,
                    NodeKind::Function | NodeKind::Method | NodeKind::Macro
                )
        });
        Self {
            functions: functions
                .filter_map(|i| {
                    Some(FunctionSpan {
                        name: i.def.name.clone(),
                        owner: i
                            .def
                            .owner
                            .as_deref()
                            .or_else(|| tree.owner(i.parent))
                            .map(str::to_owned),
                        range: i.def.range.clone(),
                        body: i.def.body.clone()?,
                    })
                })
                .collect(),
            docs,
        }
    }
}
