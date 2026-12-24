//! `rustiphy.toml` at the repository root: languages declared without
//! recompiling, as line patterns and a block style.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use serde::Deserialize;

use crate::error::CoreError;
use crate::heuristic::{Blocks, Rule, Rules, compile};
use crate::lang::{Lang, name_matches};
use crate::model::NodeKind;
use crate::scan::read_config;

pub const FILE_NAME: &str = "rustiphy.toml";

// The file comes with the repository and its patterns run over every file of
// their language: these bound what one can cost.
const MAX_BYTES: u64 = 256 * 1024;
const MAX_LANGUAGES: usize = 32;
/// Definitions and imports of all languages; each compiles to 1 MiB at most.
const MAX_PATTERNS: usize = 128;
/// Entries of any other list of one language.
const MAX_LIST: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    language: Vec<Declared>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declared {
    id: String,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default)]
    filenames: Vec<String>,
    #[serde(default)]
    shebangs: Vec<String>,
    #[serde(default)]
    line_comments: Vec<String>,
    #[serde(default)]
    block_comments: Vec<(String, String)>,
    #[serde(default = "double_quote")]
    strings: Vec<String>,
    blocks: BlockStyle,
    /// Closing word of `blocks = "end_keyword"`.
    #[serde(default = "end")]
    end_keyword: String,
    #[serde(default)]
    definitions: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    imports: Vec<String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BlockStyle {
    Braces,
    Indent,
    EndKeyword,
    Line,
}

fn double_quote() -> Vec<String> {
    vec!["\"".to_owned()]
}

fn end() -> String {
    "end".to_owned()
}

#[derive(Debug)]
pub(crate) struct CustomLanguage {
    pub(crate) lang: Lang,
    pub(crate) extensions: Vec<String>,
    pub(crate) filenames: Vec<String>,
    pub(crate) shebangs: Vec<String>,
    pub(crate) rules: Rules,
}

impl CustomLanguage {
    /// Whether this language owns `file` by name or extension. Extensions may
    /// hold dots (`blade.php`).
    pub(crate) fn claims(&self, file: &str) -> bool {
        self.filenames.iter().any(|n| name_matches(n, file))
            || self.extensions.iter().any(|e| {
                file.strip_suffix(e.as_str())
                    .is_some_and(|stem| stem.len() > 1 && stem.ends_with('.'))
            })
    }
}

/// Languages declared for `root` with the text they come from; `None` without
/// a config file.
pub(crate) fn read(root: &Path) -> Result<Option<(Vec<CustomLanguage>, String)>, CoreError> {
    let path = root.join(FILE_NAME);
    let text = match read_config(&path, MAX_BYTES) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(CoreError::Io { path, source }),
    };
    match parse(&text) {
        Ok(languages) => Ok(Some((languages, text))),
        Err(reason) => Err(CoreError::Config { path, reason }),
    }
}

fn parse(text: &str) -> Result<Vec<CustomLanguage>, String> {
    let config: Config = toml_edit::de::from_str(text).map_err(|e| e.to_string())?;
    let patterns: usize = config
        .language
        .iter()
        .map(|d| d.definitions.values().map(Vec::len).sum::<usize>() + d.imports.len())
        .sum();
    if config.language.len() > MAX_LANGUAGES || patterns > MAX_PATTERNS {
        return Err(format!(
            "at most {MAX_LANGUAGES} languages and {MAX_PATTERNS} patterns in all"
        ));
    }
    let mut out: Vec<CustomLanguage> = Vec::new();
    for d in config.language {
        let id = d.id.clone();
        let language = build(d).map_err(|e| format!("language {id:?}: {e}"))?;
        if out.iter().any(|l| l.lang == language.lang) {
            return Err(format!("language {id:?} is declared twice"));
        }
        out.push(language);
    }
    Ok(out)
}

fn build(d: Declared) -> Result<CustomLanguage, String> {
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_');
    if d.id.is_empty() || !d.id.chars().all(valid) {
        return Err("id must be lowercase letters, digits, '-' or '_'".to_owned());
    }
    let lang = Lang::named(&d.id);
    if lang.spec().is_some() {
        return Err("this id is built in, pick another one (its extensions may be reused)".into());
    }
    if d.extensions.is_empty() && d.filenames.is_empty() && d.shebangs.is_empty() {
        return Err("needs extensions, filenames or shebangs".to_owned());
    }
    let lists = [
        d.extensions.len(),
        d.filenames.len(),
        d.shebangs.len(),
        d.line_comments.len(),
        d.block_comments.len(),
        d.strings.len(),
    ];
    if lists.iter().any(|&n| n > MAX_LIST) {
        return Err(format!("a list holds at most {MAX_LIST} entries"));
    }
    let delimiters = d.line_comments.iter().chain(&d.strings);
    let pairs = d.block_comments.iter().flat_map(|(a, b)| [a, b]);
    if delimiters.chain(pairs).any(String::is_empty) {
        return Err("comment and string delimiters cannot be empty".to_owned());
    }
    let mut rules = Vec::new();
    for (kind, patterns) in &d.definitions {
        let node_kind = kind_named(kind)
            .ok_or_else(|| format!("unknown definition kind {kind:?} (use {KINDS})"))?;
        for p in patterns {
            let re = compile(p, "name").map_err(|e| format!("definitions.{kind}: {e}"))?;
            rules.push(Rule::new(Some(node_kind), re));
        }
    }
    let imports = d
        .imports
        .iter()
        .map(|p| compile(p, "path").map_err(|e| format!("imports: {e}")))
        .collect::<Result<_, _>>()?;
    let blocks = match d.blocks {
        BlockStyle::Braces => Blocks::Braces,
        BlockStyle::Indent => Blocks::Indent,
        BlockStyle::Line => Blocks::Line,
        BlockStyle::EndKeyword => Blocks::end(&format!("{}\\b", regex::escape(&d.end_keyword)))
            .map_err(|e| format!("end_keyword: {e}"))?,
    };
    let extensions = d.extensions.iter();
    Ok(CustomLanguage {
        lang,
        extensions: extensions
            .map(|e| e.trim_start_matches('.').to_owned())
            .collect(),
        filenames: d.filenames,
        shebangs: d.shebangs,
        rules: Rules {
            rules,
            imports,
            blocks,
            line_comments: d.line_comments,
            block_comments: d.block_comments,
            strings: d.strings,
            comments_lead: false,
        },
    })
}

const KINDS: &str = "module, function, method, struct, class, enum, trait, interface, type, const \
                     or macro";

fn kind_named(name: &str) -> Option<NodeKind> {
    Some(match name {
        "module" => NodeKind::Module,
        "function" => NodeKind::Function,
        "method" => NodeKind::Method,
        "struct" => NodeKind::Struct,
        "class" => NodeKind::Class,
        "enum" => NodeKind::Enum,
        "trait" => NodeKind::Trait,
        "interface" => NodeKind::Interface,
        "type" => NodeKind::Type,
        "const" => NodeKind::Const,
        "macro" => NodeKind::Macro,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(body: &str) -> String {
        parse(&format!("[[language]]\n{body}")).unwrap_err()
    }

    #[test]
    fn mistakes_are_reported_with_the_language_and_the_field() {
        let base = "id = \"dsl\"\nextensions = [\"dsl\"]\nblocks = \"braces\"\n";
        assert_eq!(parse(&format!("[[language]]\n{base}")).unwrap().len(), 1);

        let e = error(&format!(
            "{base}definitions.function = ['^rule (?P<name>\\w+']"
        ));
        assert!(
            e.contains("\"dsl\"") && e.contains("definitions.function"),
            "{e}"
        );
        let e = error(&format!("{base}definitions.function = ['^rule']"));
        assert!(e.contains("group"), "{e}");
        // Backreferences would need a backtracking engine.
        let e = error(&format!("{base}imports = ['(?P<path>a)\\1']"));
        assert!(e.contains("imports"), "{e}");
        let e = error(&format!("{base}definitions.widget = ['(?P<name>a)']"));
        assert!(e.contains("widget"), "{e}");
        assert!(
            error("id = \"rust\"\nextensions = [\"x\"]\nblocks = \"line\"").contains("built in")
        );
        assert!(error("id = \"x\"\nblocks = \"line\"").contains("needs extensions"));
        assert!(error(&format!("{base}typo = 1")).contains("typo"));
        assert!(error("id = \"x\"\nextensions = [\"x\"]\nblocks = \"curly\"").contains("curly"));
        let twice = format!("[[language]]\n{base}[[language]]\n{base}");
        assert!(parse(&twice).unwrap_err().contains("twice"));
    }

    #[test]
    fn a_hostile_file_is_bounded() {
        let language = |n| {
            format!("[[language]]\nid = \"l{n}\"\nextensions = [\"l{n}\"]\nblocks = \"line\"\n")
        };
        let many: String = (0..=MAX_LANGUAGES).map(language).collect();
        assert!(parse(&many).unwrap_err().contains("languages"));
        let imports = "'(?P<path>a)',".repeat(MAX_PATTERNS + 1);
        let e = parse(&format!("{}imports = [{imports}]", language(0))).unwrap_err();
        assert!(e.contains("patterns"), "{e}");
        let strings = "'q',".repeat(MAX_LIST + 1);
        let e = parse(&format!("{}strings = [{strings}]", language(0))).unwrap_err();
        assert!(e.contains("entries"), "{e}");

        let dir = tempfile::tempdir().unwrap();
        let big = "#".repeat(MAX_BYTES as usize + 1);
        std::fs::write(dir.path().join(FILE_NAME), big).unwrap();
        let e = read(dir.path()).unwrap_err().to_string();
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn extensions_may_hold_dots() {
        let text = "[[language]]\nid = \"blade\"\nextensions = [\".blade.php\"]\nblocks = \"line\"";
        let l = &parse(text).unwrap()[0];
        assert!(l.claims("a.blade.php"));
        assert!(!l.claims("a.php") && !l.claims(".blade.php"));
    }
}
