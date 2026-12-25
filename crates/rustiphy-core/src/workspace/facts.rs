//! What one file declares or consumes across repository boundaries. Facts are
//! local to the file, so they are cached by its content and only linked later.

use serde::{Deserialize, Serialize};

use super::{http, manifest, schema};
use crate::lang::Lang;

/// Bump when extraction changes; cached facts are then dropped.
pub(super) const VERSION: &str = "3";

/// Stands for a runtime value inside a URL literal.
pub(super) const DYNAMIC: char = '\0';

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Facts {
    pub routers: Vec<Router>,
    pub mounts: Vec<Mount>,
    pub routes: Vec<Route>,
    pub clients: Vec<HttpClient>,
    pub calls: Vec<HttpCall>,
    /// Local name behind `export default` or `module.exports`.
    pub default_export: Option<String>,
    /// Rust modules holding `include_proto!`: `(module, proto package)`.
    pub proto_modules: Vec<(String, String)>,
    pub proto: Option<ProtoFile>,
    pub graphql_fields: Vec<Field>,
    pub graphql_uses: Vec<Field>,
    pub graphql_types: Vec<Name>,
    pub resolvers: Vec<Field>,
    /// `components["schemas"]["User"]` in code generated types are read through.
    pub schema_uses: Vec<Name>,
    /// String literals naming a contract file.
    pub contract_paths: Vec<Name>,
    pub manifest: Option<manifest::Manifest>,
    pub openapi: Option<schema::OpenApi>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Name {
    pub name: String,
    pub line: u32,
}

/// `owner.name` of a GraphQL root type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Field {
    pub owner: String,
    pub name: String,
    pub line: u32,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProtoFile {
    pub package: String,
    pub go_package: Option<String>,
}

/// A value routes are declared on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Router {
    /// Variable or function name; Rust locals are `function::variable`.
    pub key: String,
    /// Serves from `/`. Any other router needs a proven mount.
    pub root: bool,
    /// Its own prefix; `None` when it is only known at run time.
    pub prefix: Option<String>,
}

/// A router by the name one file knows it under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Reference {
    pub name: String,
    /// Module it is imported from, as in [`crate::RawRef::module`]. In Rust, the last
    /// path segment before the name.
    pub module: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Mount {
    pub parent: String,
    pub prefix: Option<String>,
    pub child: Reference,
    /// The prefix replaces the router's own one (Flask).
    pub replaces: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Route {
    /// Upper case, or `ANY`.
    pub method: String,
    /// As written, below the prefix of its router.
    pub path: String,
    pub router: String,
    pub handler: Option<String>,
    pub start: u32,
    pub end: u32,
}

/// `const api = axios.create({ baseURL })`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HttpClient {
    pub name: String,
    pub base: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HttpCall {
    /// `None` when it is only known at run time.
    pub method: Option<String>,
    /// With [`DYNAMIC`] for each interpolated value.
    pub url: String,
    pub client: Option<Reference>,
    pub line: u32,
}

/// Facts of an indexed source file.
pub(super) fn of_source(rel: &str, lang: Lang, src: &str) -> Facts {
    let mut facts = Facts::default();
    match lang.id() {
        "proto" => facts.proto = Some(schema::proto(src)),
        "graphql" => schema::graphql_document(src, 1, &mut facts),
        _ if lang.is_core() => {
            http::extract(rel, lang, src, &mut facts);
            schema::contract_literals(src, &mut facts.contract_paths);
            if lang == Lang::RUST {
                facts.proto_modules = schema::included_protos(rel, src);
            }
        }
        _ => {}
    }
    facts
}

/// Facts of a manifest or an API description, which the index does not hold.
pub(super) fn of_side_file(rel: &str, src: &str) -> Facts {
    let mut facts = Facts::default();
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if manifest::NAMES.contains(&name) {
        facts.manifest = manifest::parse(name, src);
    } else {
        facts.openapi = schema::openapi(src);
    }
    facts
}

/// Whether [`of_side_file`] has something to look for in a file of this name.
pub(super) fn is_side_file(name: &str) -> bool {
    manifest::NAMES.contains(&name)
        || [".yaml", ".yml", ".json"].iter().any(|e| name.ends_with(e))
            && !matches!(
                name,
                "package-lock.json" | "pnpm-lock.yaml" | "tsconfig.json"
            )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MAX_PATH_BYTES;

    fn paths(f: &Facts) -> Vec<&str> {
        f.routes.iter().map(|r| r.path.as_str()).collect()
    }

    #[test]
    fn what_each_route_would_repeat_is_bounded() {
        let long = "n".repeat(MAX_PATH_BYTES + 1);
        let rust = format!(
            "use axum::Router;\n\
             fn {long}() -> Router {{ Router::new().route(\"/a\", get(h)) }}\n\
             fn ok() -> Router {{ Router::new().route(\"/b\", get(h)) }}\n"
        );
        assert_eq!(paths(&of_source("a.rs", Lang::RUST, &rust)), ["/b"]);

        let half = "n".repeat(MAX_PATH_BYTES / 2);
        let js = format!(
            "const app = express();\nconst a = \"/{half}\";\nconst b = a + a;\n\
             app.get(b, h);\napp.get(\"/{long}\", h);\napp.get(\"/ok\", h);\n"
        );
        let lang = Lang::from_path("a.js".as_ref()).unwrap();
        assert_eq!(paths(&of_source("a.js", lang, &js)), ["/ok"]);

        let yaml = format!("openapi: 3.0.0\nservers:\n  - url: /{long}\n");
        assert!(schema::openapi(&yaml).unwrap().bases.is_empty());

        let graphql = format!("type Query {{ a: Int b: {long} }}");
        let mut facts = Facts::default();
        schema::graphql_document(&graphql, 1, &mut facts);
        assert_eq!(facts.graphql_fields.len(), 2);
        assert!(
            facts
                .graphql_fields
                .iter()
                .all(|f| f.signature.len() < MAX_PATH_BYTES)
        );
    }
}
