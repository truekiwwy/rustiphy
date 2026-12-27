//! Import and re-export statements: what they name, the module they point to,
//! and the local names they bind.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use tree_sitter::Node as Ts;

use crate::extract::{FieldType, RawRef, RefSource, Scope, field, named_children, receiver, text};
use crate::jsconfig::{JsAliases, strip_js_ext};
use crate::lang::Lang;
use crate::model::{EdgeKind, MAX_NAME_BYTES, MAX_PATH_BYTES, Node};

/// Target or exposed name of a wildcard, and of a JavaScript default export.
pub(crate) const STAR: &str = "*";
pub(crate) const DEFAULT: &str = "default";

/// A name a file exposes without defining it under that name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Export {
    /// Exposed name, or `*` for everything in the source module.
    pub name: String,
    pub target: String,
    /// Rust: last segment of the source path.
    pub hint: Option<String>,
    /// Python, JavaScript: source module as in [`RawRef::module`]; `None` is the file itself.
    pub module: Option<String>,
}

/// One imported name.
pub(crate) struct Import {
    pub(crate) target: String,
    hint: Option<String>,
    pub(crate) module: Option<String>,
    /// Name bound in the importing file.
    pub(crate) local: Option<String>,
    /// `local` is the module itself, not a symbol of it.
    pub(crate) namespace: bool,
}

impl Import {
    pub(crate) fn to_ref(&self, source: usize) -> RawRef {
        // A wildcard depends on the module as a whole.
        let whole = self.module.as_deref().filter(|_| self.target == STAR);
        RawRef {
            source: RefSource::Local(source),
            kind: EdgeKind::Imports,
            target: whole.map_or(&*self.target, last_segment).to_owned(),
            hint: self.hint.clone(),
            module: self.module.clone(),
            member: false,
            typed: false,
            via: Vec::new(),
        }
    }

    fn to_export(&self) -> Option<Export> {
        let name = if self.target == STAR {
            STAR
        } else {
            self.local.as_deref().filter(|&n| n != "_")?
        };
        Some(Export {
            name: name.to_owned(),
            target: self.target.clone(),
            hint: self.hint.clone(),
            module: self.module.clone(),
        })
    }
}

/// Imports and re-exports of one statement.
#[derive(Default)]
pub(crate) struct Imports {
    pub(crate) list: Vec<Import>,
    pub(crate) exports: Vec<Export>,
}

/// Local name -> what it stands for; `None` once two imports disagree.
#[derive(Default)]
pub(crate) struct Bindings(HashMap<String, Option<Import>>);

impl Bindings {
    pub(crate) fn add(&mut self, import: Import) {
        // The target is copied into every reference through the local name.
        let Some(local) = import
            .local
            .clone()
            .filter(|_| import.target.len() <= MAX_NAME_BYTES)
        else {
            return;
        };
        match self.0.entry(local) {
            Entry::Vacant(v) => {
                v.insert(Some(import));
            }
            Entry::Occupied(mut o) => {
                let same = o.get().as_ref().is_some_and(|i| {
                    (&i.target, &i.hint, &i.module)
                        == (&import.target, &import.hint, &import.module)
                });
                if !same {
                    o.insert(None);
                }
            }
        }
    }

    /// Rewrites references made through an imported name to the original
    /// symbol and module. Names the file defines itself are left alone.
    pub(crate) fn apply(&self, lang: Lang, nodes: &[Node], refs: &mut [RawRef]) {
        if self.0.is_empty() {
            return;
        }
        let defined: std::collections::HashSet<&str> =
            nodes[1..].iter().map(|n| n.name.as_str()).collect();
        let lookup = |name: &str| {
            let import = self.0.get(name)?.as_ref()?;
            (!defined.contains(name)).then_some(import)
        };
        for r in refs.iter_mut().filter(|r| r.kind != EdgeKind::Imports) {
            match r.hint.as_deref() {
                None if !r.member => {
                    let Some(i) = lookup(&r.target).filter(|i| !i.namespace) else {
                        continue;
                    };
                    // Rust paths say little about files: only a renamed symbol gains from them.
                    if lang != Lang::RUST || i.target != r.target {
                        r.target.clone_from(&i.target);
                        r.hint.clone_from(&i.hint);
                        r.module.clone_from(&i.module);
                    }
                }
                Some(h) => {
                    let Some(i) = lookup(h).filter(|_| lang != Lang::RUST || !r.member || r.typed)
                    else {
                        continue;
                    };
                    if r.typed && lang != Lang::RUST {
                        r.hint = Some(i.target.clone());
                        r.module.clone_from(&i.module);
                        continue;
                    }
                    if !r.typed {
                        r.member = false;
                    }
                    if i.namespace {
                        r.module.clone_from(&i.module);
                    } else if i.target != DEFAULT {
                        // `from pkg import util; util.run()`: maybe a submodule, else a type.
                        r.module = i
                            .module
                            .as_deref()
                            .filter(|_| lang == Lang::PYTHON)
                            .map(|m| format!("{}/{}", m.trim_start_matches('/'), i.target));
                    }
                    if i.target != DEFAULT {
                        r.hint = Some(i.target.clone());
                    }
                }
                None => {}
            }
        }
    }

    /// Rewrites a type name written in this file through its imports, like
    /// [`Self::apply`] does for typed references. `None` when the name cannot
    /// be copied within the size limits.
    fn normalize_type(
        &self,
        defined: &std::collections::HashSet<&str>,
        name: &str,
    ) -> Option<FieldType> {
        if name.len() > MAX_NAME_BYTES {
            return None;
        }
        let imported = self
            .0
            .get(name)
            .and_then(|i| i.as_ref())
            .filter(|_| !defined.contains(name));
        Some(match imported {
            Some(i) if i.target.len() <= MAX_NAME_BYTES => FieldType {
                name: i.target.clone(),
                module: i.module.clone(),
            },
            _ => FieldType {
                name: name.to_owned(),
                module: None,
            },
        })
    }

    /// Resolves the declared field types of every JS/TS class through imports.
    pub(crate) fn normalized_types(
        &self,
        nodes: &[Node],
        fields: &HashMap<String, HashMap<String, String>>,
    ) -> BTreeMap<String, BTreeMap<String, FieldType>> {
        let defined: std::collections::HashSet<&str> =
            nodes[1..].iter().map(|n| n.name.as_str()).collect();
        let mut out = BTreeMap::new();
        for (class, members) in fields {
            if class.len() > MAX_NAME_BYTES {
                continue;
            }
            let mut normalized = BTreeMap::new();
            for (field, ty) in members {
                if field.len() > MAX_NAME_BYTES {
                    continue;
                }
                if let Some(ty) = self.normalize_type(&defined, ty) {
                    normalized.insert(field.clone(), ty);
                }
            }
            if !normalized.is_empty() {
                out.insert(class.clone(), normalized);
            }
        }
        out
    }

    /// Resolves JS/TS type aliases through imports.
    pub(crate) fn normalized_aliases(
        &self,
        nodes: &[Node],
        aliases: &BTreeMap<String, String>,
    ) -> BTreeMap<String, FieldType> {
        let defined: std::collections::HashSet<&str> =
            nodes[1..].iter().map(|n| n.name.as_str()).collect();
        aliases
            .iter()
            .filter(|(name, _)| name.len() <= MAX_NAME_BYTES)
            .filter_map(|(name, ty)| Some((name.clone(), self.normalize_type(&defined, ty)?)))
            .collect()
    }
}

/// Last segment of a module, the name of its file node.
pub(crate) fn last_segment(module: &str) -> &str {
    module.rsplit('/').next().unwrap_or(module)
}

/// Whether the file `path` is `module`: the exact file when `module` starts
/// with `/`, else any file whose path ends with it.
pub(crate) fn is_module(path: &str, module: &str) -> bool {
    let stem = path.rsplit_once('.').map_or(path, |(s, _)| s);
    let stem = strip_index(stem);
    match module.strip_prefix('/') {
        Some(exact) => stem == exact,
        None => stem
            .strip_suffix(module)
            .is_some_and(|dir| dir.is_empty() || dir.ends_with('/')),
    }
}

/// `a/index` and `a/__init__` are the module `a`.
pub(crate) fn strip_index(module: &str) -> &str {
    ["/index", "/__init__"]
        .iter()
        .find_map(|s| module.strip_suffix(s))
        .filter(|m| !m.is_empty())
        .unwrap_or(module)
}

/// `segments` followed from the directory of `path`; `None` when it leaves the root.
fn relative_module<'a>(path: &str, segments: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for s in segments {
        match s {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        parts.push("index");
    }
    Some(strip_index(&format!("/{}", parts.join("/"))).to_owned())
}

/// Module of a JavaScript specifier. Configured aliases map to exact files;
/// without config, `@/x` and `~/x` are the usual root aliases.
pub(crate) fn js_module(path: &str, spec: &str, aliases: Option<&JsAliases>) -> Option<String> {
    let spec = strip_js_ext(spec);
    let module = if spec.starts_with('.') {
        relative_module(path, spec.split('/'))
    } else if let Some(module) = aliases.and_then(|a| a.resolve(spec)) {
        Some(module)
    } else {
        let bare = spec.trim_start_matches(['@', '~', '#', '/']);
        (!bare.is_empty()).then(|| strip_index(bare).to_owned())
    };
    // Every name imported from a module holds a copy of its path.
    module.filter(|m| m.len() <= MAX_PATH_BYTES)
}

pub(crate) fn rust(n: Ts, src: &str, scope: &Scope) -> Option<Imports> {
    let mut list = Vec::new();
    rust_use(field(n, "argument")?, src, scope, None, &mut list);
    let public = named_children(n)
        .iter()
        .any(|c| c.kind() == "visibility_modifier");
    let exports = list
        .iter()
        .filter(|_| public)
        .filter_map(Import::to_export)
        .collect();
    // The wildcard itself only matters to exports; its module is listed beside it.
    list.retain(|i| i.target != STAR);
    Some(Imports { list, exports })
}

fn rust_use(n: Ts, src: &str, scope: &Scope, hint: Option<String>, out: &mut Vec<Import>) {
    let mut push = |target: String, hint: Option<String>| {
        out.push(Import {
            local: Some(target.clone()),
            target,
            hint,
            module: None,
            namespace: false,
        });
    };
    match n.kind() {
        "identifier" => push(text(n, src).to_owned(), hint),
        "self" => {
            if let Some(module) = hint {
                push(module, None);
            }
        }
        "scoped_identifier" => {
            if let Some(name) = field(n, "name") {
                let hint = field(n, "path").and_then(|p| receiver(p, src, scope));
                push(text(name, src).to_owned(), hint);
            }
        }
        "use_as_clause" => {
            if let Some(path) = field(n, "path") {
                let from = out.len();
                rust_use(path, src, scope, hint, out);
                let alias = field(n, "alias").map(|a| text(a, src).to_owned());
                for i in &mut out[from..] {
                    i.local.clone_from(&alias);
                }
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
        "use_wildcard" => {
            let path = named_children(n).first().copied();
            let (module, parent) = match path.and_then(|p| receiver(p, src, scope)) {
                Some(m) => {
                    let own = path.and_then(|p| field(p, "path"));
                    (Some(m), own.and_then(|p| receiver(p, src, scope)).or(hint))
                }
                None => (hint, None),
            };
            if let Some(module) = module {
                let import = |target: &str, hint| Import {
                    target: target.to_owned(),
                    hint,
                    module: None,
                    local: None,
                    namespace: false,
                };
                out.push(import(STAR, Some(module.clone())));
                out.push(import(&module, parent));
            }
        }
        _ => {}
    }
}

pub(crate) fn python(n: Ts, src: &str, path: &str, top_level: bool) -> Option<Imports> {
    let mut cursor = n.walk();
    let names = n.children_by_field_name("name", &mut cursor);
    let alias = |c: Ts| field(c, "alias").map(|a| text(a, src).to_owned());
    if n.kind() == "import_statement" {
        let list = names
            .filter_map(|c| {
                let segs = py_segments(c, src);
                let (last, rest) = segs.split_last()?;
                // Every call through the name holds a copy of the module.
                let module = Some(segs.join("/")).filter(|m| m.len() <= MAX_PATH_BYTES)?;
                Some(Import {
                    target: (*last).to_owned(),
                    hint: rest.last().map(|s| (*s).to_owned()),
                    module: Some(module),
                    local: alias(c).or_else(|| Some((*last).to_owned())),
                    namespace: true,
                })
            })
            .collect();
        return Some(Imports {
            list,
            exports: Vec::new(),
        });
    }

    let from = field(n, "module_name")?;
    let segs = py_segments(from, src);
    // Every imported name holds a copy of the module.
    if segs.iter().map(|s| s.len() + 1).sum::<usize>() > MAX_PATH_BYTES {
        return None;
    }
    let dots = named_children(from)
        .iter()
        .find(|c| c.kind() == "import_prefix")
        .map_or(0, |p| text(*p, src).matches('.').count());
    let module = if dots == 0 {
        Some(segs.join("/"))
    } else {
        let up = std::iter::repeat_n("..", dots - 1);
        relative_module(path, up.chain(segs.iter().copied()))
    };
    let import = |target: &str, local: Option<String>| Import {
        target: target.to_owned(),
        hint: segs.last().map(|s| (*s).to_owned()),
        module: module.clone(),
        local,
        namespace: false,
    };
    let mut list: Vec<Import> = names
        .filter_map(|c| {
            let segs = py_segments(c, src);
            let name = segs.last()?;
            Some(import(name, alias(c).or_else(|| Some((*name).to_owned()))))
        })
        .collect();
    if named_children(n)
        .iter()
        .any(|c| c.kind() == "wildcard_import")
    {
        list.push(import(STAR, None));
    }
    // Every top-level import is visible to the module's own importers.
    let exports = list
        .iter()
        .filter(|_| top_level)
        .filter_map(Import::to_export)
        .collect();
    Some(Imports { list, exports })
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

/// `import ... from` and `export ... from`, or the exports of a plain
/// `export { a as b }` and `export default`.
pub(crate) fn js(n: Ts, src: &str, path: &str, aliases: Option<&JsAliases>) -> Option<Imports> {
    let Some(source) = field(n, "source") else {
        return js_own_exports(n, src);
    };
    let spec = text(source, src).trim_matches(['"', '\'', '`']);
    let module = js_module(path, spec, aliases);
    let hint = module.as_deref().map(|m| last_segment(m).to_owned());
    let import = |target: &str, local: Option<&str>| Import {
        target: target.to_owned(),
        hint: hint.clone(),
        module: module.clone(),
        local: local.map(str::to_owned),
        namespace: false,
    };
    // The module itself: its file node carries the last segment as name.
    let whole = |local: Option<&str>| Import {
        hint: None,
        namespace: true,
        ..import(hint.as_deref().unwrap_or_default(), local)
    };
    if n.kind() == "export_statement" {
        let mut list = Vec::new();
        for c in named_children(n) {
            match c.kind() {
                "export_clause" => list.extend(js_specifiers(c, src, &import)),
                "namespace_export" => {
                    let name = c.named_child(0).map(|x| text(x, src));
                    list.push(whole(name));
                }
                _ => {}
            }
        }
        if list.is_empty() {
            list.push(import(STAR, None));
        }
        let exports = list.iter().filter_map(Import::to_export).collect();
        // A re-export binds nothing in the file itself.
        for i in &mut list {
            i.local = None;
        }
        return Some(Imports { list, exports });
    }
    let mut list = Vec::new();
    for clause in named_children(n)
        .into_iter()
        .filter(|c| c.kind() == "import_clause")
    {
        for c in named_children(clause) {
            match c.kind() {
                "identifier" => list.push(import(DEFAULT, Some(text(c, src)))),
                "named_imports" => list.extend(js_specifiers(c, src, &import)),
                "namespace_import" => {
                    let name = c.named_child(0).map(|x| text(x, src));
                    list.push(whole(name));
                }
                _ => {}
            }
        }
    }
    Some(Imports {
        list,
        exports: Vec::new(),
    })
}

/// `{ a, b as c }` of an import or export.
fn js_specifiers(n: Ts, src: &str, import: &dyn Fn(&str, Option<&str>) -> Import) -> Vec<Import> {
    named_children(n)
        .into_iter()
        .filter_map(|s| {
            let name = text(field(s, "name")?, src);
            let local = field(s, "alias").map_or(name, |a| text(a, src));
            Some(import(name, Some(local)))
        })
        .collect()
}

fn js_own_exports(n: Ts, src: &str) -> Option<Imports> {
    if n.kind() != "export_statement" {
        return None;
    }
    let own = |name: &str, target: &str| Export {
        name: name.to_owned(),
        target: target.to_owned(),
        hint: None,
        module: None,
    };
    let mut exports = Vec::new();
    for c in named_children(n) {
        if c.kind() == "export_clause" {
            let local = |name: &str, alias: Option<&str>| Import {
                target: name.to_owned(),
                hint: None,
                module: None,
                local: alias.map(str::to_owned),
                namespace: false,
            };
            // `export { a }` adds nothing to the definition of `a`, but may expose an import.
            exports.extend(
                js_specifiers(c, src, &local)
                    .iter()
                    .filter_map(Import::to_export),
            );
        }
    }
    let mut cursor = n.walk();
    if n.children(&mut cursor).any(|c| c.kind() == DEFAULT) {
        let named = field(n, "value")
            .filter(|v| v.kind() == "identifier")
            .or_else(|| field(n, "declaration").and_then(|d| field(d, "name")));
        exports.extend(named.map(|v| own(DEFAULT, text(v, src))));
    }
    Some(Imports {
        list: Vec::new(),
        exports,
    })
}

/// `import { a } from './x'; export { a }` exposes `./x`'s symbol, not one of this file.
pub(crate) fn link_exports(bindings: &Bindings, exports: &mut [Export]) {
    for e in exports.iter_mut().filter(|e| e.module.is_none()) {
        if let Some(Some(i)) = bindings.0.get(&e.target).filter(|_| e.hint.is_none()) {
            if i.module.is_some() {
                e.target.clone_from(&i.target);
                e.hint.clone_from(&i.hint);
                e.module.clone_from(&i.module);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_paths_resolve_like_the_language_does() {
        let js = |spec| js_module("src/a/use.tsx", spec, None);
        assert_eq!(js("./util").as_deref(), Some("/src/a/util"));
        assert_eq!(js("../b/util.js").as_deref(), Some("/src/b/util"));
        assert_eq!(js("./index").as_deref(), Some("/src/a"));
        assert_eq!(js(".").as_deref(), Some("/src/a"));
        assert_eq!(js("@/lib/db/index").as_deref(), Some("lib/db"));
        assert_eq!(js("../../../out"), None);
    }

    #[test]
    fn modules_match_files() {
        assert!(is_module("src/a/index.ts", "/src/a"));
        assert!(is_module("src/lib/db.ts", "lib/db"));
        assert!(is_module("pkg/__init__.py", "pkg"));
        assert!(!is_module("src/b/util.ts", "/src/a/util"));
        assert!(!is_module("src/mylib/db.ts", "lib/db"));
        assert!(!is_module("x/src/a/util.ts", "/src/a/util"));
    }
}
