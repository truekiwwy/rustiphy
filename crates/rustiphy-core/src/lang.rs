//! Language identifiers and the registry that maps files to languages.
//!
//! A [`Lang`] is an interned name, stored as text in the index, so adding a
//! language never changes the storage layout. What a language is made of lives
//! in the declarative table of [`crate::languages`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::{self, CustomLanguage};
use crate::error::CoreError;
use crate::heuristic::Rules;
use crate::languages::{Extractor, LANGUAGES, LanguageSpec, UNKNOWN};

/// A source language: built in, declared in `rustiphy.toml`, or named after an
/// unknown file extension.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Lang(&'static str);

impl Lang {
    pub const RUST: Self = Self("rust");
    pub const PYTHON: Self = Self("python");
    pub const JAVASCRIPT: Self = Self("javascript");
    pub const TYPESCRIPT: Self = Self("typescript");
    pub const TSX: Self = Self("tsx");

    /// The language called `name`. Dynamic names live as long as the process:
    /// there is one per distinct extension or configured id.
    pub fn named(name: &str) -> Self {
        static DYNAMIC: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
        if let Some(spec) = Self::builtin(name) {
            return Self(spec.id);
        }
        let mut guard = DYNAMIC.lock().unwrap_or_else(|e| e.into_inner());
        let names = guard.get_or_insert_default();
        if let Some(known) = names.get(name) {
            return Self(known);
        }
        let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
        names.insert(leaked);
        Self(leaked)
    }

    fn builtin(name: &str) -> Option<&'static LanguageSpec> {
        static BY_ID: LazyLock<HashMap<&str, &LanguageSpec>> =
            LazyLock::new(|| LANGUAGES.iter().map(|s| (s.id, s)).collect());
        BY_ID.get(name).copied()
    }

    pub fn id(self) -> &'static str {
        self.0
    }

    /// The declaration of a built-in language.
    pub(crate) fn spec(self) -> Option<&'static LanguageSpec> {
        Self::builtin(self.0)
    }

    /// Built-in language of a path, by file name then extension. `.h`-like
    /// collisions need the content, see [`LanguageRegistry::detect`].
    pub fn from_path(path: &Path) -> Option<Self> {
        by_name(path.file_name()?.to_str()?)
    }

    /// Languages with a dedicated extractor and resolution rules of their own.
    pub fn is_core(self) -> bool {
        matches!(
            self,
            Self::RUST | Self::PYTHON | Self::JAVASCRIPT | Self::TYPESCRIPT | Self::TSX
        )
    }

    /// Whether code in `self` can name a symbol defined in `other`.
    pub fn shares_symbols_with(self, other: Self) -> bool {
        self == other || self.family() == other.family()
    }

    /// Whether an import in `self` may name a file or symbol of `other`: a
    /// single-file component holds a script and imports plain ones.
    pub(crate) fn imports_from(self, other: Self) -> bool {
        self.shares_symbols_with(other)
            || matches!(self.0, "vue" | "svelte" | "astro") && other.family() == "javascript"
    }

    /// Languages compiled or bundled together; every other one stands alone.
    fn family(self) -> &'static str {
        match self.0 {
            "javascript" | "typescript" | "tsx" => "javascript",
            "c" | "cpp" | "objc" | "cuda" => "c",
            "css" | "scss" | "sass" | "less" => "css",
            other => other,
        }
    }

    /// Parses `source`. Returns `None` when the language has no compiled
    /// grammar, or if tree-sitter rejects it (an ABI mismatch between crates).
    pub fn parse(self, source: &str) -> Option<tree_sitter::Tree> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&(self.spec()?.grammar.as_ref()?.language)())
            .ok()?;
        parser.parse(source, None)
    }
}

impl fmt::Debug for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Serialize for Lang {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for Lang {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::named(&String::deserialize(d)?))
    }
}

/// Where the symbols of a file come from, most to least precise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Engine {
    TreeSitter,
    UserConfig,
    Heuristic,
}

impl Engine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TreeSitter => "tree-sitter",
            Self::UserConfig => "user-config",
            Self::Heuristic => "heuristic",
        }
    }
}

/// One row of [`LanguageRegistry::languages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageInfo {
    pub id: String,
    /// `None` when the language is left out of this build.
    pub engine: Option<Engine>,
    /// Extensions (`.rs`) and file names.
    pub files: Vec<String>,
    /// Cargo feature that compiles the grammar in; `None` when there is no choice.
    pub feature: Option<&'static str>,
}

/// The languages known for one repository: the built-in table plus the ones
/// its `rustiphy.toml` declares. Grammars, queries and patterns are only
/// loaded for languages that have files.
#[derive(Debug, Default)]
pub struct LanguageRegistry {
    custom: Vec<CustomLanguage>,
    fingerprint: String,
}

impl LanguageRegistry {
    /// Built-in languages only.
    pub fn builtin() -> Arc<Self> {
        static BUILTIN: OnceLock<Arc<LanguageRegistry>> = OnceLock::new();
        Arc::clone(BUILTIN.get_or_init(|| Arc::new(Self::with(Vec::new(), ""))))
    }

    /// Built-in languages plus those of `<root>/rustiphy.toml`, if any.
    pub fn load(root: &Path) -> Result<Arc<Self>, CoreError> {
        Ok(match config::read(root)? {
            Some((custom, text)) => Arc::new(Self::with(custom, &text)),
            None => Self::builtin(),
        })
    }

    fn with(custom: Vec<CustomLanguage>, config: &str) -> Self {
        let grammars: Vec<&str> = LANGUAGES
            .iter()
            .filter(|s| s.grammar.is_some())
            .map(|s| s.id)
            .collect();
        let config = if config.is_empty() {
            String::new()
        } else {
            crate::extract::hash(config)
        };
        Self {
            custom,
            fingerprint: format!("{};{config}", grammars.join(",")),
        }
    }

    /// Changes whenever the same files could yield other symbols: another
    /// `rustiphy.toml`, or a binary built with other grammars.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Whether `rel` may hold source code, judging by its path alone.
    pub fn is_candidate(&self, rel: &str) -> bool {
        let file = file_name(rel);
        if self.custom.iter().any(|c| c.claims(file)) {
            return true;
        }
        match by_name(file) {
            Some(lang) if lang.is_core() => true,
            Some(lang) => {
                lang.spec().is_some_and(LanguageSpec::is_indexed) && !is_foreign_or_built(rel)
            }
            None => {
                let known_text = match extension(file) {
                    Some(ext) => NOT_SOURCE_EXTENSIONS
                        .split_whitespace()
                        .any(|e| e.eq_ignore_ascii_case(ext)),
                    None => NOT_SOURCE_NAMES
                        .iter()
                        .any(|n| file.eq_ignore_ascii_case(n)),
                };
                !known_text && !is_foreign_or_built(rel)
            }
        }
    }

    /// Language of a file: `rustiphy.toml` first, then exact file names,
    /// extensions (reading `src` where two languages share one), and shebangs.
    /// An unknown extension names its own language.
    pub fn detect(&self, rel: &str, src: &str) -> Option<Lang> {
        let file = file_name(rel);
        let shebang = interpreter(src);
        if let Some(c) = self
            .custom
            .iter()
            .find(|c| c.claims(file) || shebang.is_some_and(|s| c.shebangs.iter().any(|x| x == s)))
        {
            return Some(c.lang);
        }
        if let Some(lang) = by_name(file) {
            return Some(disambiguate(lang, file, src))
                .filter(|l| l.spec().is_none_or(LanguageSpec::is_indexed));
        }
        if let Some(spec) = shebang.and_then(|s| LANGUAGES.iter().find(|l| l.shebangs.contains(&s)))
        {
            return Some(Lang(spec.id));
        }
        extension(file)
            .filter(|e| e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(|e| Lang::named(&e.to_ascii_lowercase()))
    }

    pub(crate) fn custom(&self, lang: Lang) -> Option<&CustomLanguage> {
        self.custom.iter().find(|c| c.lang == lang)
    }

    /// False for a language only known by a file extension.
    pub(crate) fn knows(&self, lang: Lang) -> bool {
        lang.spec().is_some() || self.custom(lang).is_some()
    }

    /// How files in `lang` are analyzed.
    pub fn engine(&self, lang: Lang) -> Engine {
        if self.custom(lang).is_some() {
            Engine::UserConfig
        } else if lang.spec().is_some_and(|s| s.grammar.is_some()) {
            Engine::TreeSitter
        } else {
            Engine::Heuristic
        }
    }

    /// Text rules of a language without a grammar, compiled on first use.
    pub(crate) fn rules(&self, lang: Lang) -> &Rules {
        static COMPILED: LazyLock<Vec<OnceLock<Rules>>> =
            LazyLock::new(|| LANGUAGES.iter().map(|_| OnceLock::new()).collect());
        static GENERIC: OnceLock<Rules> = OnceLock::new();
        if let Some(custom) = self.custom(lang) {
            return &custom.rules;
        }
        let at = LANGUAGES
            .iter()
            .position(|s| s.id == lang.0 && s.profile.is_some());
        match at.and_then(|i| Some((i, LANGUAGES[i].profile?))) {
            Some((i, profile)) => COMPILED[i].get_or_init(|| Rules::of(profile)),
            None => GENERIC.get_or_init(|| Rules::of(&UNKNOWN)),
        }
    }

    /// Language meant by a user: an id, a common alias or an extension.
    pub fn lookup(&self, name: &str) -> Option<Lang> {
        let name = name.trim_start_matches('.').to_ascii_lowercase();
        let id = match name.as_str() {
            "c++" => "cpp",
            "c#" => "csharp",
            "shell" => "bash",
            other => other,
        };
        if let Some(c) = self.custom.iter().find(|c| c.lang.0 == id) {
            return Some(c.lang);
        }
        if Lang::builtin(id).is_some() {
            return Some(Lang::named(id));
        }
        let file = format!("f.{id}");
        self.custom
            .iter()
            .find(|c| c.claims(&file))
            .map(|c| c.lang)
            .or_else(|| by_name(&file))
            .or_else(|| Some(Lang::named(id)))
    }

    /// Every known language, custom ones first.
    pub fn languages(&self) -> Vec<LanguageInfo> {
        let files = |ext: &[String], names: &[String]| {
            let ext = ext.iter().map(|e| format!(".{e}"));
            ext.chain(names.iter().cloned()).collect()
        };
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let custom = self.custom.iter().map(|c| LanguageInfo {
            id: c.lang.0.to_owned(),
            engine: Some(Engine::UserConfig),
            files: files(&c.extensions, &c.filenames),
            feature: None,
        });
        let builtin = LANGUAGES.iter().map(|s| LanguageInfo {
            id: s.id.to_owned(),
            engine: s.is_indexed().then(|| self.engine(Lang(s.id))),
            files: files(&owned(s.extensions), &owned(s.filenames)),
            feature: s.feature,
        });
        custom.chain(builtin).collect()
    }

    /// Whether files in `lang` go through a declarative tree-sitter query.
    pub(crate) fn query(&self, lang: Lang) -> Option<&'static crate::grammar::QuerySpec> {
        match &lang.spec()?.grammar.as_ref()?.extractor {
            Extractor::Query(q) => Some(q),
            Extractor::Dedicated => None,
        }
    }
}

/// Dependencies and build outputs of ecosystems whose layout is not covered by
/// [`crate::scan::EXCLUDED_DIRS`]. They only apply outside the core languages,
/// where `build/` or `vendor/` may be first-party code already indexed.
const FOREIGN_DIRS: &[&str] = &[
    "vendor",
    "build",
    "out",
    "obj",
    "Pods",
    "Carthage",
    "_build",
    "zig-out",
    "elm-stuff",
    "dist-newstyle",
    "bower_components",
];

const GENERATED_SUFFIXES: &[&str] = &[
    ".pb.go",
    ".pb.h",
    ".pb.cc",
    ".g.dart",
    ".freezed.dart",
    ".g.cs",
    ".designer.cs",
    ".min.css",
    ".min.html",
];

fn is_foreign_or_built(rel: &str) -> bool {
    let mut parts = rel.split('/').rev();
    let file = parts.next().unwrap_or(rel).to_ascii_lowercase();
    GENERATED_SUFFIXES.iter().any(|s| file.ends_with(s))
        || file.contains(".generated.")
        || file.starts_with("package-lock.")
        || parts.any(|d| FOREIGN_DIRS.contains(&d) || d.starts_with("cmake-build-"))
}

/// Extensions of data, documents and binaries: never opened, unless
/// `rustiphy.toml` claims them.
const NOT_SOURCE_EXTENSIONS: &str = "
    json jsonl ndjson json5 jsonc geojson yaml yml toml xml xsd xsl plist ini cfg conf config
    properties env example sample csv tsv lock sum map snap pem crt cer key pub editorconfig
    ipynb har webmanifest resx strings po pot mo xcscheme pbxproj sln csproj vbproj fsproj
    vcxproj props targets filters iml mod
    md mdx markdown rst txt text adoc asciidoc org tex bib rtf log out err diff patch srt vtt
    ass eml ics svg drawio
    png jpg jpeg gif bmp ico icns webp avif tif tiff psd ai mp3 mp4 wav ogg flac aac m4a mov avi
    mkv webm ttf otf woff woff2 eot pdf doc docx xls xlsx ppt pptx odt epub
    zip tar gz tgz bz2 xz zst 7z rar jar war aar apk ipa deb rpm dmg iso exe dll so dylib lib a
    o obj pdb exp ilk class pyc pyd pyo whl egg nupkg wasm rlib rmeta node bin dat db sqlite
    sqlite3 redb mdb parquet arrow npy npz pt pth onnx gguf safetensors pkl h5 tflite pb
    timestamp tmp bak swp cache old orig rej
";

/// Extensionless text files that are not code.
const NOT_SOURCE_NAMES: &[&str] = &[
    "LICENSE",
    "LICENCE",
    "COPYING",
    "NOTICE",
    "README",
    "CHANGELOG",
    "CHANGES",
    "AUTHORS",
    "CONTRIBUTORS",
    "CODEOWNERS",
    "MAINTAINERS",
    "VERSION",
    "TODO",
    "INSTALL",
    "NEWS",
];

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn extension(file: &str) -> Option<&str> {
    file.rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
        .map(|(_, ext)| ext)
}

/// Whether `file` is `pattern`, or starts with it when it ends with `*`.
pub(crate) fn name_matches(pattern: &str, file: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => file.starts_with(prefix),
        None => file == pattern,
    }
}

/// Built-in language of a file name. When two share an extension, the first
/// of the table stands for both until the content is known.
fn by_name(file: &str) -> Option<Lang> {
    static NAMES: LazyLock<HashMap<&str, Lang>> = LazyLock::new(|| {
        let names = LANGUAGES
            .iter()
            .flat_map(|s| s.filenames.iter().map(|n| (*n, Lang(s.id))));
        names.filter(|(n, _)| !n.ends_with('*')).collect()
    });
    static PREFIXES: LazyLock<Vec<(&str, Lang)>> = LazyLock::new(|| {
        let names = LANGUAGES
            .iter()
            .flat_map(|s| s.filenames.iter().map(|n| (*n, Lang(s.id))));
        names.filter(|(n, _)| n.ends_with('*')).collect()
    });
    static EXTENSIONS: LazyLock<HashMap<&str, Lang>> = LazyLock::new(|| {
        let mut map = HashMap::new();
        for s in LANGUAGES {
            for e in s.extensions {
                map.entry(*e).or_insert(Lang(s.id));
            }
        }
        map
    });
    if let Some(lang) = NAMES.get(file) {
        return Some(*lang);
    }
    let named = PREFIXES.iter().find(|(p, _)| name_matches(p, file));
    if let Some((_, lang)) = named {
        return Some(*lang);
    }
    let ext = extension(file)?;
    EXTENSIONS.get(ext).copied().or_else(|| {
        let lower = EXTENSIONS.get(ext.to_ascii_lowercase().as_str()).copied();
        // `.RS` was never Rust: the core languages keep their exact extensions.
        lower.filter(|l| !l.is_core())
    })
}

/// Settles extensions shared by unrelated languages from a few telling lines.
fn disambiguate(lang: Lang, file: &str, src: &str) -> Lang {
    let Some(ext) = extension(file) else {
        return lang;
    };
    let line = |starts: &[&str]| {
        src.lines()
            .map(str::trim_start)
            .any(|l| starts.iter().any(|s| l.starts_with(s)))
    };
    let id = match ext {
        "h" if line(&["@interface", "@protocol", "@import", "#import", "@class"]) => "objc",
        "h" if line(&[
            "class ",
            "namespace ",
            "template<",
            "template <",
            "public:",
            "private:",
            "protected:",
            "using ",
            "constexpr ",
            "virtual ",
            "__device__ ",
            "__forceinline__ ",
        ]) || has_cpp_token(src) =>
        {
            "cpp"
        }
        "m" if !line(&["@", "#import", "#include", "//"]) => "matlab",
        "pl" if line(&[":-"]) => "prolog",
        "pl" if !line(&["sub ", "use "]) && prolog_line(src) => "prolog",
        "fs" if line(&["#version", "void main", "uniform ", "precision "]) => "glsl",
        "v" if line(&[
            "Theorem ",
            "Lemma ",
            "Require ",
            "Inductive ",
            "Definition ",
        ]) =>
        {
            "coq"
        }
        "v" if line(&["fn ", "pub fn ", "import "]) => "vlang",
        "h" => "c",
        "m" => "objc",
        "pl" => "perl",
        "fs" => "fsharp",
        "v" => "verilog",
        _ => return lang,
    };
    Lang::named(id)
}

/// Whether a line opens with a Prolog clause (`parent(tom, bob).`) or a `%`
/// comment. Perl's `%hash` has no space after its sigil, so it does not count.
fn prolog_line(src: &str) -> bool {
    src.lines().map(str::trim_start).any(|l| {
        if let Some(rest) = l.strip_prefix('%') {
            return rest.is_empty()
                || rest.starts_with(char::is_whitespace)
                || rest.starts_with('%');
        }
        let head = l.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
        l.starts_with(|c: char| c.is_ascii_lowercase())
            && head.starts_with('(')
            && (l.trim_end().ends_with('.') || l.contains(":-"))
    })
}

/// Whether the code of `src` spells a C++-only construct. Comments and literals
/// do not count, so a C header may mention `nullptr` in its documentation.
fn has_cpp_token(src: &str) -> bool {
    let code = code_text(src);
    ["std::", "static_cast<", "reinterpret_cast<", "nullptr"]
        .iter()
        .any(|s| code.contains(s))
}

/// `src` with comments and string or character literals blanked out. Newlines
/// are kept so that the result keeps its line structure.
fn code_text(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                while chars.next_if(|&n| n != '\n').is_some() {}
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    if n == '\n' {
                        out.push('\n');
                    }
                    prev = n;
                }
                out.push(' ');
            }
            '"' | '\'' => {
                while let Some(n) = chars.next() {
                    match n {
                        '\\' => {
                            chars.next();
                        }
                        '\n' => {
                            out.push('\n');
                            break;
                        }
                        _ if n == c => break,
                        _ => {}
                    }
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Interpreter named by a program word, without its version: `lua5.4` is `lua`.
/// Configured shebangs go through the same step, so both sides compare equal.
pub(crate) fn unversioned(program: &str) -> &str {
    program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
}

/// Program named by a `#!` line: `python` for `#!/usr/bin/env -S python3.12 -u`.
fn interpreter(src: &str) -> Option<&str> {
    let line = src.strip_prefix("#!")?.lines().next()?;
    let program = line
        .split_whitespace()
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .find(|w| *w != "env" && !w.starts_with('-') && !w.contains('='))?;
    Some(unversioned(program))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(path: &str, src: &str) -> Option<&'static str> {
        LanguageRegistry::builtin().detect(path, src).map(Lang::id)
    }

    #[test]
    fn ids_and_extensions_are_unique_where_they_must_be() {
        let mut ids = HashSet::new();
        for s in LANGUAGES {
            assert!(ids.insert(s.id), "duplicate id {}", s.id);
        }
        let mut owners: HashMap<&str, Vec<&str>> = HashMap::new();
        for s in LANGUAGES {
            for e in s.extensions {
                owners.entry(e).or_default().push(s.id);
            }
        }
        // Every shared extension needs a rule in `disambiguate`.
        let mut shared: Vec<&str> = owners
            .into_iter()
            .filter(|(_, ids)| ids.len() > 1)
            .map(|(e, _)| e)
            .collect();
        shared.sort_unstable();
        assert_eq!(shared, ["fs", "h", "m", "pl", "v"]);
    }

    #[test]
    fn names_then_extensions_then_shebangs() {
        assert_eq!(detect("a/Dockerfile", ""), Some("dockerfile"));
        assert_eq!(detect("a/Dockerfile.dev", ""), Some("dockerfile"));
        assert_eq!(detect("CMakeLists.txt", ""), Some("cmake"));
        assert_eq!(detect("Jenkinsfile", ""), Some("groovy"));
        assert_eq!(detect("Vagrantfile", ""), Some("ruby"));
        assert_eq!(detect("BUILD", ""), Some("starlark"));
        assert_eq!(detect("src/a.rs", "#!/usr/bin/env python3"), Some("rust"));
        for (line, id) in [
            ("#!/usr/bin/env python3", "python"),
            ("#!/usr/bin/env -S python3.12 -u", "python"),
            ("#!/bin/sh -e", "bash"),
            ("#!/usr/bin/env node", "javascript"),
            ("#!/usr/bin/ruby", "ruby"),
            ("#!/usr/bin/perl -w", "perl"),
            ("#!/usr/bin/env php", "php"),
            ("#!/usr/bin/lua5.4", "lua"),
            ("#!/usr/bin/env pwsh", "powershell"),
        ] {
            assert_eq!(
                detect("bin/tool", &format!("{line}\nx")),
                Some(id),
                "{line}"
            );
        }
        assert_eq!(detect("bin/tool", "plain text"), None);
        assert_eq!(detect("a.zorg", ""), Some("zorg"));
    }

    #[test]
    fn shared_extensions_are_settled_by_content() {
        assert_eq!(detect("a.h", "int f(void);\n"), Some("c"));
        assert_eq!(detect("a.h", "namespace a {\nclass B;\n}\n"), Some("cpp"));
        assert_eq!(
            detect("a.h", "__device__ inline int f(int a) { return a; }\n"),
            Some("cpp")
        );
        assert_eq!(
            detect("a.h", "#import <X/X.h>\n@interface A\n"),
            Some("objc")
        );
        assert_eq!(detect("a.m", "@implementation A\n@end\n"), Some("objc"));
        assert_eq!(
            detect("a.m", "function y = f(x)\ny = x;\nend\n"),
            Some("matlab")
        );
        assert_eq!(detect("a.pl", "sub f { 1 }\n"), Some("perl"));
        assert_eq!(detect("a.pl", ":- module(a, []).\n"), Some("prolog"));
        assert_eq!(detect("a.pl", "parent(tom, bob).\n"), Some("prolog"));
        assert_eq!(
            detect("a.pl", "grandparent(X, Z) :- parent(X, Y), parent(Y, Z).\n"),
            Some("prolog")
        );
        assert_eq!(detect("a.pl", "% facts\nparent(a).\n"), Some("prolog"));
        assert_eq!(detect("a.pl", "use strict;\nfoo(1).\n"), Some("perl"));
        assert_eq!(detect("a.pl", "%hash = (a => 1);\n"), Some("perl"));
        assert_eq!(detect("a.h", "/* nullptr */\nint f(void);\n"), Some("c"));
        assert_eq!(detect("a.h", "int f(std::string s);\n"), Some("cpp"));
        assert_eq!(detect("a.h", "// std::\n\"nullptr\"\nint g(void);\n"), Some("c"));
    }

    #[test]
    fn shebang_versions_do_not_change_the_interpreter() {
        assert_eq!(interpreter("#!/usr/bin/lua5.4\n"), Some("lua"));
        assert_eq!(unversioned("lua5"), "lua");
        assert_eq!(unversioned("tcl8.6"), "tcl");
    }

    #[test]
    fn data_vendored_and_generated_files_are_no_candidates() {
        let r = LanguageRegistry::builtin();
        assert_eq!(r.is_candidate("a.json"), cfg!(feature = "lang-config"));
        for rel in [
            "Cargo.lock",
            "README.md",
            "LICENSE",
            "logo.png",
            "vendor/x/a.go",
            "build/a.c",
            "api/x.pb.go",
            "ui/a.min.css",
            "Form.Designer.cs",
            "package-lock.json",
        ] {
            assert!(!r.is_candidate(rel), "{rel}");
        }
        for rel in ["a.go", "a.zorg", "bin/tool", "build/a.py", "vendor/a.rs"] {
            assert!(r.is_candidate(rel), "{rel}");
        }
    }

    #[test]
    fn symbols_stay_within_a_language_family() {
        let l = Lang::named;
        assert!(Lang::TSX.shares_symbols_with(Lang::JAVASCRIPT));
        assert!(l("c").shares_symbols_with(l("cpp")));
        for (a, b) in [
            ("python", "rust"),
            ("java", "kotlin"),
            ("go", "c"),
            ("zorg", "zarg"),
        ] {
            assert!(!l(a).shares_symbols_with(l(b)), "{a} {b}");
        }
    }
}
