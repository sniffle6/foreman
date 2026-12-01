//! Syntax colour for the Diff window: each side of a `Doc` parsed as a whole
//! file by tree-sitter, on the worker, into per-line colour runs. No egui.
use super::diff::{Doc, Side};
use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

/// What a piece of code is, as far as its colour goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tok {
    Keyword,
    Str,
    Comment,
    /// Numbers, booleans, named constants, string escapes.
    Constant,
    Type,
    Function,
    /// Fields, config keys, markup attributes.
    Property,
}

/// One coloured stretch of a line, in columns (chars) like `Cell::hot`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Run {
    pub(super) cols: Range<u32>,
    pub(super) tok: Tok,
}

/// The capture names coloured, and as what. A grammar's `a.b.c` capture takes
/// the entry that names the most of its parts, so `keyword` covers
/// `keyword.control`. Captures matching no entry (variables, operators,
/// punctuation) stay the plain text colour: on purpose, the fewer colours on
/// a line the easier a change is to see.
const NAMES: &[(&str, Option<Tok>)] = &[
    ("keyword", Some(Tok::Keyword)),
    ("variable.builtin", Some(Tok::Keyword)),
    ("tag", Some(Tok::Keyword)),
    ("text.title", Some(Tok::Keyword)),
    ("markup.heading", Some(Tok::Keyword)),
    ("string", Some(Tok::Str)),
    ("text.literal", Some(Tok::Str)),
    ("markup.raw", Some(Tok::Str)),
    ("text.uri", Some(Tok::Str)),
    ("comment", Some(Tok::Comment)),
    ("number", Some(Tok::Constant)),
    ("boolean", Some(Tok::Constant)),
    ("constant", Some(Tok::Constant)),
    ("escape", Some(Tok::Constant)),
    ("string.escape", Some(Tok::Constant)),
    ("type", Some(Tok::Type)),
    ("constructor", Some(Tok::Type)),
    ("function", Some(Tok::Function)),
    ("property", Some(Tok::Property)),
    ("attribute", Some(Tok::Property)),
    ("string.special.key", Some(Tok::Property)),
    ("text.reference", Some(Tok::Property)),
    ("markup.link", Some(Tok::Property)),
    // Switches colour off inside another token: the `${...}` in a template
    // string is code, not string.
    ("embedded", None),
];

/// Our own queries for Markdown's block grammar; the crate's do not work
/// with `tree-sitter-highlight`:
/// - Its injections hand the inner grammar a node minus its child nodes,
///   and in this grammar every punctuation char is one: the inline grammar
///   never sees a backtick, a fenced block's language never sees a brace.
///   `injection.include-children` passes the text whole.
/// - It colours a whole fenced block, then switches colour off for its
///   content at the offset where the injected language's first token starts.
///   Two captures from different layers starting at one offset arrive
///   inner-first, and the ends then close the wrong one. So nothing here
///   starts where an injected token can: a heading is captured from its `#`.
const MARKDOWN_HIGHLIGHTS: &str = r#"
[(atx_heading) (setext_heading)] @text.title
[(indented_code_block) (fenced_code_block_delimiter) (info_string)] @text.literal
(link_destination) @text.uri
(link_label) @text.reference
(backslash_escape) @string.escape
"#;
const MARKDOWN_INJECTIONS: &str = r#"
(fenced_code_block
  (info_string (language) @injection.language)
  (code_fence_content) @injection.content
  (#set! injection.include-children))
((html_block) @injection.content
  (#set! injection.language "html")
  (#set! injection.include-children))
((minus_metadata) @injection.content
  (#set! injection.language "yaml")
  (#set! injection.include-children))
((plus_metadata) @injection.content
  (#set! injection.language "toml")
  (#set! injection.include-children))
((inline) @injection.content
  (#set! injection.language "markdown_inline")
  (#set! injection.include-children))
"#;

/// Past this many bytes a side is left plain. Colouring holds the diff back
/// until it is done; see the measurement in the test below.
const MAX_BYTES: usize = 2 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lang {
    Rust,
    CSharp,
    C,
    Cpp,
    TypeScript,
    Tsx,
    JavaScript,
    Html,
    Css,
    Json,
    Toml,
    Xml,
    Yaml,
    Markdown,
    MarkdownInline,
    Python,
    PowerShell,
}

impl Lang {
    #[cfg(test)]
    const ALL: [Lang; 17] = [
        Lang::Rust,
        Lang::CSharp,
        Lang::C,
        Lang::Cpp,
        Lang::TypeScript,
        Lang::Tsx,
        Lang::JavaScript,
        Lang::Html,
        Lang::Css,
        Lang::Json,
        Lang::Toml,
        Lang::Xml,
        Lang::Yaml,
        Lang::Markdown,
        Lang::MarkdownInline,
        Lang::Python,
        Lang::PowerShell,
    ];

    /// By file extension, or by the name another grammar injects it under
    /// (a fenced block's info string, `<script>`); both lower case.
    fn named(name: &str) -> Option<Lang> {
        Some(match name {
            "rs" | "rust" => Lang::Rust,
            "cs" | "csharp" | "c#" => Lang::CSharp,
            "c" => Lang::C,
            // A `.h` is as often C++ as C, and the C++ grammar reads both.
            "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "inl" | "c++" => Lang::Cpp,
            "ts" | "mts" | "cts" | "typescript" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "js" | "mjs" | "cjs" | "jsx" | "javascript" => Lang::JavaScript,
            "html" | "htm" => Lang::Html,
            "css" => Lang::Css,
            "json" | "jsonc" => Lang::Json,
            "toml" => Lang::Toml,
            "xml" | "csproj" | "fsproj" | "vbproj" | "props" | "targets" | "xaml" | "axaml"
            | "svg" | "resx" | "nuspec" | "slnx" => Lang::Xml,
            "yaml" | "yml" => Lang::Yaml,
            "md" | "markdown" => Lang::Markdown,
            "markdown_inline" => Lang::MarkdownInline,
            "py" | "pyi" | "pyw" | "python" => Lang::Python,
            "ps1" | "psm1" | "psd1" | "powershell" | "pwsh" => Lang::PowerShell,
            _ => return None,
        })
    }

    fn of_path(path: &str) -> Option<Lang> {
        let name = path.rsplit('/').next()?;
        let (_, ext) = name.rsplit_once('.')?;
        Lang::named(&ext.to_ascii_lowercase())
    }

    /// Built on first use and kept: building one costs tens of ms. `None`
    /// when the grammar and its queries disagree; that side then stays plain.
    fn config(self) -> Option<&'static HighlightConfiguration> {
        static CONFIGS: [OnceLock<Option<HighlightConfiguration>>; 17] =
            [const { OnceLock::new() }; 17];
        CONFIGS[self as usize]
            .get_or_init(|| {
                let (language, highlights, injections) = self.parts();
                let mut config = HighlightConfiguration::new(
                    language,
                    format!("{self:?}"),
                    &highlights,
                    injections,
                    "",
                )
                .ok()?;
                let names: Vec<&str> = NAMES.iter().map(|n| n.0).collect();
                config.configure(&names);
                Some(config)
            })
            .as_ref()
    }

    /// Grammar, highlights query, injections query. A grammar built on
    /// another ships only its own additions, so its base's query follows it.
    fn parts(self) -> (tree_sitter::Language, String, &'static str) {
        use tree_sitter_javascript as js;
        use tree_sitter_typescript as ts;
        let (language, highlights, injections): (tree_sitter::Language, &[&str], &str) = match self
        {
            Lang::Rust => (
                tree_sitter_rust::LANGUAGE.into(),
                &[tree_sitter_rust::HIGHLIGHTS_QUERY],
                tree_sitter_rust::INJECTIONS_QUERY,
            ),
            Lang::CSharp => (
                tree_sitter_c_sharp::LANGUAGE.into(),
                &[tree_sitter_c_sharp::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::C => (
                tree_sitter_c::LANGUAGE.into(),
                &[tree_sitter_c::HIGHLIGHT_QUERY],
                "",
            ),
            Lang::Cpp => (
                tree_sitter_cpp::LANGUAGE.into(),
                &[
                    tree_sitter_cpp::HIGHLIGHT_QUERY,
                    tree_sitter_c::HIGHLIGHT_QUERY,
                ],
                "",
            ),
            Lang::TypeScript => (
                ts::LANGUAGE_TYPESCRIPT.into(),
                &[ts::HIGHLIGHTS_QUERY, js::HIGHLIGHT_QUERY],
                js::INJECTIONS_QUERY,
            ),
            Lang::Tsx => (
                ts::LANGUAGE_TSX.into(),
                &[
                    ts::HIGHLIGHTS_QUERY,
                    js::JSX_HIGHLIGHT_QUERY,
                    js::HIGHLIGHT_QUERY,
                ],
                js::INJECTIONS_QUERY,
            ),
            Lang::JavaScript => (
                js::LANGUAGE.into(),
                &[js::JSX_HIGHLIGHT_QUERY, js::HIGHLIGHT_QUERY],
                js::INJECTIONS_QUERY,
            ),
            Lang::Html => (
                tree_sitter_html::LANGUAGE.into(),
                &[tree_sitter_html::HIGHLIGHTS_QUERY],
                tree_sitter_html::INJECTIONS_QUERY,
            ),
            Lang::Css => (
                tree_sitter_css::LANGUAGE.into(),
                &[tree_sitter_css::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::Json => (
                tree_sitter_json::LANGUAGE.into(),
                &[tree_sitter_json::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::Toml => (
                tree_sitter_toml_ng::LANGUAGE.into(),
                &[tree_sitter_toml_ng::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::Xml => (
                tree_sitter_xml::LANGUAGE_XML.into(),
                &[tree_sitter_xml::XML_HIGHLIGHT_QUERY],
                "",
            ),
            Lang::Yaml => (
                tree_sitter_yaml::LANGUAGE.into(),
                &[tree_sitter_yaml::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::Markdown => (
                tree_sitter_md::LANGUAGE.into(),
                &[MARKDOWN_HIGHLIGHTS],
                MARKDOWN_INJECTIONS,
            ),
            Lang::MarkdownInline => (
                tree_sitter_md::INLINE_LANGUAGE.into(),
                &[tree_sitter_md::HIGHLIGHT_QUERY_INLINE],
                tree_sitter_md::INJECTION_QUERY_INLINE,
            ),
            Lang::Python => (
                tree_sitter_python::LANGUAGE.into(),
                &[tree_sitter_python::HIGHLIGHTS_QUERY],
                "",
            ),
            Lang::PowerShell => (
                tree_sitter_powershell::LANGUAGE.into(),
                &[tree_sitter_powershell::HIGHLIGHTS_QUERY],
                "",
            ),
        };
        (language, highlights.join("\n"), injections)
    }
}

/// Colour both sides of `doc` by the language of their paths. Worker only:
/// a large file takes tenths of a second. A side whose language is unknown,
/// or that is past `MAX_BYTES`, or cut short by `cancel`, keeps no runs.
pub(super) fn colour(doc: &mut Doc, old_path: &str, new_path: &str, cancel: &AtomicBool) {
    let side = |side: Side, path: &str| -> Option<(Lang, String)> {
        let lang = Lang::of_path(path)?;
        let mut source = String::new();
        for cell in doc.rows.iter().filter_map(|r| r.cell(side)) {
            source.push_str(&cell.text);
            source.push('\n');
        }
        (source.len() <= MAX_BYTES).then_some((lang, source))
    };
    let (old, new) = (side(Side::Old, old_path), side(Side::New, new_path));
    let run = |job: &Option<(Lang, String)>| {
        let (lang, source) = job.as_ref()?;
        highlight(*lang, source, cancel)
    };
    // The two sides are separate files: one core each.
    let (old, new) = std::thread::scope(|s| {
        let old = s.spawn(|| run(&old));
        let new = run(&new);
        (old.join().ok().flatten(), new)
    });
    let (mut old, mut new) = (
        old.unwrap_or_default().into_iter(),
        new.unwrap_or_default().into_iter(),
    );
    for row in &mut doc.rows {
        for (cell, runs) in [(&mut row.old, &mut old), (&mut row.new, &mut new)] {
            if let Some(cell) = cell {
                cell.syntax = runs.next().unwrap_or_default();
            }
        }
    }
}

/// The colour runs of each `\n`-separated line of `source`.
fn highlight(lang: Lang, source: &str, cancel: &AtomicBool) -> Option<Vec<Vec<Run>>> {
    let config = lang.config()?;
    let mut highlighter = Highlighter::new();
    let events = highlighter
        .highlight(config, source.as_bytes(), None, None, |name| {
            Lang::named(&name.to_ascii_lowercase())?.config()
        })
        .ok()?;
    let mut lines = Lines::new(source);
    // Innermost capture last; it is the one that shows.
    let mut open: Vec<Option<Tok>> = Vec::new();
    for (n, event) in events.enumerate() {
        if n % 4096 == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        match event.ok()? {
            HighlightEvent::HighlightStart(h) => open.push(NAMES[h.0].1),
            HighlightEvent::HighlightEnd => {
                open.pop();
            }
            HighlightEvent::Source { start, end } => {
                if let Some(&Some(tok)) = open.last() {
                    lines.push(start..end, tok);
                }
            }
        }
    }
    Some(lines.out)
}

/// Sorts byte ranges of a whole source into per-line column runs. Ranges
/// must come in rising order, which is how the highlighter emits them.
struct Lines<'a> {
    source: &'a str,
    /// Byte offset one past each line's text (its `\n`, or the source end).
    ends: Vec<usize>,
    out: Vec<Vec<Run>>,
    line: usize,
    /// A byte offset in `line` and the column it is at, so a line's columns
    /// are counted once however many runs it has.
    at: (usize, u32),
}
impl<'a> Lines<'a> {
    fn new(source: &'a str) -> Self {
        let mut ends: Vec<usize> = source
            .bytes()
            .enumerate()
            .filter(|(_, b)| *b == b'\n')
            .map(|(i, _)| i)
            .collect();
        if !source.ends_with('\n') && !source.is_empty() {
            ends.push(source.len());
        }
        Lines {
            source,
            out: vec![Vec::new(); ends.len()],
            ends,
            line: 0,
            at: (0, 0),
        }
    }
    fn push(&mut self, bytes: Range<usize>, tok: Tok) {
        let mut start = bytes.start;
        while start < bytes.end && self.line < self.ends.len() {
            let line_end = self.ends[self.line];
            if start > line_end {
                self.line += 1;
                self.at = (line_end + 1, 0);
                continue;
            }
            let end = bytes.end.min(line_end);
            if start < end {
                let cols = self.col(start)..self.col(end);
                match self.out[self.line].last_mut() {
                    Some(last) if last.tok == tok && last.cols.end == cols.start => {
                        last.cols.end = cols.end
                    }
                    _ => self.out[self.line].push(Run { cols, tok }),
                }
            }
            // Past the newline, if the range runs on.
            start = end + usize::from(end == line_end);
        }
    }
    fn col(&mut self, byte: usize) -> u32 {
        let (from, col) = self.at;
        let col = col + self.source[from..byte].chars().count() as u32;
        self.at = (byte, col);
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag() -> AtomicBool {
        AtomicBool::new(false)
    }
    /// Each line's runs as (text, tok).
    fn toks(lang: Lang, source: &str) -> Vec<Vec<(String, Tok)>> {
        let runs = highlight(lang, source, &flag()).unwrap();
        let lines: Vec<&str> = source.lines().collect();
        assert_eq!(runs.len(), lines.len());
        runs.iter()
            .zip(lines)
            .map(|(runs, line)| {
                runs.iter()
                    .map(|r| {
                        let text = line
                            .chars()
                            .skip(r.cols.start as usize)
                            .take(r.cols.len())
                            .collect();
                        (text, r.tok)
                    })
                    .collect()
            })
            .collect()
    }
    fn has(line: &[(String, Tok)], text: &str, tok: Tok) -> bool {
        line.iter().any(|(t, k)| t == text && *k == tok)
    }

    #[test]
    fn every_language_builds_and_colours_something() {
        // A grammar and a query from different crates can disagree; that
        // must fail here, not show as a silently plain file.
        for lang in Lang::ALL {
            assert!(lang.config().is_some(), "{lang:?}");
        }
        for (lang, source) in [
            (Lang::Rust, "fn main() {}\n"),
            (Lang::CSharp, "class A { int x = 1; }\n"),
            (Lang::C, "int main(void) { return 0; }\n"),
            (Lang::Cpp, "class A { public: int x = 1; };\n"),
            (Lang::TypeScript, "const x: number = 1;\n"),
            (Lang::Tsx, "const x = <div className=\"a\">1</div>;\n"),
            (Lang::JavaScript, "const x = 1;\n"),
            (Lang::Html, "<p class=\"a\">x</p>\n"),
            (Lang::Css, "a { color: red; }\n"),
            (Lang::Json, "{\"a\": 1}\n"),
            (Lang::Toml, "a = 1\n"),
            (Lang::Xml, "<a b=\"c\">x</a>\n"),
            (Lang::Yaml, "a: 1\n"),
            (Lang::Markdown, "# Title\n"),
            (Lang::Python, "def f():\n    return 1\n"),
            (Lang::PowerShell, "function F { return 1 }\n"),
        ] {
            let runs = highlight(lang, source, &flag()).unwrap();
            assert!(runs.iter().any(|l| !l.is_empty()), "{lang:?}");
        }
    }

    #[test]
    fn runs_are_columns_per_line_not_bytes_in_the_file() {
        let t = toks(
            Lang::Rust,
            "// café\nfn main() {\n    let s = \"hé\"; /* a\n    b */ 12\n}\n",
        );
        assert_eq!(t[0], [("// café".to_string(), Tok::Comment)]);
        assert!(has(&t[1], "fn", Tok::Keyword));
        assert!(has(&t[1], "main", Tok::Function));
        assert!(has(&t[2], "let", Tok::Keyword));
        assert!(has(&t[2], "\"hé\"", Tok::Str));
        // A token over a line break is one run on each line, and columns
        // still count from each line's own start after the two-byte `é`.
        assert!(has(&t[2], "/* a", Tok::Comment));
        assert!(has(&t[3], "    b */", Tok::Comment));
        assert!(has(&t[3], "12", Tok::Constant));
        assert!(t[4].is_empty());
    }

    #[test]
    fn markdown_colours_blocks_inline_spans_and_fenced_code() {
        let t = toks(
            Lang::Markdown,
            "# Title\n\nSome `code` here.\n\n```rust\nfn main() {}\n```\n",
        );
        assert_eq!(t[0], [("# Title".to_string(), Tok::Keyword)]);
        assert_eq!(t[2], [("`code`".to_string(), Tok::Str)]);
        assert_eq!(t[4], [("```rust".to_string(), Tok::Str)]);
        // The fenced code is coloured as Rust and as nothing else.
        assert_eq!(
            t[5],
            [
                ("fn".to_string(), Tok::Keyword),
                ("main".to_string(), Tok::Function)
            ]
        );
    }

    #[test]
    fn paths_pick_the_language_by_extension() {
        assert_eq!(Lang::of_path("src/git_history/diff.rs"), Some(Lang::Rust));
        assert_eq!(Lang::of_path("App/Main.CS"), Some(Lang::CSharp));
        assert_eq!(Lang::of_path("web/a.test.tsx"), Some(Lang::Tsx));
        assert_eq!(Lang::of_path("Makefile"), None);
        assert_eq!(Lang::of_path("notes.txt"), None);
    }

    #[test]
    fn a_cancelled_side_keeps_no_runs() {
        let cancelled = AtomicBool::new(true);
        assert_eq!(highlight(Lang::Rust, "fn main() {}\n", &cancelled), None);
    }

    #[test]
    fn each_side_is_coloured_as_its_own_whole_file() {
        use super::super::diff::{Diff, parse};
        // The old file is one block comment; the new one is code. The
        // unchanged middle line is the same text and not the same colour.
        let text = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n-/*\n+//\n fn main() {}\n-*/\n+//\n";
        let doc = |old: &str, new: &str| {
            let Diff::Doc(mut doc) = parse(text.as_bytes()).unwrap() else {
                panic!("not a doc")
            };
            colour(&mut doc, old, new, &flag());
            doc
        };
        let d = doc("f.rs", "f.rs");
        let (old, new) = (
            d.rows[1].old.as_ref().unwrap(),
            d.rows[1].new.as_ref().unwrap(),
        );
        assert_eq!(
            old.syntax,
            [Run {
                cols: 0..12,
                tok: Tok::Comment
            }]
        );
        assert_eq!(
            new.syntax[0],
            Run {
                cols: 0..2,
                tok: Tok::Keyword
            }
        );
        // A side with no known language stays plain; the other is untouched.
        let d = doc("f.txt", "f.rs");
        assert!(
            d.rows
                .iter()
                .all(|r| r.old.iter().all(|c| c.syntax.is_empty()))
        );
        assert!(!d.rows[1].new.as_ref().unwrap().syntax.is_empty());
    }

    #[test]
    fn a_large_file_colours_in_time() {
        // The repo's own largest file, as the window would see one side.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/wm.rs");
        let source = std::fs::read_to_string(path).unwrap().replace('\r', "");
        let start = std::time::Instant::now();
        let runs = highlight(Lang::Rust, &source, &flag()).unwrap();
        eprintln!(
            "wm.rs: {} bytes, {} lines, {} runs, one side in {:?}",
            source.len(),
            runs.len(),
            runs.iter().map(Vec::len).sum::<usize>(),
            start.elapsed()
        );
        assert_eq!(runs.len(), source.lines().count());
    }
}
