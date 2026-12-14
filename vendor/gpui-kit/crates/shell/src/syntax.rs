// HERDR: built-in pure-Rust syntax highlighting for script editors, adapted from Base's showcase.
use std::{collections::HashMap, ops::Range, sync::LazyLock};

use gpui::{Context, HighlightStyle, SharedString, Window};
use gpui_base::input::{
    EditorState, FoldRange, HighlightStyleResolver, InputEdit, InputHighlighter, Rope,
};
use syntect::parsing::{Scope, SyntaxReference, SyntaxSet};

mod lines;
use lines::ParsedLines;

/// Loading the syntax definitions deserializes a few megabytes, so share one set
/// across every highlighter instance. HERDR: bat's set through two-face rather
/// than syntect's defaults, which have no TypeScript, TSX, TOML, Svelte or Vue.
static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// A small, WASM-compatible example adapter for Base's parser-independent
/// highlighting API. Syntect identifies scopes; the application-owned resolver
/// supplies all colors and font styles.
pub(crate) struct SyntectHighlighter {
    language: SharedString,
    syntax: &'static SyntaxReference,
    /// HERDR: the text parsed line by line, so an edit parses again only what it changes.
    parsed: ParsedLines,
    /// Non-overlapping highlights, ordered by start offset.
    highlights: Vec<(Range<usize>, &'static str)>,
    fold_ranges: Vec<FoldRange>,
    /// Scope ids are cheap to compare but expensive to stringify, so remember
    /// the semantic name each one maps to.
    semantic_names: HashMap<Scope, Option<&'static str>>,
}

impl SyntectHighlighter {
    pub(crate) fn new(language: &str) -> Option<Self> {
        let syntax = find_syntax(language)?;

        Some(Self {
            language: language.to_owned().into(),
            syntax,
            parsed: ParsedLines::new(syntax),
            highlights: Vec::new(),
            fold_ranges: Vec::new(),
            semantic_names: HashMap::new(),
        })
    }

    /// Parses `text` again from the first line it changed (see `lines`).
    fn reparse(&mut self, text: String) {
        let markdown = self.syntax.name == "Markdown";
        let names = &mut self.semantic_names;
        let mut name = |scope: Scope| *names.entry(scope).or_insert_with(|| semantic_name(scope, markdown));
        self.parsed.update(text, &SYNTAX_SET, &mut name);
        self.highlights = self.parsed.highlights();
    }
}

fn find_syntax(language: &str) -> Option<&'static SyntaxReference> {
    SYNTAX_SET
        .find_syntax_by_token(language)
        .or_else(|| SYNTAX_SET.find_syntax_by_extension(language))
}

impl InputHighlighter for SyntectHighlighter {
    fn language(&self) -> SharedString {
        self.language.clone()
    }

    fn update(
        &mut self,
        _edit: Option<InputEdit>,
        text: &Rope,
        folding: bool,
        _window: &mut Window,
        _cx: &mut Context<EditorState>,
    ) {
        // HERDR: `syntect` has no incremental mode of its own; `reparse` parses again
        // only the lines the edit changed. Read the rope once and fold that string too.
        self.reparse(text.to_string());
        self.fold_ranges = if folding {
            brace_fold_ranges(self.parsed.text())
        } else {
            Vec::new()
        };
    }

    /// HERDR: several cursors' edits parse once, as the text stands after the last.
    fn update_batch(
        &mut self,
        edits: &[(InputEdit, Rope)],
        folding: bool,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        if let Some((edit, text)) = edits.last() {
            self.update(Some(*edit), text, folding, window, cx);
        }
    }

    fn styles(
        &self,
        range: &Range<usize>,
        resolver: &dyn HighlightStyleResolver,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        resolve_styles(&self.highlights, range, resolver)
    }

    fn fold_ranges(&self, _: &Rope) -> Vec<FoldRange> {
        self.fold_ranges.clone()
    }

    fn fold_ranges_for_edit(&self, _: Range<usize>, _: &Rope) -> Vec<FoldRange> {
        self.fold_ranges.clone()
    }
}

/// Turn the highlights overlapping `range` into gap-free style runs.
///
/// `highlights` is ordered and non-overlapping, so the first candidate is found
/// by binary search instead of scanning the whole document on every frame.
fn resolve_styles(
    highlights: &[(Range<usize>, &'static str)],
    range: &Range<usize>,
    resolver: &dyn HighlightStyleResolver,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let first = highlights.partition_point(|(highlight, _)| highlight.end <= range.start);
    let mut runs = Vec::new();
    let mut cursor = range.start;

    for (highlight_range, name) in &highlights[first..] {
        if highlight_range.start >= range.end {
            break;
        }

        let start = highlight_range.start.max(range.start);
        let end = highlight_range.end.min(range.end);
        if start >= end || end <= cursor {
            continue;
        }
        if cursor < start {
            runs.push((cursor..start, HighlightStyle::default()));
        }
        runs.push((start..end, resolver.style(name).unwrap_or_default()));
        cursor = end;
    }

    if cursor < range.end {
        runs.push((cursor..range.end, HighlightStyle::default()));
    }
    runs
}

fn semantic_name(scope: Scope, markdown: bool) -> Option<&'static str> {
    let scope = scope.build_string();
    // Other grammars, including reStructuredText, use the same markup prefixes.
    if markdown && let Some(name) = markup_name(&scope) {
        return Some(name);
    }
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| scope.starts_with(prefix));
    // HERDR: the dotted names (`type.builtin`, `variable.member`...) tell apart what
    // VS Code's themes color apart; a mod that doesn't name one gets its root's color.
    let name = if starts(&["comment", "punctuation.definition.comment"]) {
        // With the marks that open and close it, as VS Code colors them.
        "comment"
    } else if scope.starts_with("constant.character.escape") {
        "string.escape"
    } else if starts(&["string", "punctuation.definition.string"]) {
        "string"
    } else if scope.starts_with("constant.numeric") {
        "number"
    } else if scope.starts_with("constant.language.boolean") {
        "boolean"
    } else if starts(&["keyword.operator.new", "keyword.operator.expression"]) {
        // `new`, `instanceof`, `typeof`, `in`...: words, colored as keywords.
        "keyword"
    } else if scope.starts_with("keyword.operator") {
        "operator"
    } else if scope.starts_with("keyword.control.default") {
        // `export default`, which VS Code's One Dark colors apart.
        "keyword.default"
    } else if scope.starts_with("keyword") || scope.starts_with("storage") {
        "keyword"
    } else if starts(&["entity.name.function", "support.function"]) {
        "function"
    } else if scope.starts_with("support.class.component") {
        // A JSX component, `<Button>`: a tag that names a type.
        "type.component"
    } else if scope.starts_with("entity.name.tag") {
        // HTML's and JSX's tags, and YAML's keys.
        "tag"
    } else if scope.starts_with("entity.other.attribute-name") {
        // HTML's and JSX's attributes, and CSS's class and id selectors.
        "attribute"
    } else if scope.starts_with("support.type.primitive") {
        // TypeScript's `string`, `number`, `any`...
        "type.builtin"
    } else if scope.starts_with("support.type.builtin") && (scope.ends_with(".ts") || scope.ends_with(".tsx")) {
        // TypeScript's `null` and `undefined` as types, colored as the values.
        "constant"
    } else if starts(&[
        "variable.other.property",
        "variable.object.property",
        "variable.other.object.property",
        "variable.other.member",
        "support.variable.property",
        "meta.object-literal.key",
        "support.type.property-name",
    ]) {
        // A member, `a.b` or `{ b: 1 }`, and JSON's and CSS's keys.
        "variable.member"
    } else if starts(&["entity.name.type", "entity.name.class", "entity.other.inherited-class", "support.type", "support.class"]) {
        "type"
    } else if scope.starts_with("variable.other.object") {
        // What a member is read from: `a` in `a.b`.
        "variable.object"
    } else if scope.starts_with("variable.other.readwrite.alias") {
        // A name an import brings.
        "variable.import"
    } else if scope.starts_with("variable.language") {
        // `this`, `self`.
        "variable.special"
    } else if scope.starts_with("variable.other.enummember") {
        "constant"
    } else if scope.starts_with("variable.other.constant") {
        // A name `const` declares, where it's declared.
        "variable.constant"
    } else if scope.starts_with("variable") {
        "variable"
    } else if scope.starts_with("constant") {
        "constant"
    } else if scope.starts_with("punctuation") {
        "punctuation"
    } else {
        return None;
    };
    Some(name)
}

/// HERDR: Markdown's scopes, so a Markdown editor shows its structure. A marker
/// (`#`, `**`, a list bullet) takes its construct's name rather than
/// `punctuation`, the way VS Code colors it. Lists and links name only their
/// marker and URL: the list item's own text stays plain.
fn markup_name(scope: &str) -> Option<&'static str> {
    const NAMES: &[(&[&str], &str)] = &[
        (
            &["markup.heading", "punctuation.definition.heading"],
            "heading",
        ),
        (&["markup.bold", "punctuation.definition.bold"], "strong"),
        (
            &["markup.italic", "punctuation.definition.italic"],
            "emphasis",
        ),
        (&["markup.raw", "punctuation.definition.raw"], "code"),
        (
            &["markup.quote", "punctuation.definition.blockquote"],
            "quote",
        ),
        (
            &[
                "markup.list.numbered.bullet",
                "markup.list.unnumbered.bullet",
                "punctuation.definition.list_item",
            ],
            "list",
        ),
        (&["markup.underline.link"], "link"),
    ];
    NAMES
        .iter()
        .find(|(prefixes, _)| prefixes.iter().any(|prefix| scope.starts_with(prefix)))
        .map(|(_, name)| *name)
}

/// HERDR: a Markdown name a mod gave no color takes the color of a code name,
/// so a mod that themes `keyword`, `string` and `comment` themes Markdown too.
fn markup_fallback(root: &str) -> Option<&'static str> {
    Some(match root {
        "heading" | "strong" | "list" => "keyword",
        "code" => "string",
        "quote" => "comment",
        "link" => "function",
        _ => return None,
    })
}

fn brace_fold_ranges(text: &str) -> Vec<FoldRange> {
    let mut starts = Vec::new();
    let mut ranges = Vec::new();

    for (line_number, line) in text.lines().enumerate() {
        let mut chars = line.chars().peekable();
        let mut quoted = false;
        let mut escaped = false;
        while let Some(character) = chars.next() {
            if !quoted && character == '/' && chars.peek() == Some(&'/') {
                break;
            }
            if character == '"' && !escaped {
                quoted = !quoted;
            } else if !quoted && character == '{' {
                starts.push(line_number);
            } else if !quoted && character == '}' {
                if let Some(start_line) = starts.pop() {
                    if start_line < line_number {
                        ranges.push(FoldRange::new(start_line, line_number));
                    }
                }
            }
            escaped = quoted && character == '\\' && !escaped;
            if character != '\\' {
                escaped = false;
            }
        }
    }
    ranges
}

/// HERDR: a mod's style for one semantic name: a color, and italic or bold
/// when the value says so after it (`"#5c6370 italic"`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SyntaxStyle {
    pub color: gpui::Hsla,
    pub italic: bool,
    pub bold: bool,
}

impl From<gpui::Hsla> for SyntaxStyle {
    fn from(color: gpui::Hsla) -> Self {
        Self { color, italic: false, bold: false }
    }
}

impl SyntaxStyle {
    /// A color, then `italic` or `bold` if wanted, in any order after it.
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let mut words = value.split_whitespace();
        let color = words.next().ok_or_else(|| format!("no color in syntax style {value:?}"))?;
        let color = crate::value::Bridged::Str(color.to_owned()).as_color().map_err(|error| error.to_string())?;
        let mut style = Self::from(color);
        for word in words {
            match word {
                "italic" => style.italic = true,
                "bold" => style.bold = true,
                _ => return Err(format!("unknown syntax style {word:?} in {value:?}: italic or bold")),
            }
        }
        Ok(style)
    }
}

/// HERDR: semantic overrides fall back to readable, dark-editor defaults.
#[derive(Default)]
pub(crate) struct SyntaxStyles(pub std::collections::HashMap<String, SyntaxStyle>);

impl HighlightStyleResolver for SyntaxStyles {
    fn style(&self, name: &str) -> Option<HighlightStyle> {
        let root = name.split('.').next()?;
        let fallback = markup_fallback(root);
        let style = self
            .0
            .get(name)
            .or_else(|| self.0.get(root))
            .or_else(|| fallback.and_then(|fallback| self.0.get(fallback)))
            .copied();
        let color = style
            .map(|style| style.color)
            .or_else(|| {
                let rgb = match fallback.unwrap_or(root) {
                    "comment" => 0x7f848e,
                    "string" => 0x98c379,
                    "number" => 0xd19a66,
                    "keyword" => 0xc678dd,
                    "boolean" | "constant" => 0xe5c07b,
                    "function" => 0x61afef,
                    "type" => 0xe5c07b,
                    "operator" => 0x56b6c2,
                    // Unclassified identifiers and punctuation follow the theme foreground.
                    _ => return None,
                };
                Some(gpui::rgb(rgb).into())
            });
        let bold = style.is_some_and(|style| style.bold);
        let italic = style.is_some_and(|style| style.italic);
        let font_weight = (bold || matches!(root, "heading" | "strong")).then_some(gpui::FontWeight::BOLD);
        let font_style = (italic || root == "emphasis").then_some(gpui::FontStyle::Italic);
        (color.is_some() || font_weight.is_some() || font_style.is_some()).then(|| HighlightStyle {
            color,
            font_weight,
            font_style,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_styles_cover_the_requested_range_without_gaps() {
        let runs = resolve_styles(
            &[(2..4, "keyword"), (6..8, "string")],
            &(0..10),
            &SyntaxStyles::default(),
        );
        let ranges: Vec<_> = runs.into_iter().map(|(range, _)| range).collect();
        assert_eq!(ranges, vec![0..2, 2..4, 4..6, 6..8, 8..10]);
    }

    #[test]
    fn semantic_overrides_and_nested_names_resolve() {
        let color = gpui::rgb(0xc678dd).into();
        let styles = SyntaxStyles(HashMap::from([("string".into(), color.into())]));
        assert_eq!(styles.style("string.escape").unwrap().color, Some(color));
        assert!(styles.style("keyword").is_some());
        assert!(find_syntax("rust").is_some());
        assert!(find_syntax("rs").is_some());
        assert!(find_syntax("unknown-language").is_none());
    }

    fn highlight_names<'a>(language: &str, text: &'a str) -> Vec<(&'a str, &'static str)> {
        let mut highlighter = SyntectHighlighter::new(language).unwrap();
        highlighter.reparse(text.to_owned());
        highlighter
            .highlights
            .into_iter()
            .map(|(range, name)| (text[range].trim(), name))
            .filter(|(text, _)| !text.is_empty())
            .collect()
    }

    #[test]
    fn markdown_shows_its_structure() {
        let text =
            "# Title\n\n- item with `code` and **bold** and *it*\n\n> quote\n\n[x](http://x)\n";
        let names = highlight_names("markdown", text);
        assert_eq!(highlight_names("md", text), names);
        for expected in [
            ("#", "heading"),
            ("Title", "heading"),
            ("-", "list"),
            ("`", "code"),
            ("code", "code"),
            ("**", "strong"),
            ("bold", "strong"),
            ("it", "emphasis"),
            ("quote", "quote"),
            ("http://x", "link"),
        ] {
            assert!(names.contains(&expected), "{expected:?} not in {names:?}");
        }
        assert!(!names.iter().any(|(text, _)| text.contains("item with")));
    }

    #[test]
    fn restructuredtext_keeps_its_existing_syntax() {
        let names = highlight_names("rst", "**strong** and *emphasis* and ``literal``.\n");
        assert!(names.contains(&("**", "punctuation")), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|(text, _)| matches!(*text, "strong" | "emphasis" | "literal")),
            "{names:?}"
        );
    }

    /// HERDR: two-face's definitions, for languages syntect's defaults lack.
    #[test]
    fn typescript_and_tsx_have_their_own_syntax() {
        for language in ["ts", "tsx", "typescript", "toml", "svelte", "vue", "dockerfile"] {
            assert!(find_syntax(language).is_some(), "{language}");
        }

        // Types and JSX don't throw the lines after them off.
        let text = "interface Props { label: string }\n\
            export function Button<T>({ label }: Props): JSX.Element {\n  \
            return <div className=\"x\">{label}</div>;\n}\n\
            const count: number = 1;\n";
        let names = highlight_names("tsx", text);
        for expected in [
            ("interface", "keyword"),
            ("Props", "type"),
            ("Button", "function"),
            ("return", "keyword"),
            ("x", "string"),
            ("\"", "string"),
            ("const", "keyword"),
            ("number", "type.builtin"),
            ("1", "number"),
        ] {
            assert!(names.contains(&expected), "{expected:?} not in {names:?}");
        }
    }

    #[test]
    fn markdown_names_follow_code_colors_and_set_weight() {
        let keyword = gpui::rgb(0x112233).into();
        let heading = gpui::rgb(0x445566).into();
        let styles = SyntaxStyles(HashMap::from([("keyword".into(), keyword.into())]));
        let style = styles.style("heading").unwrap();
        assert_eq!(style.color, Some(keyword));
        assert_eq!(style.font_weight, Some(gpui::FontWeight::BOLD));
        assert_eq!(
            styles.style("emphasis").unwrap().font_style,
            Some(gpui::FontStyle::Italic)
        );
        assert!(styles.style("code").unwrap().color.is_some());

        let styles = SyntaxStyles(HashMap::from([
            ("keyword".into(), keyword.into()),
            ("heading".into(), heading.into()),
        ]));
        assert_eq!(styles.style("heading").unwrap().color, Some(heading));
    }

    #[test]
    fn a_style_after_the_color_and_dotted_names_fall_back_to_their_root() {
        let comment = SyntaxStyle::parse("#5c6370 italic").unwrap();
        assert!(comment.italic && !comment.bold);
        assert!(SyntaxStyle::parse("#5c6370 bold italic").unwrap().bold);
        assert!(SyntaxStyle::parse("#5c6370 underline").is_err());
        assert!(SyntaxStyle::parse("").is_err());
        let variable = gpui::rgb(0xabb2bf).into();
        let styles = SyntaxStyles(HashMap::from([("comment".into(), comment), ("variable".into(), variable.into())]));
        assert_eq!(styles.style("comment").unwrap().font_style, Some(gpui::FontStyle::Italic));
        assert_eq!(styles.style("variable.member").unwrap().color, Some(variable));
        assert_eq!(styles.style("variable.member").unwrap().font_style, None);
    }

    #[test]
    fn tsx_names_what_vs_code_colors_apart() {
        let text = "import { Text } from 'x';\ntype P = { label: string; n: number | null };\nconst e = <Button size={a.b} {...rest}><div className=\"x\">{this.c}</div></Button>;\n";
        let names = highlight_names("tsx", text);
        for expected in [
            ("Text", "variable.import"),
            ("label", "variable.member"),
            ("string", "type.builtin"),
            ("null", "constant"),
            ("Button", "type.component"),
            ("div", "tag"),
            ("size", "attribute"),
            ("className", "attribute"),
            ("a", "variable.object"),
            ("b", "variable.member"),
            ("this", "variable.special"),
            ("e", "variable.constant"),
        ] {
            assert!(names.contains(&expected), "{expected:?} not in {names:?}");
        }
    }
}
