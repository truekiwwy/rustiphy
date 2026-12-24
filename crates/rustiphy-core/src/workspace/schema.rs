//! Shared contracts: OpenAPI documents, Protobuf packages and GraphQL schemas.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::facts::{Facts, Field, Name, ProtoFile};

const METHODS: &[&str] = &[
    "get", "post", "put", "patch", "delete", "head", "options", "trace",
];
const ROOT_TYPES: &[&str] = &["Query", "Mutation", "Subscription"];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("built-in pattern is valid")
}

/// Offsets of the newlines of one source text, so that a line is found by search.
struct LineIndex {
    newlines: Vec<usize>,
}

impl LineIndex {
    fn new(src: &str) -> Self {
        Self {
            newlines: src.match_indices('\n').map(|(at, _)| at).collect(),
        }
    }

    /// The line, counted from 1, that holds `byte`.
    fn line(&self, byte: usize) -> u32 {
        self.newlines.partition_point(|&at| at < byte) as u32 + 1
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OpenApi {
    /// Path prefixes of its servers; empty when none is a literal.
    pub bases: Vec<String>,
    pub operations: Vec<Operation>,
    pub schemas: Vec<(String, u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Operation {
    pub method: String,
    pub path: String,
    pub id: Option<String>,
    pub start: u32,
    pub end: u32,
}

/// One `key: value` of a block mapping. Lines are 0-based, `end` is exclusive.
struct Entry<'s> {
    key: &'s str,
    value: &'s str,
    start: usize,
    end: usize,
}

/// Direct children of the mapping held by `lines[from..to]`. Indented JSON has
/// the same shape as block YAML once quotes and trailing commas are dropped.
///
/// shortcut: flow mappings and minified JSON yield nothing, use a YAML parser with
/// source positions if such contracts show up.
fn children<'s>(lines: &[&'s str], from: usize, to: usize) -> Vec<Entry<'s>> {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let content = |l: &str| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('#') && !matches!(t, "{" | "---")
    };
    let mut out: Vec<Entry> = Vec::new();
    let mut level = None;
    let mut end = to;
    for (i, line) in lines.iter().enumerate().take(to).skip(from) {
        if !content(line) {
            continue;
        }
        let at = indent(line);
        let level = *level.get_or_insert(at);
        if at < level {
            end = i;
            break;
        }
        if at > level {
            continue;
        }
        let Some((key, value)) = split_key(line.trim()) else {
            continue;
        };
        if let Some(last) = out.last_mut() {
            last.end = i;
        }
        out.push(Entry {
            key,
            value,
            start: i,
            end: to,
        });
    }
    if let Some(last) = out.last_mut() {
        last.end = end;
    }
    for e in &mut out {
        while e.end > e.start + 1 && !content(lines[e.end - 1]) {
            e.end -= 1;
        }
    }
    out
}

fn split_key(line: &str) -> Option<(&str, &str)> {
    let quote = line.chars().next().filter(|c| matches!(c, '"' | '\''));
    let (key, rest) = match quote {
        Some(q) => line[1..].split_once(q)?,
        None => {
            let at = line
                .find(": ")
                .or_else(|| line.strip_suffix(':').map(str::len))?;
            line.split_at(at)
        }
    };
    let value = rest.trim_start().strip_prefix(':')?.trim();
    Some((key, scalar(value)))
}

fn scalar(value: &str) -> &str {
    let value = value.trim().trim_end_matches(',');
    let value = value.split(" #").next().unwrap_or(value).trim();
    value.trim_matches(['"', '\''])
}

pub(super) fn openapi(src: &str) -> Option<OpenApi> {
    let lines: Vec<&str> = src.lines().collect();
    let top = children(&lines, 0, lines.len());
    top.iter()
        .find(|e| matches!(e.key, "openapi" | "swagger"))?;
    let mut doc = OpenApi::default();
    let mut servers = None;
    for e in &top {
        match e.key {
            "servers" => {
                servers = Some(
                    lines[e.start + 1..e.end]
                        .iter()
                        .filter_map(|l| {
                            let l = l.trim().trim_start_matches(['-', '{', ' ']);
                            split_key(l).filter(|(k, _)| *k == "url").map(|(_, v)| v)
                        })
                        .filter_map(server_base)
                        .collect::<Vec<String>>(),
                );
            }
            "basePath" => servers = Some(vec![e.value.trim_end_matches('/').to_owned()]),
            "paths" => {
                for path in children(&lines, e.start + 1, e.end) {
                    if path.key.starts_with('/') {
                        operations(&lines, &path, &mut doc.operations);
                    }
                }
            }
            "components" => {
                for part in children(&lines, e.start + 1, e.end) {
                    if part.key == "schemas" {
                        schemas(&lines, &part, &mut doc.schemas);
                    }
                }
            }
            "definitions" => schemas(&lines, e, &mut doc.schemas),
            _ => {}
        }
    }
    doc.bases = servers.unwrap_or_else(|| vec![String::new()]);
    doc.bases.sort();
    doc.bases.dedup();
    Some(doc)
}

fn operations(lines: &[&str], path: &Entry, out: &mut Vec<Operation>) {
    for op in children(lines, path.start + 1, path.end) {
        if !METHODS.contains(&op.key) {
            continue;
        }
        let id = children(lines, op.start + 1, op.end)
            .into_iter()
            .find(|e| e.key == "operationId")
            .map(|e| e.value.to_owned());
        out.push(Operation {
            method: op.key.to_ascii_uppercase(),
            path: path.key.to_owned(),
            id,
            start: op.start as u32 + 1,
            end: op.end as u32,
        });
    }
}

fn schemas(lines: &[&str], parent: &Entry, out: &mut Vec<(String, u32, u32)>) {
    let found = children(lines, parent.start + 1, parent.end);
    out.extend(
        found
            .into_iter()
            .map(|s| (s.key.to_owned(), s.start as u32 + 1, s.end as u32)),
    );
}

/// Path of a server URL; `None` when it holds a variable.
fn server_base(url: &str) -> Option<String> {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |at| &rest[at..]),
        None => url,
    };
    (!path.contains('{')).then(|| path.trim_end_matches('/').to_owned())
}

pub(super) fn proto(src: &str) -> ProtoFile {
    static PACKAGE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?m)^\s*package\s+([\w.]+)\s*;"));
    static GO: LazyLock<Regex> =
        LazyLock::new(|| regex(r#"(?m)^\s*option\s+go_package\s*=\s*"([^";]+)"#));
    let first = |r: &Regex| Some(r.captures(src)?[1].to_owned());
    ProtoFile {
        package: first(&PACKAGE).unwrap_or_default(),
        go_package: first(&GO),
    }
}

/// `mod pb { tonic::include_proto!("users.v1"); }`, or the file itself as the module.
pub(super) fn included_protos(rel: &str, src: &str) -> Vec<(String, String)> {
    static INCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        regex(r#"(?:mod\s+(\w+)\s*\{\s*)?(?:\w+::)*include_proto!\s*\(\s*"([\w.]+)"\s*\)"#)
    });
    let own = rel.trim_end_matches("/mod.rs").trim_end_matches(".rs");
    let own = own.rsplit('/').next().unwrap_or(own);
    INCLUDE
        .captures_iter(src)
        .map(|c| {
            let module = c.get(1).map_or(own, |m| m.as_str());
            (module.to_owned(), c[2].to_owned())
        })
        .collect()
}

/// String literals that name a contract file.
pub(super) fn contract_literals(src: &str, out: &mut Vec<Name>) {
    static PATHS: LazyLock<Regex> =
        LazyLock::new(|| regex(r#"["'`]([\w@./\\-]+\.(?:proto|graphqls?|gql|ya?ml|json))["'`]"#));
    let lines = LineIndex::new(src);
    for c in PATHS.captures_iter(src) {
        let m = c.get(1).expect("group 1 always takes part");
        out.push(Name {
            name: m.as_str().replace('\\', "/"),
            line: lines.line(m.start()),
        });
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Token<'s> {
    Name(&'s str),
    Punct(u8),
    Spread,
}

fn tokens(src: &str) -> Vec<(Token<'_>, usize)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let rest = &src[i..];
        let len = match b[i] {
            b'#' => rest.find('\n').unwrap_or(rest.len()),
            b'"' => {
                let quote = if rest.starts_with("\"\"\"") {
                    "\"\"\""
                } else {
                    "\""
                };
                let body = &rest[quote.len()..];
                body.find(quote)
                    .map_or(rest.len(), |at| at + 2 * quote.len())
            }
            // An interpolated fragment of a template string.
            b'$' if rest.starts_with("${") => rest.find('}').map_or(rest.len(), |at| at + 1),
            b'.' if rest.starts_with("...") => {
                out.push((Token::Spread, i));
                3
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let len = rest
                    .bytes()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    .count();
                out.push((Token::Name(&rest[..len]), i));
                len
            }
            c => {
                if c.is_ascii_punctuation() {
                    out.push((Token::Punct(c), i));
                }
                rest.chars().next().map_or(1, char::len_utf8)
            }
        };
        i += len;
        while !src.is_char_boundary(i) {
            i += 1;
        }
    }
    out
}

/// Root fields a GraphQL document defines or selects. `line` is where `src` starts.
pub(super) fn graphql_document(src: &str, line: u32, facts: &mut Facts) {
    let toks = tokens(src);
    let lines = LineIndex::new(src);
    let at = |byte: usize| line + lines.line(byte) - 1;
    let mut i = 0;
    while i < toks.len() {
        let (tok, start) = toks[i];
        i += 1;
        match tok {
            Token::Name(kind @ ("query" | "mutation" | "subscription")) => {
                let owner = match kind {
                    "query" => "Query",
                    "mutation" => "Mutation",
                    _ => "Subscription",
                };
                i = selection(src, &toks, i, owner, &at, facts);
            }
            Token::Punct(b'{') => i = selection(src, &toks, i - 1, "Query", &at, facts),
            Token::Name("fragment") => {
                if let [
                    (Token::Name(_), _),
                    (Token::Name("on"), _),
                    (Token::Name(ty), _),
                    ..,
                ] = toks[i..]
                {
                    facts.graphql_types.push(Name {
                        name: ty.to_owned(),
                        line: at(start),
                    });
                }
                i = skip_block(&toks, i);
            }
            Token::Name("type") => {
                let owner = match toks.get(i) {
                    Some((Token::Name(n), _)) => *n,
                    _ => continue,
                };
                if ROOT_TYPES.contains(&owner) {
                    fields(src, &toks, i, owner, &at, facts);
                }
                i = skip_block(&toks, i);
            }
            Token::Name("interface" | "input" | "enum" | "schema") => i = skip_block(&toks, i),
            _ => {}
        }
    }
}

/// Position of the next `{` outside parentheses, before another definition's body.
fn body(toks: &[(Token, usize)], from: usize) -> Option<usize> {
    let mut parens = 0;
    for (i, (t, _)) in toks.iter().enumerate().skip(from) {
        match t {
            Token::Punct(b'(') => parens += 1,
            Token::Punct(b')') => parens -= 1,
            Token::Punct(b'{') if parens == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn skip_block(toks: &[(Token, usize)], from: usize) -> usize {
    let Some(open) = body(toks, from) else {
        return toks.len();
    };
    let mut depth = 0;
    for (i, (t, _)) in toks.iter().enumerate().skip(open) {
        match t {
            Token::Punct(b'{') => depth += 1,
            Token::Punct(b'}') => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    toks.len()
}

/// Names directly inside the block opening at or after `from`, with what precedes
/// and follows each one, and the end of the block.
fn top_names<'s>(toks: &[(Token<'s>, usize)], from: usize) -> (Vec<(usize, &'s str)>, usize) {
    let end = skip_block(toks, from);
    let Some(open) = body(toks, from) else {
        return (Vec::new(), end);
    };
    let (mut depth, mut out) = (0, Vec::new());
    for (i, (t, _)) in toks.iter().enumerate().take(end).skip(open + 1) {
        match t {
            Token::Punct(b'{' | b'(' | b'[') => depth += 1,
            Token::Punct(b'}' | b')' | b']') => depth -= 1,
            Token::Name(n) if depth == 0 => out.push((i, *n)),
            _ => {}
        }
    }
    (out, end)
}

fn selection(
    src: &str,
    toks: &[(Token, usize)],
    from: usize,
    owner: &str,
    at: &dyn Fn(usize) -> u32,
    facts: &mut Facts,
) -> usize {
    let (names, end) = top_names(toks, from);
    for (i, name) in names {
        let before = toks[i - 1].0;
        let alias = toks.get(i + 1).map(|t| t.0) == Some(Token::Punct(b':'));
        // `...Fragment`, `... on Type` and `@directive` are not fields.
        let on = before == Token::Name("on") && toks[i - 2].0 == Token::Spread;
        if alias || on || matches!(before, Token::Spread | Token::Punct(b'@')) {
            continue;
        }
        facts
            .graphql_uses
            .push(field(src, toks[i].1, owner, name, at));
    }
    end
}

fn fields(
    src: &str,
    toks: &[(Token, usize)],
    from: usize,
    owner: &str,
    at: &dyn Fn(usize) -> u32,
    facts: &mut Facts,
) {
    for (i, name) in top_names(toks, from).0 {
        // A field is followed by its arguments or its type; a type name is not.
        let next = toks.get(i + 1).map(|t| t.0);
        let typed = toks[i - 1].0 == Token::Punct(b':');
        if !typed && matches!(next, Some(Token::Punct(b'(' | b':'))) {
            facts
                .graphql_fields
                .push(field(src, toks[i].1, owner, name, at));
        }
    }
}

fn field(src: &str, byte: usize, owner: &str, name: &str, at: &dyn Fn(usize) -> u32) -> Field {
    Field {
        owner: owner.to_owned(),
        name: name.to_owned(),
        line: at(byte),
        signature: src[byte..]
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = "openapi: 3.0.0\nservers:\n  - url: https://x.test/api/\npaths:\n  '/users/{id}':\n    # comment\n    get:\n      operationId: getUser\n      responses:\n        '200':\n          description: ok\n    parameters: []\n\n  /users:\n    post:\n      summary: |\n        get: nothing\ncomponents:\n  schemas:\n    User:\n      type: object\n    Error:\n      type: object\n";

    #[test]
    fn openapi_yaml_and_json_give_operations_with_lines() {
        let doc = openapi(YAML).unwrap();
        assert_eq!(doc.bases, ["/api"]);
        let ops: Vec<(&str, &str, u32, u32)> = doc
            .operations
            .iter()
            .map(|o| (o.method.as_str(), o.path.as_str(), o.start, o.end))
            .collect();
        assert_eq!(
            ops,
            [("GET", "/users/{id}", 7, 11), ("POST", "/users", 15, 17)]
        );
        assert_eq!(doc.operations[0].id.as_deref(), Some("getUser"));
        assert_eq!(doc.schemas[1], ("Error".to_owned(), 22, 23));

        let json = "{\n  \"swagger\": \"2.0\",\n  \"basePath\": \"/v1\",\n  \"paths\": {\n    \"/a\": {\n      \"get\": {\n        \"operationId\": \"a\"\n      }\n    }\n  },\n  \"definitions\": {\n    \"A\": {\n      \"type\": \"object\"\n    }\n  }\n}\n";
        let doc = openapi(json).unwrap();
        assert_eq!((doc.bases[0].as_str(), doc.operations.len()), ("/v1", 1));
        let op = &doc.operations[0];
        assert_eq!((op.start, op.end, op.id.as_deref()), (6, 8, Some("a")));
        assert_eq!(doc.schemas, [("A".to_owned(), 12, 14)]);
        assert!(openapi("name: ci\non: push\n").is_none());
    }

    #[test]
    fn graphql_fields_and_selections() {
        let mut f = Facts::default();
        graphql_document(
            "\"\"\"type Query { no: Int }\"\"\"\ntype Query {\n  user(id: ID!): User!\n  all: [User]\n}\ntype User { id: ID }\nextend type Mutation {\n  add(input: In): User\n}\n",
            1,
            &mut f,
        );
        let names: Vec<(String, String, u32)> = f
            .graphql_fields
            .iter()
            .map(|f| (f.owner.clone(), f.name.clone(), f.line))
            .collect();
        let row = |o: &str, n: &str, l| (o.to_owned(), n.to_owned(), l);
        assert_eq!(
            names,
            [
                row("Query", "user", 3),
                row("Query", "all", 4),
                row("Mutation", "add", 8)
            ]
        );
        graphql_document(
            "query A($id: ID!) @x {\n  me: user(id: $id) { id all }\n  ...F\n}\nmutation { add(input: {all: 1}) { id } }\nfragment F on Query { all }",
            10,
            &mut f,
        );
        let uses: Vec<(&str, u32)> = f
            .graphql_uses
            .iter()
            .map(|f| (f.name.as_str(), f.line))
            .collect();
        assert_eq!(uses, [("user", 11), ("add", 14)]);
        assert_eq!(f.graphql_types[0].name, "Query");
    }

    #[test]
    fn line_index_matches_a_count_of_newlines_before_each_byte() {
        let src = "a\n\nbé\nc\n\ncontinued";
        let index = LineIndex::new(src);
        let starts = src.char_indices().map(|(at, _)| at).chain([src.len()]);
        for byte in starts {
            let counted = src[..byte].matches('\n').count() as u32 + 1;
            assert_eq!(index.line(byte), counted, "byte {byte}");
        }
    }

    #[test]
    fn many_matches_keep_their_own_lines() {
        let mut src = String::new();
        for i in 0..2000 {
            src.push_str(&format!("const a{i} = 'x{i}.json';\n"));
        }
        let mut names = Vec::new();
        contract_literals(&src, &mut names);
        assert_eq!(names.len(), 2000);
        for (i, name) in names.iter().enumerate() {
            assert_eq!(name.name, format!("x{i}.json"));
            assert_eq!(name.line, i as u32 + 1);
        }

        // Field `f{i}` is on line `i + 2` of the document, which starts at line 5.
        let mut doc = String::from("type Query {\n");
        for i in 0..2000 {
            doc.push_str(&format!("  f{i}: Int\n"));
        }
        doc.push_str("}\n");
        let mut facts = Facts::default();
        graphql_document(&doc, 5, &mut facts);
        assert_eq!(facts.graphql_fields.len(), 2000);
        for (i, field) in facts.graphql_fields.iter().enumerate() {
            assert_eq!(field.name, format!("f{i}"));
            assert_eq!(field.line, i as u32 + 6);
        }
    }

    #[test]
    fn protos_and_their_rust_modules() {
        let p = proto(
            "syntax = \"proto3\";\npackage users.v1;\noption go_package = \"ex.com/users;users\";\n",
        );
        assert_eq!(p.package, "users.v1");
        assert_eq!(p.go_package.as_deref(), Some("ex.com/users"));
        let row = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            included_protos(
                "src/pb.rs",
                "tonic::include_proto!(\"a\");\npub mod v1 {\n  tonic::include_proto!(\"b.v1\");\n}"
            ),
            [row("pb", "a"), row("v1", "b.v1")]
        );
    }
}
