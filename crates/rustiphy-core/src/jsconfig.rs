//! TypeScript/JavaScript path aliases from `tsconfig.json` or `jsconfig.json`.

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::imports::strip_index;

const JS_EXTENSIONS: &[&str] = &[".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"];

/// Root-level files that [`JsAliases::load`] reads, in the order it tries them.
pub(crate) const ALIAS_FILES: [&str; 2] = ["tsconfig.json", "jsconfig.json"];

/// Hash of the alias files present at `root`, or `None` when there are none.
/// Both files count: an unparsable `tsconfig.json` falls back to `jsconfig.json`.
pub(crate) fn aliases_hash(root: &Path) -> Option<String> {
    let mut text = String::new();
    for name in ALIAS_FILES {
        if let Ok(src) = fs::read_to_string(root.join(name)) {
            text.push_str(name);
            text.push('\n');
            text.push_str(&src);
            text.push('\0');
        }
    }
    (!text.is_empty()).then(|| crate::extract::hash(&text))
}

/// `compilerOptions.paths` and `baseUrl` of the repository root config.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct JsAliases {
    base_url: Option<String>,
    paths: Vec<(String, Vec<String>)>,
}

impl JsAliases {
    pub(crate) fn load(root: &Path) -> Self {
        for name in ALIAS_FILES {
            let Ok(text) = fs::read_to_string(root.join(name)) else {
                continue;
            };
            if let Some(aliases) = Self::parse(&text, "") {
                return aliases;
            }
        }
        Self::default()
    }

    /// Parses a config whose paths are relative to `dir` (root-relative).
    fn parse(text: &str, dir: &str) -> Option<Self> {
        let root: Value = serde_json::from_str(&strip_jsonc(text)).ok()?;
        let opts = root.get("compilerOptions");
        let base_url = opts
            .and_then(|o| o.get("baseUrl"))
            .and_then(Value::as_str)
            .and_then(|b| normalize(dir, b));
        let target_base = base_url.as_deref().unwrap_or(dir);
        let mut paths = Vec::new();
        if let Some(map) = opts.and_then(|o| o.get("paths")).and_then(Value::as_object) {
            for (pattern, targets) in map {
                let targets: Vec<String> = targets
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter_map(|t| normalize(target_base, t))
                    .collect();
                if !targets.is_empty() {
                    paths.push((pattern.clone(), targets));
                }
            }
        }
        Some(Self { base_url, paths })
    }

    /// Module of a bare specifier, exact (`/src/lib/db`) when the config maps it.
    pub(crate) fn resolve(&self, spec: &str) -> Option<String> {
        let spec = strip_js_ext(spec);
        let best = self
            .paths
            .iter()
            .filter_map(|(pattern, targets)| {
                let captured = match_pattern(pattern, spec)?;
                let score = pattern.find('*').map_or(usize::MAX, |i| i);
                Some((score, captured, targets))
            })
            .max_by_key(|(score, _, _)| *score);
        if let Some((_, captured, targets)) = best {
            let target = &targets[0];
            let module = match captured {
                Some(star) => target.replace('*', star),
                None => target.clone(),
            };
            return Some(exact_module(strip_js_ext(&module)));
        }
        let base = self.base_url.as_deref()?;
        let target = normalize(base, spec)?;
        Some(exact_module(strip_js_ext(&target)))
    }
}

pub(crate) fn strip_js_ext(spec: &str) -> &str {
    JS_EXTENSIONS
        .iter()
        .find_map(|e| spec.strip_suffix(e))
        .unwrap_or(spec)
}

fn exact_module(path: &str) -> String {
    let path = path.trim_start_matches('/');
    format!("/{}", strip_index(path))
}

/// `pattern` matched against `spec`, returning the `*` capture when there is one.
fn match_pattern<'a>(pattern: &str, spec: &'a str) -> Option<Option<&'a str>> {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            if spec.len() < prefix.len() + suffix.len()
                || !spec.starts_with(prefix)
                || !spec.ends_with(suffix)
            {
                return None;
            }
            Some(Some(&spec[prefix.len()..spec.len() - suffix.len()]))
        }
        None => (pattern == spec).then_some(None),
    }
}

/// Joins `rel` under root-relative `base`; `None` when it leaves the root.
fn normalize(base: &str, rel: &str) -> Option<String> {
    let rel = rel.replace('\\', "/");
    let mut parts: Vec<&str> = if rel.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|s| !s.is_empty()).collect()
    };
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            segment => parts.push(segment),
        }
    }
    Some(parts.join("/"))
}

/// Drops `//` and `/* */` comments and trailing commas, as tsconfig files allow.
fn strip_jsonc(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
        } else if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut end = i + 2;
            while end + 1 < bytes.len() && !(bytes[end] == b'*' && bytes[end + 1] == b'/') {
                end += 1;
            }
            i = if end + 1 < bytes.len() {
                end + 2
            } else {
                bytes.len()
            };
        } else {
            out.push(b);
            i += 1;
        }
    }
    let mut cleaned = Vec::with_capacity(out.len());
    let mut i = 0;
    let mut in_string = false;
    while i < out.len() {
        let b = out[i];
        if in_string {
            cleaned.push(b);
            if b == b'\\' && i + 1 < out.len() {
                i += 1;
                cleaned.push(out[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
        } else if b == b'"' {
            in_string = true;
            cleaned.push(b);
            i += 1;
        } else if b == b',' {
            let mut next = i + 1;
            while next < out.len() && out[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < out.len() && matches!(out[next], b'}' | b']') {
                i += 1;
                continue;
            }
            cleaned.push(b);
            i += 1;
        } else {
            cleaned.push(b);
            i += 1;
        }
    }
    String::from_utf8(cleaned).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_base_url_resolve_exact_modules() {
        let aliases = JsAliases::parse(
            r#"{
              // trailing commas and comments are valid in tsconfig
              "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                  "@/*": ["./src/*",],
                  "~utils": ["src/utils/index.ts",],
                },
              },
            }"#,
            "",
        )
        .unwrap();
        assert_eq!(aliases.resolve("@/lib/db"), Some("/src/lib/db".to_owned()));
        assert_eq!(
            aliases.resolve("@/lib/db/index.ts"),
            Some("/src/lib/db".to_owned())
        );
        assert_eq!(aliases.resolve("~utils"), Some("/src/utils".to_owned()));
        assert_eq!(aliases.resolve("lib/util"), Some("/lib/util".to_owned()));
        assert_eq!(aliases.resolve("unknown"), Some("/unknown".to_owned()));
    }

    #[test]
    fn base_url_resolves_bare_specifiers_under_its_directory() {
        let aliases = JsAliases::parse(
            r#"{"compilerOptions": {"baseUrl": "src", "paths": {"@/*": ["*"]}}}"#,
            "",
        )
        .unwrap();
        assert_eq!(aliases.resolve("lib/db"), Some("/src/lib/db".to_owned()));
        assert_eq!(aliases.resolve("@/lib/db"), Some("/src/lib/db".to_owned()));
    }

    #[test]
    fn missing_config_keeps_generic_fallback() {
        assert_eq!(JsAliases::default().resolve("@/lib/db"), None);
        assert_eq!(JsAliases::parse("not json", ""), None);
    }
}
