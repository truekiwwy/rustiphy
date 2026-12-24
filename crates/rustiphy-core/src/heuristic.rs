//! Text analysis for languages without a grammar: line patterns find imports
//! and definitions, a block style finds where each definition ends.
//!
//! Patterns come from the `regex` crate, which never backtracks. The only calls
//! reported are bare calls to a function the same file defines exactly once:
//! without a syntax tree, anything further would be a guess.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex, RegexBuilder};

use crate::lang::Lang;
use crate::model::{EdgeKind, NodeKind};
use crate::outline::{Parsed, RawDef, RefAt, file_import};

/// Compiled size allowed for one pattern: far above any real one.
const PATTERN_SIZE_LIMIT: usize = 1 << 20;
/// How far past the next definition the end of one is looked for: a match
/// inside its own head can pass for the next one, an unterminated definition
/// must not scan the rest of the file.
const HEAD_OVERRUN: usize = 4096;

/// How a definition ends.
#[derive(Debug)]
pub(crate) enum Blocks {
    /// Balanced `{ }` opened before the statement ends.
    Braces,
    /// Following lines indented deeper than the first.
    Indent,
    /// A closing word at the indentation of the first line.
    End(Regex),
    /// Balanced `( )` around the definition itself.
    Parens,
    /// First line ending with this character.
    Until(char),
    /// Up to the next definition.
    Next,
    /// The first line only.
    Line,
    /// Braces when the definition opens one, else indentation.
    Guess,
}

impl Blocks {
    pub(crate) fn end(word: &str) -> Result<Self, String> {
        line_regex(&format!(r"^[ \t]*(?:{word})")).map(Self::End)
    }
}

/// A definition pattern with a `name` group, and a `kw` group when the kind
/// depends on the keyword.
#[derive(Debug)]
pub(crate) struct Rule {
    kind: Option<NodeKind>,
    re: Regex,
}

impl Rule {
    pub(crate) fn new(kind: Option<NodeKind>, re: Regex) -> Self {
        Self { kind, re }
    }
}

/// Everything needed to analyze one language as text.
#[derive(Debug)]
pub(crate) struct Rules {
    pub(crate) rules: Vec<Rule>,
    pub(crate) imports: Vec<Regex>,
    pub(crate) blocks: Blocks,
    pub(crate) line_comments: Vec<String>,
    pub(crate) block_comments: Vec<(String, String)>,
    pub(crate) strings: Vec<String>,
    /// Line comments only count at the start of a line.
    pub(crate) comments_lead: bool,
}

/// Declarative form of [`Blocks`].
#[derive(Clone, Copy)]
pub(crate) enum BlockSpec {
    Braces,
    Indent,
    End(&'static str),
    Parens,
    Until(char),
    Next,
    Line,
    Guess,
}

/// Declarative form of [`Rules`], for the built-in table.
pub(crate) struct Profile {
    pub(crate) line_comments: &'static [&'static str],
    pub(crate) block_comments: &'static [(&'static str, &'static str)],
    pub(crate) strings: &'static [&'static str],
    pub(crate) blocks: BlockSpec,
    pub(crate) shared: &'static [Shared],
    /// Rules of this language, tried before the shared ones.
    pub(crate) rules: &'static [(NodeKind, &'static str)],
    pub(crate) imports: &'static [&'static str],
}

/// Rule sets common to many languages.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shared {
    /// `function name(`, `def name`, `class Name {`, `enum Name`...
    Keywords,
    /// `const NAME = ` at the start of a line.
    Constants,
    /// `type name(args) {` at the start of a line.
    CFunctions,
    /// `public type name(args) {` inside a class.
    Modified,
}

/// Modifiers that may precede a definition.
const MODIFIERS: &str = r"(?:(?:pub|public|private|protected|internal|static|export|default|abstract|final|sealed|open|virtual|override|async|inline|extern|external|unsafe|local|shared|partial|data|pure|elemental|recursive|global)(?:\([^)\n]*\))?[ \t]+)";
const NAME: &str = r"(?P<name>[\w$]+(?:(?:::|[.:])[\w$]+)*[?!']?)";

fn shared_rules(set: Shared) -> Vec<(Option<NodeKind>, String)> {
    match set {
        Shared::Keywords => vec![
            (
                Some(NodeKind::Function),
                format!(
                    r"^[ \t]*{MODIFIERS}*(?:function|func|fun|fn|def|sub|proc|procedure|subroutine|method)[ \t]+{NAME}[ \t]*(?:[(<\[{{:=;]|$)"
                ),
            ),
            (
                None,
                format!(
                    r"^[ \t]*{MODIFIERS}*(?P<kw>class|struct|record|interface|protocol|trait|enum|module|namespace|package|contract|library|object|union)[ \t]+{NAME}[ \t]*(?:[(<\[{{:=;,]|$|(?:extends|implements|inherits|is|where|of|do|with|as)\b)"
                ),
            ),
            (
                Some(NodeKind::Type),
                format!(
                    r"^[ \t]*{MODIFIERS}*(?:type|typealias)[ \t]+{NAME}[ \t]*(?:<[^>\n]*>)?[ \t]*="
                ),
            ),
        ],
        Shared::Constants => vec![(
            Some(NodeKind::Const),
            format!(
                r"^{MODIFIERS}*(?:const|constant)[ \t]+(?:[\w:<>\[\]]+[ \t]+)?(?P<name>[\w$]+)[ \t]*[:=]"
            ),
        )],
        Shared::CFunctions => vec![(
            Some(NodeKind::Function),
            format!(
                r"^(?:\[\[[^\]\n]*\]\][ \t]*)*[A-Za-z_][\w \t*&<>:,\[\]]*?[ \t*&]{NAME}[ \t]*\([^;{{}}()]*(?:\([^;{{}}()]*\)[^;{{}}()]*)*\)[^;{{}}()=]*\{{"
            ),
        )],
        Shared::Modified => vec![(
            Some(NodeKind::Function),
            format!(
                r"^[ \t]*{MODIFIERS}+(?:[\w.<>\[\],?*&]+[ \t]+)*?(?P<name>\w+)[ \t]*\([^;{{}}()]*(?:\([^;{{}}()]*\)[^;{{}}()]*)*\)[^;{{}}()=]*\{{"
            ),
        )],
    }
}

fn keyword_kind(word: &str) -> NodeKind {
    match word {
        "struct" | "record" | "union" => NodeKind::Struct,
        "interface" | "protocol" => NodeKind::Interface,
        "trait" => NodeKind::Trait,
        "enum" => NodeKind::Enum,
        "module" | "namespace" | "package" => NodeKind::Module,
        _ => NodeKind::Class,
    }
}

/// Words that read like a definition or a call but never name one.
const RESERVED: &[&str] = &[
    "if", "else", "elif", "elsif", "elseif", "for", "foreach", "while", "until", "switch", "case",
    "match", "when", "return", "catch", "do", "try", "end", "new", "sizeof", "typeof", "defined",
    "and", "or", "not", "in", "is", "of", "the", "a", "an", "to", "function", "class", "with",
];

fn line_regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .multi_line(true)
        .crlf(true)
        .size_limit(PATTERN_SIZE_LIMIT)
        .build()
        .map_err(|e| e.to_string())
}

/// Compiles a user pattern, which must capture `group` or one unnamed group.
pub(crate) fn compile(pattern: &str, group: &str) -> Result<Regex, String> {
    let re = line_regex(pattern)?;
    if re.capture_names().flatten().any(|n| n == group) || re.captures_len() == 2 {
        Ok(re)
    } else {
        Err(format!(
            "pattern {pattern:?} needs a (?P<{group}>...) group"
        ))
    }
}

impl Rules {
    pub(crate) fn of(p: &Profile) -> Self {
        let built_in = |re: &str| line_regex(re).expect("built-in patterns are valid");
        let own = p.rules.iter().map(|(k, re)| (Some(*k), (*re).to_owned()));
        let shared = p.shared.iter().flat_map(|s| shared_rules(*s));
        let owned = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect();
        Self {
            rules: own
                .chain(shared)
                .map(|(kind, re)| Rule::new(kind, built_in(&re)))
                .collect(),
            imports: p.imports.iter().map(|re| built_in(re)).collect(),
            blocks: match p.blocks {
                BlockSpec::Braces => Blocks::Braces,
                BlockSpec::Indent => Blocks::Indent,
                BlockSpec::End(word) => Blocks::end(word).expect("built-in patterns are valid"),
                BlockSpec::Parens => Blocks::Parens,
                BlockSpec::Until(c) => Blocks::Until(c),
                BlockSpec::Next => Blocks::Next,
                BlockSpec::Line => Blocks::Line,
                BlockSpec::Guess => Blocks::Guess,
            },
            line_comments: owned(p.line_comments),
            block_comments: p
                .block_comments
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect(),
            strings: owned(p.strings),
            comments_lead: std::ptr::eq(p, &crate::languages::UNKNOWN),
        }
    }

    /// Definitions, imports and same-file calls of `src`. `path` is root-relative.
    pub(crate) fn analyze(&self, path: &str, src: &str) -> Parsed {
        let text = Masked::of(self, src);
        let defs = self.definitions(&text);
        let mut refs: Vec<RefAt> = Vec::new();
        for re in &self.imports {
            for c in re.captures_iter(&text.code) {
                let Some(m) = group(&c, "path") else { continue };
                refs.extend(import_path(m.as_str()).map(|p| file_import(path, &p, m.start())));
            }
        }
        refs.extend(local_calls(&defs, &text.bare));
        Parsed {
            defs,
            refs,
            docs: text.comments,
            ..Parsed::default()
        }
    }

    fn definitions(&self, text: &Masked) -> Vec<RawDef> {
        let mut ends = Ends::of(self, &text.bare);
        let mut found: Vec<(Range<usize>, Range<usize>, NodeKind)> = Vec::new();
        for rule in &self.rules {
            for c in rule.re.captures_iter(&text.code) {
                let (Some(all), Some(name)) = (c.get(0), group(&c, "name")) else {
                    continue;
                };
                let start = all.start() + all.as_str().len() - all.as_str().trim_start().len();
                // A match that starts inside a string literal is text, not code.
                let quoted = text.bare.as_bytes().get(start) != text.code.as_bytes().get(start);
                let first = first_word(&text.code[start..]);
                if quoted
                    || RESERVED.contains(&name.as_str())
                    || rule.kind == Some(NodeKind::Function)
                        && matches!(first, "return" | "else" | "new" | "throw" | "case" | "goto")
                {
                    continue;
                }
                let kind = rule
                    .kind
                    .unwrap_or_else(|| keyword_kind(c.name("kw").map_or("", |k| k.as_str())));
                found.push((start..all.end(), name.range(), kind));
            }
        }
        // Rules are listed from most to least specific: the first to name a spot wins.
        found.sort_by_key(|(all, ..)| all.start);
        let mut seen = HashSet::new();
        found.retain(|(_, name, _)| seen.insert(name.start));
        found.dedup_by_key(|(all, ..)| all.start);
        if let Blocks::End(close) = &self.blocks {
            let heads = found.iter().map(|(head, _, kind)| (head.start, *kind));
            ends.match_closers(close, &text.bare, heads);
        }

        let mut out: Vec<RawDef> = Vec::with_capacity(found.len());
        // What a function or a constant holds is a detail.
        let mut details_until = 0;
        for (i, (head, name, kind)) in found.iter().enumerate() {
            let next = found.get(i + 1).map_or(text.bare.len(), |f| f.0.start);
            let (end, body) = self.extent(text, &ends, head, next, *kind);
            if head.start < details_until {
                continue;
            }
            if matches!(kind, NodeKind::Function | NodeKind::Const) {
                details_until = end;
            }
            // Clauses of one function (`f 0 = ..`, `f n = ..`) are one definition.
            let full = &text.code[name.clone()];
            // `function Service:stop()` defines `stop` on `Service`.
            let (owner, short) = match &self.blocks {
                Blocks::End(_) if *kind == NodeKind::Function => full
                    .rfind(['.', ':'])
                    .filter(|&i| i > 0 && i + 1 < full.len())
                    .map_or((None, full), |i| {
                        (Some(full[..i].replace(':', ".")), &full[i + 1..])
                    }),
                _ => (None, full),
            };
            if let Some(last) = out.last_mut().filter(|d| {
                d.kind == NodeKind::Function
                    && *kind == NodeKind::Function
                    && d.name == short
                    && d.owner == owner
                    && !matches!(self.blocks, Blocks::Braces)
                    && text.bare[d.range.end.min(head.start)..head.start]
                        .trim()
                        .is_empty()
            }) {
                last.range.end = last.range.end.max(end);
                continue;
            }
            out.push(RawDef {
                kind: *kind,
                name: short.to_owned(),
                owner,
                range: head.start..end,
                head: body
                    .as_ref()
                    .map_or_else(
                        || line_end(&text.bare, head.end.max(head.start + 1) - 1),
                        |b| b.start,
                    )
                    .min(end),
                body: body.filter(|_| matches!(kind, NodeKind::Function | NodeKind::Method)),
            });
        }
        out
    }

    /// End of a definition whose pattern matched `head`, and its body.
    fn extent(
        &self,
        text: &Masked,
        ends: &Ends,
        head: &Range<usize>,
        next: usize,
        kind: NodeKind,
    ) -> (usize, Option<Range<usize>>) {
        let src = text.bare.as_str();
        // `head` may already hold the opening brace, or the line break after the name.
        let first_line = line_end(src, head.end.max(head.start + 1) - 1);
        let one_line = (first_line, None);
        let limit = next.saturating_add(HEAD_OVERRUN).min(src.len());
        if src[head.start..].starts_with('#') {
            // A preprocessor directive runs over lines continued by a backslash.
            let mut end = first_line;
            while src[..end].ends_with('\\') && end < limit {
                end = line_end(src, next_line(src, end));
            }
            return (end, None);
        }
        let value = matches!(kind, NodeKind::Const | NodeKind::Type)
            && !src[head.start..first_line].contains(['{', '(', '[']);
        match &self.blocks {
            Blocks::Braces | Blocks::Guess | Blocks::End(_) if value => one_line,
            Blocks::Braces => braces(src, ends, head.start, limit).unwrap_or(one_line),
            Blocks::Guess => {
                braces(src, ends, head.start, limit).unwrap_or_else(|| indented(src, head.start))
            }
            Blocks::Indent => indented(src, head.start),
            Blocks::End(_) => {
                if matches!(kind, NodeKind::Const | NodeKind::Type) {
                    return braces(src, ends, head.start, limit).unwrap_or(one_line);
                }
                let Some(&(start, end)) = ends.closed.get(&head.start) else {
                    return one_line;
                };
                let body = src[..start].trim_end().len();
                (
                    line_end(src, end),
                    body_after(src, line_end(src, head.start), body),
                )
            }
            Blocks::Parens => ends
                .pairs
                .get(&head.start)
                .map_or(one_line, |&end| (end, None)),
            Blocks::Until(c) => {
                let mut end = line_end(src, head.start);
                // Last character written so far, blank lines aside.
                let mut last = src[head.start..end].trim_end().chars().next_back();
                while end < limit && last != Some(*c) {
                    let from = end;
                    end = line_end(src, end + 1);
                    last = src[from..end].trim_end().chars().next_back().or(last);
                }
                if last != Some(*c) {
                    end = src[..next].trim_end().len().max(first_line);
                }
                (end, body_after(src, head.end, end))
            }
            Blocks::Next => {
                let end = src[..next].trim_end().len().max(first_line);
                (end, body_after(src, first_line, end))
            }
            Blocks::Line => one_line,
        }
    }
}

fn group<'t>(c: &Captures<'t>, name: &str) -> Option<regex::Match<'t>> {
    c.name(name)
        .or_else(|| c.get(1).filter(|_| c.len() == 2))
        .filter(|m| !m.is_empty())
}

fn first_word(s: &str) -> &str {
    let end = s
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    &s[..end]
}

fn line_end(src: &str, at: usize) -> usize {
    let at = at.min(src.len());
    let end = src.as_bytes()[at..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(src.len(), |i| at + i);
    if end > at && src.as_bytes()[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

fn indent_of(line: &str) -> usize {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count()
}

fn column(src: &str, at: usize) -> usize {
    let start = src[..at].rfind('\n').map_or(0, |i| i + 1);
    indent_of(&src[start..])
}

fn body_after(src: &str, from: usize, end: usize) -> Option<Range<usize>> {
    let from = from.min(end);
    let start = from + src[from..end].len() - src[from..end].trim_start().len();
    (start < end).then_some(start..end)
}

/// Block ends, found once per file so that thousands of unbalanced
/// definitions stay linear.
struct Ends {
    /// Opening bracket -> just after its closing one.
    pairs: HashMap<usize, usize>,
    /// Closing words: start, end and indentation.
    closers: Vec<(usize, usize, usize)>,
    /// Definition start -> start and end of its closing word.
    closed: HashMap<usize, (usize, usize)>,
}

impl Ends {
    fn of(rules: &Rules, src: &str) -> Self {
        let (open, close) = match rules.blocks {
            Blocks::Parens => (b'(', b')'),
            _ => (b'{', b'}'),
        };
        let mut pairs = HashMap::new();
        let mut stack = Vec::new();
        for (i, &b) in src.as_bytes().iter().enumerate() {
            if b == open {
                stack.push(i);
            } else if b == close {
                if let Some(start) = stack.pop() {
                    pairs.insert(start, i + 1);
                }
            }
        }
        let closers = match &rules.blocks {
            Blocks::End(close) => close
                .find_iter(src)
                .map(|m| {
                    let start = m.end() - m.as_str().trim_start().len();
                    (start, m.end(), column(src, start))
                })
                .collect(),
            _ => Vec::new(),
        };
        Self {
            pairs,
            closers,
            closed: HashMap::new(),
        }
    }

    /// Pairs definitions with closing words by indentation. A definition still
    /// open when the next one starts at its level is a bare declaration, except
    /// a module, whose members may not be indented.
    fn match_closers(
        &mut self,
        close: &Regex,
        src: &str,
        heads: impl Iterator<Item = (usize, NodeKind)>,
    ) {
        let mut heads = heads
            .filter(|&(at, kind)| {
                let line = src[at..line_end(src, at)].trim_end_matches([';', ' ', '\t']);
                let last = line.rsplit([' ', '\t', ';', ')']).next().unwrap_or("");
                !matches!(kind, NodeKind::Const | NodeKind::Type) && !close.is_match(last)
            })
            .peekable();
        let mut open: Vec<(usize, usize, NodeKind)> = Vec::new();
        for &(start, end, level) in &self.closers {
            while let Some((at, kind)) = heads.next_if(|h| h.0 < start) {
                let base = column(src, at);
                while open
                    .last()
                    .is_some_and(|o| o.0 >= base && o.2 != NodeKind::Module)
                {
                    open.pop();
                }
                open.push((base, at, kind));
            }
            // Everything deeper ends here, plus one definition at the same level.
            while let Some(&(base, at, _)) = open.last().filter(|o| o.0 >= level) {
                self.closed.insert(at, (start, end));
                open.pop();
                if base == level {
                    break;
                }
            }
        }
    }
}

/// The `{ }` block of the statement starting at `at`, unless a `;` or a blank
/// line comes first. Only opens before `limit`.
fn braces(
    src: &str,
    ends: &Ends,
    at: usize,
    limit: usize,
) -> Option<(usize, Option<Range<usize>>)> {
    let mut parens = 0i32;
    let mut blank = false;
    for (i, &b) in src.as_bytes()[..limit].iter().enumerate().skip(at) {
        match b {
            b'(' | b'[' => parens += 1,
            b')' | b']' => parens -= 1,
            b'{' if parens <= 0 => {
                let end = *ends.pairs.get(&i)?;
                return Some((end, Some(i..end)));
            }
            b';' | b'}' if parens <= 0 => return None,
            b'\n' if blank => return None,
            _ => {}
        }
        blank = b == b'\n' || blank && b.is_ascii_whitespace();
    }
    None
}

/// Lines after the first that are indented deeper, or that close it (`)`, `}`).
fn indented(src: &str, at: usize) -> (usize, Option<Range<usize>>) {
    let base = column(src, at);
    let first = line_end(src, at);
    let (mut end, mut pos, mut body) = (first, next_line(src, first), None);
    while pos < src.len() {
        let stop = line_end(src, pos);
        let line = &src[pos..stop];
        if !line.trim().is_empty() {
            let closes = line.trim_start().starts_with([')', '}', ']']);
            if indent_of(line) <= base && !closes {
                break;
            }
            if indent_of(line) > base && body.is_none() {
                body = Some(pos + indent_of(line));
            }
            end = pos + line.trim_end().len();
        }
        pos = next_line(src, stop);
    }
    (end, body.map(|b| b..end))
}

/// First byte of the line after the one ending at `end`.
fn next_line(src: &str, end: usize) -> usize {
    src[end..].find('\n').map_or(src.len(), |i| end + i + 1)
}

/// Source with comments, then also strings, replaced by spaces: same length,
/// same lines, so offsets carry over.
struct Masked {
    code: String,
    bare: String,
    comments: Vec<Range<usize>>,
}

impl Masked {
    fn of(r: &Rules, src: &str) -> Self {
        let bytes = src.as_bytes();
        let (mut code, mut bare) = (bytes.to_vec(), bytes.to_vec());
        let mut comments = Vec::new();
        let mut line_start = true;
        let mut i = 0;
        while i < bytes.len() {
            let rest = &bytes[i..];
            if rest[0] == b'\n' {
                line_start = true;
                i += 1;
                continue;
            }
            if rest[0].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            let block = r
                .block_comments
                .iter()
                .find(|(open, _)| rest.starts_with(open.as_bytes()));
            let starts = |c: &String| {
                // `rem` is only a comment as the first word of a line.
                let word = c.as_bytes()[0].is_ascii_alphabetic();
                rest.starts_with(c.as_bytes())
                    && (line_start || !r.comments_lead && !word)
                    // `#include` is no comment when the language is unknown.
                    && (!r.comments_lead && !word
                        || rest.get(c.len()).is_none_or(|b| !b.is_ascii_alphanumeric()))
            };
            let end = if let Some((open, close)) = block {
                find(bytes, i + open.len(), close.as_bytes())
                    .map_or(bytes.len(), |e| e + close.len())
            } else if r.line_comments.iter().any(starts) {
                line_end(src, i)
            } else {
                line_start = false;
                if let Some(q) = r.strings.iter().find(|q| rest.starts_with(q.as_bytes())) {
                    let end = string_end(bytes, i, q.as_bytes());
                    blank(&mut bare, i..end);
                    i = end;
                } else {
                    i += 1;
                }
                continue;
            };
            blank(&mut code, i..end);
            blank(&mut bare, i..end);
            comments.push(i..end);
            i = end;
        }
        let text = |b| String::from_utf8(b).expect("whole characters are replaced by spaces");
        Self {
            code: text(code),
            bare: text(bare),
            comments,
        }
    }
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let from = from.min(bytes.len());
    bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| from + i)
}

/// End of the string opened by `quote` at `at`. Single-character quotes end
/// with their line, so a stray apostrophe cannot swallow the file.
fn string_end(bytes: &[u8], at: usize, quote: &[u8]) -> usize {
    let multi_line = quote.len() > 1 || quote == b"`";
    let mut i = at + quote.len();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quote != b"`" && bytes.get(i + 1).is_some_and(u8::is_ascii) => i += 2,
            b'\n' if !multi_line => return i,
            _ if bytes[i..].starts_with(quote) => return i + quote.len(),
            _ => i += 1,
        }
    }
    bytes.len()
}

fn blank(buf: &mut [u8], range: Range<usize>) {
    for b in &mut buf[range] {
        if !matches!(b, b'\n' | b'\r') {
            *b = b' ';
        }
    }
}

/// File path an import names, or `None` when it reads like an external package.
fn import_path(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches(['"', '\'', '<', '>', '`', ';']);
    let path = if raw.contains('/') || raw.contains('\\') {
        raw.replace('\\', "/")
    } else if raw.contains("::") {
        raw.replace("::", "/")
    } else if raw.rsplit_once('.').is_some_and(|(stem, ext)| {
        let short = (1..=4).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_lowercase());
        !stem.contains('.') && (short || Lang::from_path(Path::new(raw)).is_some())
    }) {
        // `ring.sol`: one dot and a short lowercase tail is a file extension.
        raw.to_owned()
    } else if raw.contains('.') {
        raw.trim_matches('.').replace('.', "/")
    } else {
        // A single word may be a sibling file; anything else would be a guess.
        format!("./{raw}")
    };
    let named = path
        .rsplit('/')
        .next()
        .is_some_and(|last| last.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
    // Packages and URLs (`@openzeppelin/..`, `https://..`) are not in the repository.
    let external = path.starts_with(['@', '$', '/']) || path.contains("://");
    (named && !external).then_some(path)
}

/// Bare calls to functions this file defines exactly once.
fn local_calls(defs: &[RawDef], bare: &str) -> Vec<RefAt> {
    static CALL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Za-z_]\w*[ \t]*\(").expect("valid pattern"));
    // `None` once a name is defined twice.
    let mut by_name: HashMap<&str, Option<&RawDef>> = HashMap::new();
    for d in defs {
        by_name
            .entry(&d.name)
            .and_modify(|e| *e = None)
            .or_insert(Some(d));
    }
    CALL.find_iter(bare)
        .filter_map(|m| {
            let name = m.as_str().trim_end_matches('(').trim_end();
            // `x.name(`, `x:name(` and `x->name(` have a receiver of unknown type.
            let receiver = bare[..m.start()].ends_with(['.', ':', '>', '$', '@', '\\']);
            if receiver || RESERVED.contains(&name) {
                return None;
            }
            let d = by_name.get(name).copied().flatten()?;
            // The name in its own definition is not a call.
            let head = (d.range.start..d.head).contains(&m.start());
            (d.kind == NodeKind::Function && d.owner.is_none() && !head)
                .then(|| RefAt::local(EdgeKind::Calls, name, m.start()))
        })
        .collect()
}
