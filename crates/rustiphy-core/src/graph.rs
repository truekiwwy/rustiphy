use std::collections::{BTreeSet, HashMap};

use petgraph::stable_graph::{NodeIndex, StableDiGraph};

use crate::extract::{FileFacts, RefSource};
use crate::model::{EdgeKind, Node, NodeKind};

/// Code graph with id and name indexes. Built from the same files in the same
/// order, it yields identical node indices and edge order.
#[derive(Debug, Default)]
pub struct CodeGraph {
    graph: StableDiGraph<Node, EdgeKind>,
    ids: HashMap<String, NodeIndex>,
    names: HashMap<String, Vec<NodeIndex>>,
}

impl CodeGraph {
    pub fn build(files: &[FileFacts]) -> Self {
        let mut g = Self::default();
        let locals: Vec<Vec<NodeIndex>> = files
            .iter()
            .map(|f| f.nodes.iter().map(|n| g.insert(n.clone())).collect())
            .collect();
        let edges = Resolver {
            g: &g,
            segments: HashMap::new(),
        }
        .edges(files, &locals);
        for (a, b, kind) in edges {
            g.graph.add_edge(a, b, kind);
        }
        g
    }

    pub fn graph(&self) -> &StableDiGraph<Node, EdgeKind> {
        &self.graph
    }

    pub fn index_of(&self, id: &str) -> Option<NodeIndex> {
        self.ids.get(id).copied()
    }

    /// Nodes whose short name is `name`, in build order.
    pub fn by_name(&self, name: &str) -> &[NodeIndex] {
        self.names.get(name).map_or(&[], Vec::as_slice)
    }

    fn insert(&mut self, node: Node) -> NodeIndex {
        let (id, name) = (node.id.clone(), node.name.clone());
        let ix = self.graph.add_node(node);
        self.ids.insert(id, ix);
        self.names.entry(name).or_default().push(ix);
        ix
    }
}

/// Names with at least this many candidates get a lazily built segment index.
const SEGMENT_INDEX_MIN: usize = 32;

/// Name resolution state for one build.
struct Resolver<'g> {
    g: &'g CodeGraph,
    /// name -> path/qualifier segment -> candidates, in build order.
    segments: HashMap<&'g str, HashMap<&'g str, Vec<NodeIndex>>>,
}

impl<'g> Resolver<'g> {
    fn edges(
        mut self,
        files: &[FileFacts],
        locals: &[Vec<NodeIndex>],
    ) -> BTreeSet<(NodeIndex, NodeIndex, EdgeKind)> {
        let mut edges = BTreeSet::new();
        for (f, local) in files.iter().zip(locals) {
            edges.extend(
                f.contains
                    .iter()
                    .map(|&(p, c)| (local[p], local[c], EdgeKind::Contains)),
            );
            let mut in_file: HashMap<&str, Vec<NodeIndex>> = HashMap::new();
            for (n, &ix) in f.nodes.iter().zip(local) {
                in_file.entry(n.name.as_str()).or_default().push(ix);
            }
            for r in &f.refs {
                let from = match &r.source {
                    RefSource::Local(i) => Some(local[*i]),
                    RefSource::Named(ty) => {
                        self.resolve(ty, None, &in_file, NodeKind::is_type_scope)
                    }
                };
                let to = self.resolve(&r.target, r.hint.as_deref(), &in_file, |k| {
                    r.kind.accepts(k)
                });
                if let (Some(from), Some(to)) = (from, to) {
                    edges.insert((from, to, r.kind));
                }
            }
        }
        edges
    }

    /// Resolves a name to a single node: hinted candidates first, then the
    /// caller's file, then a unique match across the repository.
    fn resolve(
        &mut self,
        target: &str,
        hint: Option<&str>,
        in_file: &HashMap<&str, Vec<NodeIndex>>,
        accept: impl Fn(NodeKind) -> bool,
    ) -> Option<NodeIndex> {
        let g = self.g;
        let ok = |i: &NodeIndex| accept(g.graph[*i].kind);
        let local: Vec<NodeIndex> = in_file
            .get(target)
            .into_iter()
            .flatten()
            .copied()
            .filter(ok)
            .collect();
        if let Some(h) = hint {
            let hinted: Vec<NodeIndex> = self.hinted(target, h).into_iter().filter(ok).collect();
            if let [one] = hinted.as_slice() {
                return Some(*one);
            }
            if !hinted.is_empty() {
                let near: Vec<NodeIndex> =
                    hinted.into_iter().filter(|i| local.contains(i)).collect();
                return unique(&near);
            }
            if g.by_name(h)
                .iter()
                .any(|&i| matches!(g.graph[i].kind, NodeKind::File | NodeKind::Module))
            {
                // A known module that does not define `target`: external or re-exported.
                return None;
            }
        }
        if !local.is_empty() {
            return unique(&local);
        }
        let mut global = g.by_name(target).iter().copied().filter(ok);
        let first = global.next()?;
        global.next().is_none().then_some(first)
    }

    fn hinted(&mut self, target: &str, hint: &str) -> Vec<NodeIndex> {
        let g = self.g;
        let Some((key, all)) = g.names.get_key_value(target) else {
            return Vec::new();
        };
        if all.len() < SEGMENT_INDEX_MIN {
            return all
                .iter()
                .copied()
                .filter(|&i| segments(&g.graph[i]).any(|s| s == hint))
                .collect();
        }
        self.segments
            .entry(key.as_str())
            .or_insert_with(|| {
                let mut index: HashMap<&str, Vec<NodeIndex>> = HashMap::new();
                for &i in all {
                    let mut segs: Vec<&str> = segments(&g.graph[i]).collect();
                    segs.sort_unstable();
                    segs.dedup();
                    for s in segs {
                        index.entry(s).or_default().push(i);
                    }
                }
                index
            })
            .get(hint)
            .cloned()
            .unwrap_or_default()
    }
}

// shortcut: ambiguous names yield no edge instead of a guess; add confidence-tagged inferred edges if recall matters more than precision.
fn unique(pool: &[NodeIndex]) -> Option<NodeIndex> {
    match pool {
        [one] => Some(*one),
        _ => None,
    }
}

fn segments(n: &Node) -> impl Iterator<Item = &str> {
    n.qualified_name
        .split([':', '.'])
        .chain(n.path.split(['/', '.']))
}

#[cfg(test)]
mod tests {
    use petgraph::visit::{EdgeRef, IntoEdgeReferences};

    use super::*;
    use crate::extract::extract;
    use crate::lang::Lang;

    fn build(files: &[(&str, &str)]) -> CodeGraph {
        let facts: Vec<FileFacts> = files
            .iter()
            .map(|(p, s)| extract(p, Lang::from_path(p.as_ref()).unwrap(), s).unwrap())
            .collect();
        CodeGraph::build(&facts)
    }

    fn edges(g: &CodeGraph, kind: EdgeKind) -> Vec<(String, String)> {
        g.graph()
            .edge_references()
            .filter(|e| *e.weight() == kind)
            .map(|e| {
                (
                    g.graph()[e.source()].id.clone(),
                    g.graph()[e.target()].id.clone(),
                )
            })
            .collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_owned(), b.to_owned())
    }

    #[test]
    fn resolves_cross_file_calls_and_imports() {
        let g = build(&[
            ("a.py", "def helper():\n    pass\n"),
            ("b.py", "from a import helper\ndef run():\n    helper()\n"),
        ]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("b.py#run", "a.py#helper")]
        );
        assert_eq!(edges(&g, EdgeKind::Imports), [pair("b.py", "a.py#helper")]);
        assert_eq!(
            edges(&g, EdgeKind::Contains),
            [pair("a.py", "a.py#helper"), pair("b.py", "b.py#run")]
        );
    }

    #[test]
    fn hint_disambiguates_same_name() {
        let g = build(&[(
            "x.rs",
            "struct A; impl A { fn new() {} }\nstruct B; impl B { fn new() {} }\nfn main() { A::new(); }",
        )]);
        assert_eq!(
            edges(&g, EdgeKind::Calls),
            [pair("x.rs#main", "x.rs#A::new")]
        );
    }

    #[test]
    fn ambiguous_names_produce_no_edge() {
        let g = build(&[
            ("a.py", "def util(): pass\n"),
            ("b.py", "def util(): pass\n"),
            ("c.py", "def run():\n    util()\n"),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn same_file_wins_over_other_files() {
        let g = build(&[
            ("a.py", "def util(): pass\n"),
            ("b.py", "def util(): pass\ndef run():\n    util()\n"),
        ]);
        assert_eq!(edges(&g, EdgeKind::Calls), [pair("b.py#run", "b.py#util")]);
    }

    #[test]
    fn member_of_known_module_is_not_guessed() {
        let g = build(&[
            ("a.py", "def join(): pass\n"),
            ("b.py", "def other(): pass\n"),
            ("c.py", "import b\ndef run():\n    b.join()\n"),
        ]);
        assert!(edges(&g, EdgeKind::Calls).is_empty());
    }

    #[test]
    fn implements_across_files() {
        let g = build(&[
            ("t.rs", "pub trait Tr { fn go(&self); }"),
            (
                "s.rs",
                "struct S; impl crate::t::Tr for S { fn go(&self) {} }",
            ),
            ("o.rs", "impl Tr for S {}"),
        ]);
        assert_eq!(edges(&g, EdgeKind::Implements), [pair("s.rs#S", "t.rs#Tr")]);
    }

    #[test]
    fn build_is_deterministic() {
        let files = [
            (
                "a.ts",
                "import { b } from './b';\nexport function a() { b(); }",
            ),
            ("b.ts", "export function b() { a(); }\nclass C extends D {}"),
        ];
        let dump = |g: &CodeGraph| {
            let nodes: Vec<Node> = g.graph().node_weights().cloned().collect();
            (
                nodes,
                edges(g, EdgeKind::Calls),
                edges(g, EdgeKind::Imports),
            )
        };
        assert_eq!(dump(&build(&files)), dump(&build(&files)));
    }
}
