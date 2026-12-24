//! References that are not plain calls: functions and constants used as
//! values, JSX tags, and calls hidden in Rust macro arguments.

use std::collections::{BTreeSet, HashSet};

use tree_sitter::Node as Ts;

use crate::extract::{Scope, Target, field, target_of, text};
use crate::lang::Lang;
use crate::model::EdgeKind;

/// An ancestor of the node being visited, with its field in its own parent.
/// Kept on the walk's stack because `Node::parent` restarts from the root.
pub(crate) struct Frame<'t> {
    pub(crate) scope: usize,
    pub(crate) node: Ts<'t>,
    pub(crate) field: Option<&'t str>,
}

/// Value references of one file, and the local names that shadow them.
#[derive(Default)]
pub(crate) struct Values<'s> {
    refs: BTreeSet<(usize, EdgeKind, Target)>,
    bound: HashSet<(usize, &'s str)>,
}

impl<'s> Values<'s> {
    /// Records what `n`, named `at` in the last of `frames`, refers to or binds.
    pub(crate) fn visit<'t>(
        &mut self,
        lang: Lang,
        n: Ts,
        at: Option<&'t str>,
        frames: &[Frame<'t>],
        src: &'s str,
        scope: &Scope,
    ) {
        let Some(parent) = frames.last() else {
            return;
        };
        let id = parent.scope;
        match n.kind() {
            "identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {}
            "token_tree" => {
                let owner = frames.iter().rev().find(|f| f.node.kind() != "token_tree");
                // Attributes hold token trees too, but `cfg(all(..))` calls nothing.
                if owner.is_some_and(|f| matches!(f.node.kind(), "macro_invocation" | "macro_rule"))
                {
                    for (kind, t) in macro_refs(n, src, scope) {
                        self.refs.insert((id, kind, t));
                    }
                }
                return;
            }
            "jsx_opening_element" | "jsx_self_closing_element" => {
                // Lowercase tags are HTML.
                let tag = field(n, "name")
                    .filter(|t| text(*t, src).starts_with(|c: char| c.is_ascii_uppercase()))
                    .and_then(|t| target_of(t, src, scope));
                self.refs.extend(tag.map(|t| (id, EdgeKind::Calls, t)));
                return;
            }
            _ => return,
        }
        let name = text(n, src);
        let constant = is_constant_name(name);
        if !(lang == Lang::RUST && constant) && binds(at, frames) {
            if scope.local {
                self.bound.insert((id, name));
            }
            return;
        }
        // `a::LIMIT` and `this.run` are read from their last segment.
        let (expr, at, frames) = match (parent.node.kind(), at) {
            ("scoped_identifier", Some("name"))
            | ("attribute", Some("attribute"))
            | ("member_expression", Some("property")) => {
                (parent.node, parent.field, &frames[..frames.len() - 1])
            }
            ("scoped_identifier" | "token_tree", _)
            | ("const_item" | "static_item", Some("name")) => return,
            _ if n.kind() == "property_identifier" => return,
            _ => (n, at, frames),
        };
        if constant || is_value(at, frames) || n.kind() == "shorthand_property_identifier" {
            let target = target_of(expr, src, scope);
            self.refs.extend(target.map(|t| (id, EdgeKind::Uses, t)));
        }
    }

    /// Whether a bare `name` used in scope `from` is a parameter or local of that
    /// scope or of an enclosing one, so it does not name an import or a definition.
    pub(crate) fn shadowed(&self, scopes: &[Scope], from: usize, name: &str) -> bool {
        let mut at = Some(from);
        while let Some(s) = at {
            if self.bound.contains(&(s, name)) {
                return true;
            }
            at = scopes[s].parent;
        }
        false
    }

    /// References left once shadowed names are dropped, with the scope they start from.
    pub(crate) fn finish(
        self,
        scopes: &[Scope],
    ) -> impl Iterator<Item = (usize, EdgeKind, Target)> {
        let Self { refs, bound } = self;
        refs.into_iter().filter(move |(id, _, t)| {
            let mut at = t.hint.is_none().then_some(*id);
            while let Some(s) = at {
                if bound.contains(&(s, t.name.as_str())) {
                    return false;
                }
                at = scopes[s].parent;
            }
            true
        })
    }
}

/// `MAX_SIZE`: a constant by convention in all supported languages.
pub(crate) fn is_constant_name(name: &str) -> bool {
    name.len() > 1
        && name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && name.bytes().any(|c| c.is_ascii_uppercase())
        && !name.bytes().any(|c| c.is_ascii_lowercase())
}

/// Positions where an expression is passed on or stored rather than read.
fn is_value(at: Option<&str>, frames: &[Frame]) -> bool {
    let Some(parent) = frames.last() else {
        return false;
    };
    match parent.node.kind() {
        "arguments" | "argument_list" | "jsx_expression" | "decorator" | "array_expression"
        | "array" | "list" => true,
        "field_initializer" | "pair" | "keyword_argument" => at == Some("value"),
        _ => false,
    }
}

/// Whether a name at field `at` of the last frame declares a local variable.
fn binds<'t>(mut at: Option<&'t str>, frames: &[Frame<'t>]) -> bool {
    for f in frames.iter().rev() {
        match f.node.kind() {
            "tuple_pattern"
            | "slice_pattern"
            | "ref_pattern"
            | "reference_pattern"
            | "mut_pattern"
            | "captured_pattern"
            | "or_pattern"
            | "field_pattern"
            | "object_pattern"
            | "array_pattern"
            | "rest_pattern"
            | "pattern_list"
            | "list_pattern"
            | "list_splat_pattern"
            | "dictionary_splat_pattern" => {}
            "tuple_struct_pattern" | "struct_pattern" | "typed_parameter" if at != Some("type") => {
            }
            "pair_pattern" if at == Some("value") => {}
            "assignment_pattern" | "object_assignment_pattern" if at == Some("left") => {}
            "match_pattern" => return at != Some("condition"),
            "closure_parameters" | "formal_parameters" | "parameters" | "lambda_parameters"
            | "as_pattern_target" => return true,
            "let_declaration" | "let_condition" | "for_expression" | "parameter"
            | "required_parameter" | "optional_parameter" => return at == Some("pattern"),
            "arrow_function" | "catch_clause" => return at == Some("parameter"),
            "variable_declarator"
            | "default_parameter"
            | "typed_default_parameter"
            | "named_expression" => return at == Some("name"),
            "assignment"
            | "augmented_assignment"
            | "for_statement"
            | "for_in_clause"
            | "for_in_statement" => return at == Some("left"),
            _ => return false,
        }
        at = f.field;
    }
    false
}

/// Calls and constants among the direct tokens of a macro argument list.
/// Tokens carry no syntax, so only `name(`, `.name(` and `path::name(` count.
fn macro_refs(tree: Ts, src: &str, scope: &Scope) -> Vec<(EdgeKind, Target)> {
    let mut cursor = tree.walk();
    let tokens: Vec<Ts> = tree.children(&mut cursor).collect();
    let at = |i: Option<usize>| i.and_then(|i| tokens.get(i)).map_or("", |t| text(*t, src));
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind() != "identifier" {
            continue;
        }
        let name = text(*t, src);
        let before = at(i.checked_sub(1));
        let next = tokens.get(i + 1);
        let called =
            next.is_some_and(|n| n.kind() == "token_tree" && text(*n, src).starts_with('('));
        let kind = if called && !matches!(before, "fn" | "struct" | "enum" | "union") {
            EdgeKind::Calls
        } else if is_constant_name(name) && !matches!(before, "." | "const" | "static") {
            EdgeKind::Uses
        } else {
            continue;
        };
        let qualified = matches!(before, "." | "::");
        let owner = if qualified { at(i.checked_sub(2)) } else { "" };
        let hint = match owner {
            "self" | "Self" => scope.owner.clone(),
            "crate" | "super" => None,
            o => Some(o)
                .filter(|o| o.starts_with(|c: char| c.is_alphabetic() || c == '_'))
                .map(str::to_owned),
        };
        out.push((
            kind,
            Target {
                name: name.to_owned(),
                hint,
                member: before == "." && owner != "self",
                typed: false,
            },
        ));
    }
    out
}
