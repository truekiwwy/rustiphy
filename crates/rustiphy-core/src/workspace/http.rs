//! HTTP routes and client calls read from syntax trees. Only literals count: a
//! path, prefix or method built at run time is recorded as unknown, not guessed.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use tree_sitter::Node as Ts;

use super::facts::{DYNAMIC, Facts, HttpCall, HttpClient, Mount, Name, Reference, Route, Router};
use super::schema;
use crate::extract::{field, named_children, text};
use crate::imports::{self, DEFAULT, Import, js_module};
use crate::lang::Lang;

/// Without one of these words a file declares no route and calls no API.
const HINTS: &[&str] = &[
    "fetch",
    "axios",
    "reqwest",
    "requests",
    "httpx",
    "axum",
    "actix_web",
    "express",
    "Router",
    "astify",
    "FastAPI",
    "Flask",
    "Blueprint",
    "graphql",
    "gql",
    "schemas",
    "Query",
    "Mutation",
    "Subscription",
];
const VERBS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options"];

pub(super) fn extract(rel: &str, lang: Lang, src: &str, facts: &mut Facts) {
    if !HINTS.iter().any(|h| src.contains(h)) {
        return;
    }
    let Some(tree) = lang.parse(src) else {
        return;
    };
    let mut nodes = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        if cursor.node().is_named() {
            nodes.push(cursor.node());
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    let mut file = File {
        rel,
        src,
        consts: HashMap::new(),
        shadowed: shadowing(&nodes, src),
        imports: HashMap::new(),
        facts,
    };
    match lang {
        Lang::RUST => file.rust(&nodes),
        Lang::PYTHON => file.python(&nodes),
        _ => file.javascript(&nodes),
    }
}

struct File<'s, 'f> {
    rel: &'s str,
    src: &'s str,
    /// String constants; `None` once a name has two values.
    consts: HashMap<&'s str, Option<String>>,
    /// Names the file binds as a parameter or local: they hide a constant of the same name.
    shadowed: HashSet<&'s str>,
    imports: HashMap<String, Reference>,
    facts: &'f mut Facts,
}

fn start(n: Ts) -> u32 {
    n.start_position().row as u32 + 1
}

fn end(n: Ts) -> u32 {
    n.end_position().row as u32 + 1
}

fn args(call: Ts) -> Vec<Ts> {
    let list = field(call, "arguments").map(named_children);
    let mut list = list.unwrap_or_default();
    list.retain(|a| !a.kind().contains("comment"));
    list
}

fn ancestors(n: Ts) -> impl Iterator<Item = Ts> {
    std::iter::successors(n.parent(), Ts::parent)
}

/// `text` without one pair of matching quotes around it.
fn unquoted(text: &str) -> &str {
    let mut chars = text.chars();
    match (chars.next(), chars.next_back()) {
        (Some(q @ ('"' | '\'' | '`')), Some(last)) if last == q => &text[1..text.len() - 1],
        _ => text,
    }
}

/// Names bound as a parameter or as a local (`let`, `var`, a non-`const`
/// declarator) anywhere in the file. A constant of the same name is not
/// trusted in such a file, because the binding shadows it.
fn shadowing<'s>(nodes: &[Ts], src: &'s str) -> HashSet<&'s str> {
    let mut out = HashSet::new();
    let mut bind = |n: Option<Ts>| {
        if let Some(n) = n.filter(|n| n.kind() == "identifier") {
            out.insert(text(n, src));
        }
    };
    for &n in nodes {
        match n.kind() {
            "required_parameter" | "optional_parameter" | "parameter" | "let_declaration" => {
                bind(field(n, "pattern"));
            }
            "arrow_function" => bind(field(n, "parameter")),
            "default_parameter" | "typed_default_parameter" => bind(field(n, "name")),
            "typed_parameter" => bind(n.named_child(0)),
            "formal_parameters" | "parameters" | "lambda_parameters" => {
                for c in named_children(n) {
                    bind(Some(c));
                }
            }
            "variable_declarator" => {
                let constant = n.parent().is_some_and(|p| text(p, src).starts_with("const"));
                if !constant {
                    bind(field(n, "name"));
                }
            }
            _ => {}
        }
    }
    out
}

impl<'s> File<'s, '_> {
    fn text(&self, n: Ts) -> &'s str {
        text(n, self.src)
    }

    /// The value of the string constant `name`, unless a binding shadows it.
    fn constant_named(&self, name: &str) -> Option<String> {
        if self.shadowed.contains(name) {
            return None;
        }
        self.consts.get(name).cloned().flatten()
    }

    fn constant(&mut self, name: Ts, value: Ts) {
        let value = self.string(value).filter(|v| !v.contains(DYNAMIC));
        match self.consts.entry(text(name, self.src)) {
            Entry::Vacant(v) => {
                v.insert(value);
            }
            Entry::Occupied(mut o) if *o.get() != value => {
                o.insert(None);
            }
            Entry::Occupied(_) => {}
        }
    }

    /// A string expression with [`DYNAMIC`] for each part known at run time
    /// only; `None` when nothing says it is a string.
    fn string(&self, n: Ts) -> Option<String> {
        let dynamic = || DYNAMIC.to_string();
        match n.kind() {
            "string" | "template_string" | "string_literal" | "raw_string_literal" => {
                let mut out = String::new();
                for c in named_children(n) {
                    match c.kind() {
                        "string_fragment" | "string_content" | "escape_sequence" => {
                            out.push_str(self.text(c))
                        }
                        "template_substitution" | "interpolation" => {
                            let inner = c.named_child(0).and_then(|e| self.string(e));
                            out.push_str(&inner.unwrap_or_else(dynamic));
                        }
                        "string_start" | "string_end" => {}
                        _ => out.push(DYNAMIC),
                    }
                }
                Some(out)
            }
            "identifier" => self.constant_named(self.text(n)),
            "binary_expression" | "binary_operator" => {
                let op = field(n, "operator").map(|o| self.text(o));
                let sides = [field(n, "left")?, field(n, "right")?].map(|s| self.string(s));
                if op != Some("+") || sides.iter().all(Option::is_none) {
                    return None;
                }
                Some(sides.map(|s| s.unwrap_or_else(dynamic)).concat())
            }
            "reference_expression" => self.string(field(n, "value")?),
            "parenthesized_expression" | "as_expression" => self.string(n.named_child(0)?),
            "macro_invocation" => {
                if self.text(field(n, "macro")?) != "format" {
                    return None;
                }
                let args = named_children(n)
                    .into_iter()
                    .find(|c| c.kind() == "token_tree")?;
                let template = args
                    .named_child(0)
                    .filter(|t| t.kind() == "string_literal")?;
                let mut out = String::new();
                let mut rest = self.string(template)?;
                while let Some(open) = rest.find('{') {
                    out.push_str(&rest[..open]);
                    let close = open + rest[open..].find('}')?;
                    let known = self.constant_named(&rest[open + 1..close]);
                    out.push_str(&known.unwrap_or_else(dynamic));
                    rest.drain(..=close);
                }
                Some(out + &rest)
            }
            _ => None,
        }
    }

    /// A string whose whole value is in the source.
    fn literal(&self, n: Ts) -> Option<String> {
        self.string(n).filter(|s| !s.contains(DYNAMIC))
    }

    fn router(&mut self, key: &str, root: bool, prefix: Option<String>) {
        let new = Router {
            key: key.to_owned(),
            root,
            prefix,
        };
        match self.facts.routers.iter_mut().find(|r| r.key == key) {
            // Two routers under one name: which one a route belongs to is unknown.
            Some(known) if *known != new => {
                known.root = false;
                known.prefix = None;
            }
            Some(_) => {}
            None => self.facts.routers.push(new),
        }
    }

    fn has_router(&self, key: &str) -> bool {
        self.facts.routers.iter().any(|r| r.key == key)
    }

    fn import(&mut self, i: Import) {
        if let (Some(local), Some(module)) = (i.local, i.module) {
            let name = if i.namespace {
                imports::STAR.to_owned()
            } else {
                i.target
            };
            let module = Some(module);
            self.imports.insert(local, Reference { name, module });
        }
    }

    /// The router `n` names: a local, an import, or `module.router`.
    fn reference(&self, n: Ts) -> Option<Reference> {
        match n.kind() {
            "identifier" => {
                let name = self.text(n);
                Some(
                    self.imports
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| Reference {
                            name: name.to_owned(),
                            module: None,
                        }),
                )
            }
            "member_expression" | "attribute" => {
                let object = self.imports.get(self.text(field(n, "object")?))?;
                let name = field(n, "property").or_else(|| field(n, "attribute"))?;
                let module = object.module.as_deref()?;
                // `from app import users` then `users.router`: `users` is a submodule.
                let module = if object.name == imports::STAR {
                    module.to_owned()
                } else {
                    format!("{module}/{}", object.name)
                };
                Some(Reference {
                    name: self.text(name).to_owned(),
                    module: Some(module),
                })
            }
            "call_expression" => Some(Reference {
                name: DEFAULT.to_owned(),
                module: Some(self.required(n)?),
            }),
            _ => None,
        }
    }

    /// Module of `require("./x")`.
    fn required(&self, call: Ts) -> Option<String> {
        if self.text(field(call, "function")?) != "require" {
            return None;
        }
        js_module(self.rel, &self.literal(*args(call).first()?)?, None)
    }

    fn handler(&self, n: Ts) -> Option<String> {
        let name = match n.kind() {
            "identifier" => n,
            "member_expression" => field(n, "property")?,
            "scoped_identifier" => field(n, "name")?,
            "generic_function" => return self.handler(field(n, "function")?),
            _ => return None,
        };
        Some(self.text(name).to_owned())
    }

    // JavaScript and TypeScript

    fn javascript(&mut self, nodes: &[Ts<'s>]) {
        for &n in nodes {
            match n.kind() {
                "import_statement" => {
                    let found = imports::js(n, self.src, self.rel, None);
                    found
                        .into_iter()
                        .flat_map(|f| f.list)
                        .for_each(|i| self.import(i));
                }
                "variable_declarator" => self.js_variable(n),
                "export_statement" => {
                    let value = field(n, "value")
                        .or_else(|| field(n, "declaration").and_then(|d| field(d, "name")));
                    let default = (0..n.child_count())
                        .filter_map(|i| n.child(i))
                        .any(|c| c.kind() == "default");
                    if default {
                        self.default_export(value);
                    }
                }
                "assignment_expression"
                    if field(n, "left").is_some_and(|l| self.text(l) == "module.exports") =>
                {
                    self.default_export(field(n, "right"));
                }
                _ => {}
            }
        }
        for &n in nodes {
            match n.kind() {
                "call_expression" => {
                    self.js_graphql(n);
                    if self.js_mount(n).is_none()
                        && self.js_route(n).is_none()
                        && self.js_call(n).is_none()
                    {
                        self.js_route_object(n);
                    }
                }
                "pair" => {
                    self.js_resolver(n);
                }
                "subscript_expression" => {
                    self.js_schema_type(n, field(n, "object"), field(n, "index"));
                }
                "lookup_type" => self.js_schema_type(n, n.named_child(0), n.named_child(1)),
                _ => {}
            }
        }
    }

    fn default_export(&mut self, value: Option<Ts>) {
        self.facts.default_export = Some(match value {
            Some(v) if v.kind() == "identifier" => self.text(v).to_owned(),
            _ => DEFAULT.to_owned(),
        });
    }

    fn js_variable(&mut self, n: Ts<'s>) {
        let (Some(name), Some(value)) = (field(n, "name"), field(n, "value")) else {
            return;
        };
        if name.kind() != "identifier" {
            return;
        }
        let constant = n
            .parent()
            .is_some_and(|p| self.text(p).starts_with("const"));
        if constant {
            self.constant(name, value);
        }
        if value.kind() != "call_expression" {
            return;
        }
        let local = self.text(name);
        if let Some(module) = self.required(value) {
            let name = DEFAULT.to_owned();
            let module = Some(module);
            self.imports
                .insert(local.to_owned(), Reference { name, module });
            return;
        }
        let Some(function) = field(value, "function") else {
            return;
        };
        match self.text(function) {
            "express" | "fastify" | "Fastify" | "require('fastify')" | "require(\"fastify\")" => {
                self.router(local, true, Some(String::new()));
            }
            "Router" | "express.Router" => self.router(local, false, Some(String::new())),
            "axios.create" => {
                let base = match args(value).first() {
                    None => Some(String::new()),
                    Some(o) => match self.property(*o, "baseURL") {
                        Property::Value(v) => self.literal(v),
                        Property::Absent => Some(String::new()),
                        Property::Unknown => None,
                    },
                };
                let name = local.to_owned();
                self.facts.clients.push(HttpClient { name, base });
            }
            _ => {}
        }
    }

    fn property<'t>(&self, object: Ts<'t>, key: &str) -> Property<'t> {
        if object.kind() != "object" {
            return Property::Unknown;
        }
        let mut spread = false;
        for c in named_children(object) {
            match c.kind() {
                "pair" => {
                    let name = field(c, "key").map(|k| self.text(k).trim_matches(['"', '\'']));
                    if let (true, Some(v)) = (name == Some(key), field(c, "value")) {
                        return Property::Value(v);
                    }
                }
                "shorthand_property_identifier" if self.text(c) == key => {
                    return Property::Value(c);
                }
                "spread_element" => spread = true,
                _ => {}
            }
        }
        if spread {
            Property::Unknown
        } else {
            Property::Absent
        }
    }

    /// Key of the router `n` holds: a known variable, or the instance a plugin
    /// function takes as its first parameter.
    fn js_receiver(&mut self, n: Ts) -> Option<String> {
        if n.kind() != "identifier" {
            return None;
        }
        let name = self.text(n);
        if self.has_router(name) {
            return Some(name.to_owned());
        }
        let plugin = ancestors(n).find_map(|f| {
            let params = field(f, "parameters")
                .and_then(|p| p.named_child(0))
                .or_else(|| field(f, "parameter"))?;
            let first = field(params, "pattern").unwrap_or(params);
            (self.text(first) == name).then_some(f)
        })?;
        let key = match field(plugin, "name") {
            Some(own) => self.text(own),
            None => match plugin
                .parent()
                .filter(|p| p.kind() == "variable_declarator")
            {
                Some(var) => self.text(field(var, "name")?),
                None => DEFAULT,
            },
        }
        .to_owned();
        if !self.has_router(&key) {
            self.router(&key, false, Some(String::new()));
        }
        Some(key)
    }

    fn js_member<'t>(&self, call: Ts<'t>) -> Option<(Ts<'t>, &'s str)> {
        let f = field(call, "function").filter(|f| f.kind() == "member_expression")?;
        Some((field(f, "object")?, self.text(field(f, "property")?)))
    }

    /// `app.use("/api", router)` and `fastify.register(routes, { prefix })`.
    fn js_mount(&mut self, n: Ts) -> Option<()> {
        let (object, method) = self.js_member(n)?;
        if !matches!(method, "use" | "register") {
            return None;
        }
        let args = args(n);
        let first = *args.first()?;
        let (child, prefix) = if method == "register" {
            let prefix = match args.get(1).map(|o| self.property(*o, "prefix")) {
                None | Some(Property::Absent) => Some(String::new()),
                Some(Property::Value(v)) => self.literal(v),
                Some(Property::Unknown) => None,
            };
            (first, prefix)
        } else {
            let child = *args.last()?;
            let prefix = match first.kind() {
                _ if args.len() == 1 => Some(String::new()),
                // `app.use(cors(), router)` and `app.use(auth, router)`: middleware first.
                "call_expression" => Some(String::new()),
                "identifier" if self.is_function(first) => Some(String::new()),
                _ => self.literal(first),
            };
            (child, prefix)
        };
        let child = self.reference(child)?;
        let parent = self.js_receiver(object)?;
        self.facts.mounts.push(Mount {
            parent,
            prefix,
            child,
            replaces: false,
        });
        Some(())
    }

    /// Whether the file imports or defines `n` as something else than a string.
    fn is_function(&self, n: Ts) -> bool {
        self.imports.contains_key(self.text(n))
            || ancestors(n).last().is_some_and(|root| {
                named_children(root)
                    .iter()
                    .any(|c| field(*c, "name").is_some_and(|x| self.text(x) == self.text(n)))
            })
    }

    /// `router.get("/x", handler)` and `router.route("/x").get(handler)`.
    fn js_route(&mut self, n: Ts) -> Option<()> {
        let (object, method) = self.js_member(n)?;
        if !VERBS.contains(&method) && method != "all" {
            return None;
        }
        let list = args(n);
        let handler = *list.last()?;
        let mut base = object;
        while base.kind() == "call_expression" {
            let (inner, name) = self.js_member(base)?;
            if name == "route" {
                break;
            }
            base = inner;
        }
        let (receiver, path) = if base.kind() == "call_expression" {
            (self.js_member(base)?.0, *args(base).first()?)
        } else if list.len() >= 2 {
            (object, list[0])
        } else {
            return None;
        };
        // Without a string this is `cache.get(key, fallback)` or a dynamic path.
        let path = self
            .literal(path)
            .filter(|p| p.is_empty() || p.starts_with(['/', '*']))?;
        let router = self.js_receiver(receiver)?;
        self.facts.routes.push(Route {
            method: verb(method),
            path,
            router,
            handler: self.handler(handler),
            start: start(n),
            end: end(n),
        });
        Some(())
    }

    /// `fastify.route({ method: "GET", url: "/x", handler })`.
    fn js_route_object(&mut self, n: Ts) -> Option<()> {
        let (object, method) = self.js_member(n)?;
        let options = *args(n).first().filter(|_| method == "route")?;
        let Property::Value(url) = self.property(options, "url") else {
            return None;
        };
        let Property::Value(methods) = self.property(options, "method") else {
            return None;
        };
        let path = self.literal(url)?;
        let handler = match self.property(options, "handler") {
            Property::Value(h) if h.kind() == "shorthand_property_identifier" => {
                Some(self.text(h).to_owned())
            }
            Property::Value(h) => self.handler(h),
            _ => None,
        };
        let router = self.js_receiver(object)?;
        let methods = match methods.kind() {
            "array" => named_children(methods),
            _ => vec![methods],
        };
        for m in methods {
            let route = Route {
                method: self.literal(m)?.to_ascii_uppercase(),
                path: path.clone(),
                router: router.clone(),
                handler: handler.clone(),
                start: start(n),
                end: end(n),
            };
            self.facts.routes.push(route);
        }
        Some(())
    }

    /// `fetch(url, { method })`, `axios.get(url)`, `axios({ url })`, `client.get(url)`.
    fn js_call(&mut self, n: Ts) -> Option<()> {
        let function = field(n, "function")?;
        let list = args(n);
        let first = *list.first()?;
        let mut client = None;
        let (method, url) = match self.text(function) {
            "fetch" | "window.fetch" | "globalThis.fetch" => {
                let method = match list.get(1) {
                    None => Property::Absent,
                    Some(o) => self.property(*o, "method"),
                };
                (self.method(method), first)
            }
            "axios" | "axios.request" if first.kind() == "object" => {
                let Property::Value(url) = self.property(first, "url") else {
                    return None;
                };
                (self.method(self.property(first, "method")), url)
            }
            _ => {
                let (object, verb_name) = self.js_member(n)?;
                if !VERBS.contains(&verb_name) || object.kind() != "identifier" {
                    return None;
                }
                let name = self.text(object);
                if name != "axios" {
                    let own = self.facts.clients.iter().any(|c| c.name == name);
                    if !own && !self.imports.contains_key(name) {
                        return None;
                    }
                    client = self.reference(object);
                }
                (Some(verb(verb_name)), first)
            }
        };
        self.facts.calls.push(HttpCall {
            method,
            url: self.string(url).unwrap_or_else(|| DYNAMIC.to_string()),
            client,
            line: start(n),
        });
        Some(())
    }

    fn method(&self, p: Property) -> Option<String> {
        match p {
            Property::Absent => Some("GET".to_owned()),
            Property::Value(v) => self.literal(v).map(|m| m.to_ascii_uppercase()),
            Property::Unknown => None,
        }
    }

    /// gql`query { user }` and `gql("...")`.
    fn js_graphql(&mut self, n: Ts) {
        let tag = field(n, "function").map(|f| self.text(f));
        if !matches!(tag, Some("gql" | "graphql")) {
            return;
        }
        let Some(arg) = field(n, "arguments") else {
            return;
        };
        let doc = if arg.kind() == "template_string" {
            Some(arg)
        } else {
            arg.named_child(0)
        };
        if let Some(doc) = doc.filter(|d| matches!(d.kind(), "template_string" | "string")) {
            let raw = self.text(doc);
            let body = if doc.kind() == "string" {
                unquoted(raw)
            } else {
                raw.trim_matches('`')
            };
            schema::graphql_document(body, start(doc), self.facts);
        }
    }

    /// `Query: { user: ... }` in a resolver map. Quoted keys count as their name.
    fn js_resolver(&mut self, n: Ts) -> Option<()> {
        let owner = self.text(field(n, "key")?).trim_matches(['"', '\'']);
        let map = field(n, "value").filter(|v| v.kind() == "object")?;
        if !matches!(owner, "Query" | "Mutation" | "Subscription") {
            return None;
        }
        for c in named_children(map) {
            let name = match c.kind() {
                "pair" => field(c, "key"),
                "method_definition" => field(c, "name"),
                "shorthand_property_identifier" => Some(c),
                _ => None,
            };
            if let Some(name) = name {
                self.facts.resolvers.push(super::facts::Field {
                    owner: owner.to_owned(),
                    name: self.text(name).trim_matches(['"', '\'']).to_owned(),
                    line: start(c),
                    signature: String::new(),
                });
            }
        }
        Some(())
    }

    /// `components["schemas"]["User"]`, as generated by openapi-typescript.
    fn js_schema_type(&mut self, n: Ts, object: Option<Ts>, index: Option<Ts>) {
        let (Some(object), Some(index)) = (object, index) else {
            return;
        };
        if matches!(
            self.text(object),
            r#"components["schemas"]"# | "components['schemas']"
        ) {
            self.facts.schema_uses.push(Name {
                name: self.text(index).trim_matches(['"', '\'']).to_owned(),
                line: start(n),
            });
        }
    }

    // Python

    fn python(&mut self, nodes: &[Ts<'s>]) {
        for &n in nodes {
            match n.kind() {
                "import_statement" | "import_from_statement" => {
                    let found = imports::python(n, self.src, self.rel, false);
                    found
                        .into_iter()
                        .flat_map(|f| f.list)
                        .for_each(|i| self.import(i));
                }
                "assignment" => self.py_assignment(n),
                _ => {}
            }
        }
        for &n in nodes {
            match n.kind() {
                "call" => {
                    if self.py_mount(n).is_none() {
                        self.py_call(n);
                    }
                }
                "decorated_definition" => {
                    for d in named_children(n)
                        .into_iter()
                        .filter(|c| c.kind() == "decorator")
                    {
                        self.py_route(n, d);
                    }
                }
                _ => {}
            }
        }
    }

    fn keyword<'t>(&self, call: Ts<'t>, name: &str) -> Property<'t> {
        let mut spread = false;
        for a in args(call) {
            match a.kind() {
                "keyword_argument" if field(a, "name").is_some_and(|k| self.text(k) == name) => {
                    return field(a, "value").map_or(Property::Unknown, Property::Value);
                }
                "dictionary_splat" => spread = true,
                _ => {}
            }
        }
        if spread {
            Property::Unknown
        } else {
            Property::Absent
        }
    }

    /// A prefix argument: empty when absent, `None` when built at run time.
    fn py_prefix(&self, call: Ts, name: &str) -> Option<String> {
        match self.keyword(call, name) {
            Property::Absent => Some(String::new()),
            Property::Value(v) => self.literal(v),
            Property::Unknown => None,
        }
    }

    fn py_assignment(&mut self, n: Ts<'s>) {
        let (Some(left), Some(value)) = (field(n, "left"), field(n, "right")) else {
            return;
        };
        if left.kind() != "identifier" {
            return;
        }
        self.constant(left, value);
        let Some(class) = field(value, "function").filter(|_| value.kind() == "call") else {
            return;
        };
        let class = self.text(class);
        let (root, prefix) = match class.rsplit('.').next().unwrap_or(class) {
            // `root_path` is what a proxy strips, not a prefix of the routes.
            "FastAPI" | "Flask" => (true, Some(String::new())),
            "APIRouter" => (false, self.py_prefix(value, "prefix")),
            "Blueprint" => (false, self.py_prefix(value, "url_prefix")),
            _ => return,
        };
        let key = self.text(left);
        self.router(key, root, prefix);
    }

    fn py_member<'t>(&self, call: Ts<'t>) -> Option<(Ts<'t>, &'s str)> {
        let f = field(call, "function").filter(|f| f.kind() == "attribute")?;
        Some((field(f, "object")?, self.text(field(f, "attribute")?)))
    }

    fn py_mount(&mut self, n: Ts) -> Option<()> {
        let (object, method) = self.py_member(n)?;
        let keyword = match method {
            "include_router" => "prefix",
            "register_blueprint" => "url_prefix",
            _ => return None,
        };
        let child = self.reference(*args(n).first()?)?;
        self.facts.mounts.push(Mount {
            parent: self.text(object).to_owned(),
            prefix: self.py_prefix(n, keyword),
            child,
            replaces: keyword == "url_prefix"
                && !matches!(self.keyword(n, keyword), Property::Absent),
        });
        Some(())
    }

    fn py_route(&mut self, definition: Ts, decorator: Ts) -> Option<()> {
        let call = decorator.named_child(0).filter(|c| c.kind() == "call")?;
        let (object, method) = self.py_member(call)?;
        let router = self.text(object);
        if !self.has_router(router) {
            return None;
        }
        let methods = match method {
            "route" | "api_route" => match self.keyword(call, "methods") {
                Property::Absent => vec!["GET".to_owned()],
                Property::Value(list) => named_children(list)
                    .into_iter()
                    .map(|m| Some(self.literal(m)?.to_ascii_uppercase()))
                    .collect::<Option<_>>()?,
                Property::Unknown => return None,
            },
            _ if VERBS.contains(&method) => vec![verb(method)],
            _ => return None,
        };
        let path = match args(call)
            .first()
            .filter(|a| a.kind() != "keyword_argument")
        {
            Some(first) => self.literal(*first)?,
            None => match self.keyword(call, "path") {
                Property::Value(v) => self.literal(v)?,
                _ => return None,
            },
        };
        let name = field(field(definition, "definition")?, "name")?;
        for method in methods {
            self.facts.routes.push(Route {
                method,
                path: path.clone(),
                router: router.to_owned(),
                handler: Some(self.text(name).to_owned()),
                start: start(definition),
                end: end(definition),
            });
        }
        Some(())
    }

    /// `requests.get(url)` and `httpx.get(url)`.
    fn py_call(&mut self, n: Ts) -> Option<()> {
        let (object, method) = self.py_member(n)?;
        if !matches!(self.text(object), "requests" | "httpx") || !VERBS.contains(&method) {
            return None;
        }
        let url = self.string(*args(n).first()?);
        self.facts.calls.push(HttpCall {
            method: Some(verb(method)),
            url: url.unwrap_or_else(|| DYNAMIC.to_string()),
            client: None,
            line: start(n),
        });
        Some(())
    }

    // Rust

    fn rust(&mut self, nodes: &[Ts<'s>]) {
        for &n in nodes {
            if matches!(n.kind(), "const_item" | "static_item") {
                if let (Some(name), Some(value)) = (field(n, "name"), field(n, "value")) {
                    self.constant(name, value);
                }
            }
        }
        let server = self.src.contains("axum") || self.src.contains("actix_web");
        let client = self.src.contains("reqwest");
        for &n in nodes {
            match n.kind() {
                "call_expression" => {
                    if server {
                        self.rust_chain(n);
                    }
                    if client {
                        self.rust_call(n);
                    }
                }
                "attribute_item" if self.src.contains("actix_web") => {
                    self.rust_attribute(n);
                }
                _ => {}
            }
        }
    }

    fn rust_method<'t>(&self, call: Ts<'t>) -> Option<(Ts<'t>, &'s str)> {
        let f = field(call, "function")?;
        let f = if f.kind() == "generic_function" {
            field(f, "function")?
        } else {
            f
        };
        (f.kind() == "field_expression").then_some(())?;
        Some((field(f, "value")?, self.text(field(f, "field")?)))
    }

    /// `.route()`, `.nest()`, `.merge()`, `.service()` and `.configure()`.
    fn rust_chain(&mut self, n: Ts) -> Option<()> {
        let (_, method) = self.rust_method(n)?;
        let list = args(n);
        match (method, list.as_slice()) {
            ("route", [path, handlers]) => {
                let path = self.literal(*path)?;
                let handlers = self.rust_handlers(*handlers);
                self.rust_routes(n, list[0], &path, handlers)
            }
            // Actix: `web::resource("/x").route(web::get().to(handler))`.
            ("route", [handlers]) => {
                let handlers = self.rust_handlers(*handlers);
                self.rust_routes(n, list[0], "", handlers)
            }
            ("nest", [prefix, child]) => {
                let prefix = self.literal(*prefix);
                self.rust_mount(n, prefix, *child)
            }
            ("merge" | "service" | "configure", [child]) => {
                self.rust_mount(n, Some(String::new()), *child)
            }
            _ => None,
        }
    }

    fn rust_routes(
        &mut self,
        call: Ts,
        first: Ts,
        path: &str,
        handlers: Vec<(String, Option<String>)>,
    ) -> Option<()> {
        if handlers.is_empty() {
            return None;
        }
        let (router, prefix) = self.rust_place(call)?;
        let path = format!("{}/{}", prefix?, path.trim_start_matches('/'));
        for (method, handler) in handlers {
            self.facts.routes.push(Route {
                method,
                path: path.clone(),
                router: router.clone(),
                handler,
                start: start(first),
                end: end(call),
            });
        }
        Some(())
    }

    /// `get(a).post(b)` or `web::get().to(a)`: methods with their handlers.
    fn rust_handlers(&self, n: Ts) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        let mut at = Some(n);
        let mut to = None;
        while let Some(call) = at.filter(|c| c.kind() == "call_expression") {
            let (next, name) = match self.rust_method(call) {
                Some((receiver, name)) => (Some(receiver), name),
                None => {
                    let f = field(call, "function").map_or("", |f| self.text(f));
                    (None, f.rsplit("::").next().unwrap_or(f))
                }
            };
            let first = args(call).first().and_then(|a| self.handler(*a));
            if name == "to" {
                to = first;
            } else if VERBS.contains(&name) || name == "any" {
                let method = if name == "any" {
                    "ANY".to_owned()
                } else {
                    verb(name)
                };
                out.push((method, first.or_else(|| to.take())));
            }
            at = next;
        }
        out.reverse();
        out
    }

    fn rust_mount(&mut self, call: Ts, prefix: Option<String>, child: Ts) -> Option<()> {
        let mut target = child;
        // `users::routes().with_state(s)`; an inline router is placed by its own calls.
        while let Some((receiver, _)) = self.rust_method(target) {
            target = receiver;
        }
        if target.kind() == "call_expression" {
            target = field(target, "function")?;
        }
        let (parent, outer) = self.rust_place(call)?;
        let child = match target.kind() {
            "identifier" => {
                let name = self.text(target);
                let owner = self.function_of(call)?;
                let local = format!("{owner}::{name}");
                let bound = self.rust_binding(call, name);
                Reference {
                    name: if bound { local } else { name.to_owned() },
                    module: None,
                }
            }
            "scoped_identifier" => {
                let module = field(target, "path").map(|p| self.text(p));
                let module = module.map(|p| p.rsplit("::").next().unwrap_or(p));
                Reference {
                    name: self.text(field(target, "name")?).to_owned(),
                    module: module
                        .filter(|m| !matches!(*m, "self" | "Self"))
                        .map(str::to_owned),
                }
            }
            _ => return None,
        };
        // `Router::new()` and `web::scope()` are the inline routers themselves.
        if matches!(child.name.as_str(), "new" | "scope" | "resource") {
            return None;
        }
        self.router(&parent, true, Some(String::new()));
        self.facts.mounts.push(Mount {
            parent,
            prefix: outer.zip(prefix).map(|(a, b)| join(&a, &b)),
            child,
            replaces: false,
        });
        Some(())
    }

    /// Whether `name` is a local variable or parameter of the function around `n`.
    fn rust_binding(&self, n: Ts, name: &str) -> bool {
        let Some(function) = ancestors(n).find(|a| a.kind() == "function_item") else {
            return false;
        };
        let mut stack = vec![function];
        while let Some(n) = stack.pop() {
            if matches!(n.kind(), "let_declaration" | "parameter")
                && field(n, "pattern").is_some_and(|p| self.text(p) == name)
            {
                return true;
            }
            stack.extend(named_children(n));
        }
        false
    }

    fn function_of(&self, n: Ts) -> Option<&'s str> {
        let function = ancestors(n).find(|a| a.kind() == "function_item")?;
        Some(self.text(field(function, "name")?))
    }

    /// Router a builder call belongs to, and the inline prefixes around it
    /// (`None` when one of them is not a literal).
    fn rust_place(&mut self, call: Ts) -> Option<(String, Option<String>)> {
        let function = self.function_of(call)?;
        let mut prefix = Some(String::new());
        let mut outer = |p: Option<String>| {
            prefix = p.zip(prefix.take()).map(|(a, b)| join(&a, &b));
        };
        let mut at = call;
        loop {
            let mut root = at;
            while let Some((receiver, _)) = self.rust_method(root) {
                root = receiver;
            }
            if root.kind() == "call_expression" {
                let name = field(root, "function").map_or("", |f| self.text(f));
                if matches!(name.rsplit("::").next(), Some("scope" | "resource")) {
                    outer(args(root).first().and_then(|a| self.literal(*a)));
                }
            }
            // Up to the last call of the chain.
            while let Some(next) = at
                .parent()
                .filter(|p| p.kind() == "field_expression")
                .and_then(|p| p.parent())
                .filter(|p| p.kind() == "call_expression")
            {
                at = next;
            }
            let holder = at.parent()?;
            if root.kind() == "identifier" {
                let key = format!("{function}::{}", self.text(root));
                self.router(&key, true, Some(String::new()));
                return Some((key, prefix));
            }
            let around = holder.parent().filter(|_| holder.kind() == "arguments");
            match around.and_then(|c| Some((c, self.rust_method(c)?.1))) {
                Some((c, "nest")) => {
                    outer(args(c).first().and_then(|a| self.literal(*a)));
                    at = c;
                }
                Some((c, "merge" | "service" | "configure")) => at = c,
                _ => {
                    let variable = field(holder, "pattern")
                        .filter(|_| holder.kind() == "let_declaration")
                        .map(|p| self.text(p).trim_start_matches("mut "));
                    let key = match variable {
                        Some(v) => format!("{function}::{v}"),
                        None => function.to_owned(),
                    };
                    self.router(&key, true, Some(String::new()));
                    return Some((key, prefix));
                }
            }
        }
    }

    /// `#[get("/users/{id}")] async fn get_user()`, live once registered as a service.
    fn rust_attribute(&mut self, n: Ts) -> Option<()> {
        let attribute = n.named_child(0)?;
        let name = self.text(attribute.named_child(0)?);
        let method = name.rsplit("::").next().filter(|m| VERBS.contains(m))?;
        let path = self.literal(field(attribute, "arguments")?.named_child(0)?)?;
        let mut item = n.next_named_sibling()?;
        while matches!(
            item.kind(),
            "attribute_item" | "line_comment" | "block_comment"
        ) {
            item = item.next_named_sibling()?;
        }
        let function = self.text(field(item, "name").filter(|_| item.kind() == "function_item")?);
        self.router(function, false, Some(String::new()));
        self.facts.routes.push(Route {
            method: verb(method),
            path,
            router: function.to_owned(),
            handler: Some(function.to_owned()),
            start: start(n),
            end: end(item),
        });
        Some(())
    }

    /// `reqwest::get(url)`, or `client.post(url)` on an absolute URL.
    fn rust_call(&mut self, n: Ts) -> Option<()> {
        let url = self.string(*args(n).first()?);
        let method = match self.rust_method(n) {
            Some((_, m)) => {
                // Other types have a `get` too: the URL is what proves an HTTP client.
                let http = |u: &String| u.starts_with("http://") || u.starts_with("https://");
                url.as_ref().filter(|u| http(u) && VERBS.contains(&m))?;
                m
            }
            None => {
                let f = self.text(field(n, "function")?);
                matches!(f, "reqwest::get" | "reqwest::blocking::get").then_some("get")?
            }
        };
        self.facts.calls.push(HttpCall {
            method: Some(verb(method)),
            url: url.unwrap_or_else(|| DYNAMIC.to_string()),
            client: None,
            line: start(n),
        });
        Some(())
    }
}

/// The value under a key.
enum Property<'t> {
    Value(Ts<'t>),
    Absent,
    /// The object is not a literal, or spreads another one.
    Unknown,
}

fn verb(name: &str) -> String {
    if name == "all" {
        "ANY".to_owned()
    } else {
        name.to_ascii_uppercase()
    }
}

/// `/a/` + `/b` is `/a/b`; either side may be empty.
pub(super) fn join(prefix: &str, path: &str) -> String {
    let parts = prefix
        .split('/')
        .chain(path.split('/'))
        .filter(|s| !s.is_empty());
    parts.fold(String::new(), |out, s| out + "/" + s)
}
