//! Package manifests: the name a repository publishes and the packages it depends on.

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::imports::strip_index;
use crate::jsconfig::{match_pattern, strip_js_ext};
use crate::model::MAX_PATH_BYTES;

pub(super) const NAMES: &[&str] = &["Cargo.toml", "package.json", "pyproject.toml", "go.mod"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(super) enum Ecosystem {
    Cargo,
    Npm,
    Python,
    Go,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub ecosystem: Ecosystem,
    /// `None` for a virtual workspace.
    pub name: Option<String>,
    /// JavaScript entry files, relative to the manifest.
    pub entries: Vec<String>,
    /// JavaScript `exports` other than the root: `(subpath, files)`, where both may
    /// hold a `*`. `None` when the manifest has none: any file can be imported.
    pub subpaths: Option<Vec<(String, Vec<String>)>>,
    pub deps: Vec<Dependency>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Dependency {
    /// Published name.
    pub name: String,
    /// Name the code imports it under.
    pub import: String,
    /// Directory of a local dependency, relative to the manifest.
    pub path: Option<String>,
}

impl Manifest {
    /// Files `sub` of a npm package may stand for, relative to the manifest.
    pub fn subpath_files(&self, sub: &str) -> Vec<String> {
        let Some(subpaths) = &self.subpaths else {
            return vec![sub.to_owned()];
        };
        // As Node.js does: an exact key, else the pattern with the longest prefix.
        let best = subpaths
            .iter()
            .filter_map(|(key, files)| Some((key, match_pattern(key, sub)?, files)))
            .max_by_key(|(key, ..)| key.find('*').unwrap_or(usize::MAX));
        let Some((_, star, files)) = best else {
            return Vec::new();
        };
        files
            .iter()
            .map(|f| f.replace('*', star.unwrap_or_default()))
            .collect()
    }
}

/// `None` when the file does not parse: a broken manifest links nothing.
pub(super) fn parse(name: &str, src: &str) -> Option<Manifest> {
    let mut manifest = match name {
        "Cargo.toml" => cargo(src)?,
        "package.json" => npm(src)?,
        "pyproject.toml" => python(src)?,
        _ => go(src),
    };
    manifest.deps.sort();
    manifest.deps.dedup();
    Some(manifest)
}

fn cargo(src: &str) -> Option<Manifest> {
    const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let doc: DocumentMut = src.parse().ok()?;
    let targets = tables(doc.get("target"));
    let holders = std::iter::once(doc.as_table() as &dyn TableLike)
        .chain(doc.get("workspace").and_then(Item::as_table_like))
        .chain(targets.into_iter().map(|(_, t)| t));
    let mut deps = Vec::new();
    for holder in holders {
        for table in TABLES.iter().filter_map(|t| holder.get(t)?.as_table_like()) {
            for (key, value) in table.iter() {
                let get = |k: &str| Some(value.as_table_like()?.get(k)?.as_str()?.to_owned());
                deps.push(Dependency {
                    name: get("package").unwrap_or_else(|| key.to_owned()),
                    import: key.replace('-', "_"),
                    path: get("path"),
                });
            }
        }
    }
    Some(Manifest {
        ecosystem: Ecosystem::Cargo,
        name: string(&doc, &["package", "name"]),
        entries: Vec::new(),
        subpaths: None,
        deps,
    })
}

fn npm(src: &str) -> Option<Manifest> {
    let doc: serde_json::Value = serde_json::from_str(src).ok()?;
    let mut deps = Vec::new();
    for table in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        for (key, value) in doc[table].as_object().into_iter().flatten() {
            let version = value.as_str().unwrap_or_default();
            // `npm:@scope/real@1.2` installs another package under this key.
            let real = version.strip_prefix("npm:").map(|v| {
                v.rsplit_once('@')
                    .map_or(v, |(name, _)| if name.is_empty() { v } else { name })
            });
            let path = ["file:", "link:", "portal:"]
                .iter()
                .find_map(|p| version.strip_prefix(p));
            deps.push(Dependency {
                name: real.unwrap_or(key).to_owned(),
                import: key.clone(),
                path: path.map(str::to_owned),
            });
        }
    }
    let mut entries = Vec::new();
    for key in ["source", "types", "module", "main"] {
        entries.extend(doc[key].as_str().map(str::to_owned));
    }
    let root = match &doc["exports"] {
        serde_json::Value::Object(map) if map.contains_key(".") => &doc["exports"]["."],
        other => other,
    };
    match root {
        serde_json::Value::String(s) => entries.push(s.clone()),
        serde_json::Value::Object(conditions) => {
            entries.extend(
                conditions
                    .values()
                    .filter_map(|v| Some(v.as_str()?.to_owned())),
            );
        }
        _ => {}
    }
    let subpaths = (!doc["exports"].is_null()).then(|| {
        let keys = doc["exports"].as_object().into_iter().flatten();
        keys.filter_map(|(key, target)| {
            // Written as imports are read: no extension, no `index`.
            let sub = strip_index(strip_js_ext(key.strip_prefix("./")?));
            let mut files = Vec::new();
            export_files(target, &mut files);
            Some((sub.to_owned(), files))
        })
        .collect()
    });
    Some(Manifest {
        ecosystem: Ecosystem::Npm,
        name: doc["name"].as_str().map(str::to_owned),
        entries,
        subpaths,
        deps,
    })
}

/// Every file an `exports` target names, whatever the conditions; none for `null`.
fn export_files(target: &serde_json::Value, out: &mut Vec<String>) {
    match target {
        // Each `*` takes a copy of the imported path: no real target is this long.
        serde_json::Value::String(file) if file.len() <= MAX_PATH_BYTES => out.push(file.clone()),
        serde_json::Value::Array(all) => all.iter().for_each(|t| export_files(t, out)),
        serde_json::Value::Object(conditions) => {
            conditions.values().for_each(|t| export_files(t, out));
        }
        _ => {}
    }
}

fn python(src: &str) -> Option<Manifest> {
    let doc: DocumentMut = src.parse().ok()?;
    let at = |path: &[&str]| lookup(&doc, path);
    let mut names: Vec<(String, Option<String>)> = Vec::new();
    let mut requirements = |list: Option<&Item>| {
        for r in list.and_then(Item::as_array).into_iter().flatten() {
            let name: String = r
                .as_str()
                .unwrap_or_default()
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c))
                .collect();
            if !name.is_empty() {
                names.push((name, None));
            }
        }
    };
    requirements(at(&["project", "dependencies"]));
    for group in [
        at(&["project", "optional-dependencies"]),
        at(&["dependency-groups"]),
    ] {
        for (_, list) in group
            .and_then(Item::as_table_like)
            .into_iter()
            .flat_map(|t| t.iter())
        {
            requirements(Some(list));
        }
    }
    let poetry = tables(at(&["tool", "poetry", "group"]))
        .into_iter()
        .filter_map(|(_, group)| group.get("dependencies"))
        .chain(at(&["tool", "poetry", "dependencies"]));
    let sources = at(&["tool", "uv", "sources"]).and_then(Item::as_table_like);
    for (key, value) in poetry
        .filter_map(Item::as_table_like)
        .chain(sources)
        .flat_map(|t| t.iter())
        .filter(|(key, _)| *key != "python")
    {
        let path = value.as_table_like().and_then(|t| t.get("path")?.as_str());
        names.push((key.to_owned(), path.map(str::to_owned)));
    }
    let name =
        string(&doc, &["project", "name"]).or_else(|| string(&doc, &["tool", "poetry", "name"]));
    Some(Manifest {
        ecosystem: Ecosystem::Python,
        name: name.map(|n| python_name(&n)),
        entries: Vec::new(),
        subpaths: None,
        deps: names
            .into_iter()
            .map(|(name, path)| Dependency {
                name: python_name(&name),
                import: String::new(),
                path,
            })
            .collect(),
    })
}

/// Package indexes treat `My_Pkg`, `my.pkg` and `my-pkg` as one name (PEP 503).
fn python_name(name: &str) -> String {
    let parts: Vec<&str> = name
        .split(['-', '_', '.'])
        .filter(|p| !p.is_empty())
        .collect();
    parts.join("-").to_lowercase()
}

fn go(src: &str) -> Manifest {
    let mut name = None;
    let mut deps = Vec::new();
    let mut block = "";
    let mut replaced: Vec<(String, String)> = Vec::new();
    for line in src.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        let mut words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [")"] => block = "",
            [directive, "("] => block = directive,
            [] => {}
            _ => {
                let directive = if block.is_empty() {
                    words.remove(0)
                } else {
                    block
                };
                match (directive, words.as_slice()) {
                    ("module", [path]) => name = Some(path.trim_matches('"').to_owned()),
                    ("require", [path, ..]) => deps.push((*path).to_owned()),
                    ("replace", [from, .., to]) if to.starts_with('.') => {
                        replaced.push(((*from).to_owned(), (*to).to_owned()));
                    }
                    _ => {}
                }
            }
        }
    }
    Manifest {
        ecosystem: Ecosystem::Go,
        name,
        entries: Vec::new(),
        subpaths: None,
        deps: deps
            .into_iter()
            .map(|name| Dependency {
                path: replaced
                    .iter()
                    .find(|(from, _)| *from == name)
                    .map(|(_, to)| to.clone()),
                import: name.clone(),
                name,
            })
            .collect(),
    }
}

fn lookup<'d>(doc: &'d DocumentMut, path: &[&str]) -> Option<&'d Item> {
    path.iter()
        .try_fold(doc.as_item(), |item, key| item.get(key))
}

fn string(doc: &DocumentMut, path: &[&str]) -> Option<String> {
    lookup(doc, path)?.as_str().map(str::to_owned)
}

fn tables(item: Option<&Item>) -> Vec<(&str, &dyn TableLike)> {
    item.and_then(Item::as_table_like)
        .into_iter()
        .flat_map(|t| t.iter())
        .filter_map(|(key, value)| Some((key, value.as_table_like()?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deps(name: &str, src: &str) -> Vec<(String, Option<String>)> {
        let m = parse(name, src).unwrap();
        m.deps.into_iter().map(|d| (d.name, d.path)).collect()
    }

    fn dep(name: &str, path: Option<&str>) -> (String, Option<String>) {
        (name.to_owned(), path.map(str::to_owned))
    }

    #[test]
    fn manifests_give_names_and_dependencies() {
        let cargo = "[package]\nname = \"api\"\n[dependencies]\nserde = \"1\"\nshared = { path = \"../shared\", package = \"demo-shared\" }\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n";
        assert_eq!(
            deps("Cargo.toml", cargo),
            [
                dep("demo-shared", Some("../shared")),
                dep("libc", None),
                dep("serde", None)
            ]
        );
        let npm =
            r#"{"name":"web","dependencies":{"@demo/ui":"file:../ui","x":"npm:@demo/real@1.0.0"}}"#;
        assert_eq!(
            deps("package.json", npm),
            [dep("@demo/real", None), dep("@demo/ui", Some("../ui"))]
        );
        let py = "[project]\nname = \"Demo_Api\"\ndependencies = [\"Demo.Shared>=1\", \"httpx[http2]\"]\n[tool.uv.sources]\ndemo-shared = { path = \"../shared\" }\n";
        assert_eq!(
            parse("pyproject.toml", py).unwrap().name.unwrap(),
            "demo-api"
        );
        assert_eq!(
            deps("pyproject.toml", py),
            [
                dep("demo-shared", None),
                dep("demo-shared", Some("../shared")),
                dep("httpx", None)
            ]
        );
        let go = "module example.com/api\n\nrequire (\n\texample.com/shared v1.0.0 // indirect\n)\nreplace example.com/shared => ../shared\n";
        assert_eq!(
            deps("go.mod", go),
            [dep("example.com/shared", Some("../shared"))]
        );
        assert!(parse("package.json", "{broken").is_none());
    }
}
