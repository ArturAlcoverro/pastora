// HERDR: incremental parsing for the editor's highlighter.
//
// syntect parses a line at a time, from the state the line before left: inside
// a block comment, a string, a JSX tag... Parsing a whole text is that, from the
// first line. So each line keeps the state it starts in, and an edit parses
// again from the first line that changed, from the state kept there, until a
// line that didn't change starts in the state it started in before: from there
// on everything parses as it did. Opening a block comment goes on to where it
// closes, or to the end; typing inside a function parses a line or two. The
// result is the same as parsing the whole text.

use std::ops::Range;

use syntect::{
    parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet},
    util::LinesWithEndings,
};

/// A range of the text and the semantic name it shows as.
pub(crate) type Highlight = (Range<usize>, &'static str);

/// Where the parser stands between two lines.
#[derive(Clone, PartialEq)]
struct State {
    parser: ParseState,
    scopes: ScopeStack,
}

struct Line {
    /// In bytes, with its line ending.
    len: usize,
    /// The state the line starts in.
    start: State,
    /// Ordered and non-overlapping, from the line's start.
    highlights: Vec<Highlight>,
}

/// A text parsed line by line, which parses again only what an edit changes.
pub(crate) struct ParsedLines {
    /// The text last parsed, to find the lines the next one changes.
    text: String,
    lines: Vec<Line>,
    /// The state after the last line.
    end: State,
}

impl ParsedLines {
    pub(crate) fn new(syntax: &SyntaxReference) -> Self {
        Self {
            text: String::new(),
            lines: Vec::new(),
            end: State { parser: ParseState::new(syntax), scopes: ScopeStack::new() },
        }
    }

    /// Parses `text` as it is now. `name` gives a scope's semantic name, if it has one:
    /// a range shows as the innermost scope that has one.
    pub(crate) fn update(
        &mut self,
        text: String,
        syntaxes: &SyntaxSet,
        name: &mut impl FnMut(Scope) -> Option<&'static str>,
    ) {
        let old_text = std::mem::take(&mut self.text);
        let mut old = std::mem::take(&mut self.lines);
        {
            let before: Vec<&str> = LinesWithEndings::from(&old_text).collect();
            let after: Vec<&str> = LinesWithEndings::from(&text).collect();
            let (old_count, new_count) = (before.len(), after.len());
            // The lines the edit left alone, at the start and at the end.
            let most = old_count.min(new_count);
            let same_start = (0..most).take_while(|&i| before[i] == after[i]).count();
            let same_end = (0..most - same_start)
                .take_while(|&i| before[old_count - 1 - i] == after[new_count - 1 - i])
                .count();

            let mut state = old.get(same_start).map_or_else(|| self.end.clone(), |line| line.start.clone());
            let mut lines: Vec<Line> = old.drain(..same_start).collect();
            // `old` now holds the old lines from `same_start` on.
            let mut rest = None;
            for (index, line) in after.iter().enumerate().skip(same_start) {
                // An unchanged line that starts as it did: the rest is as it was.
                if index >= new_count - same_end {
                    let was = old_count - (new_count - index) - same_start;
                    if old[was].start == state {
                        rest = Some(was);
                        break;
                    }
                }
                let (highlights, next) = parse_line(line, state.clone(), syntaxes, name);
                lines.push(Line { len: line.len(), start: state, highlights });
                state = next;
            }
            match rest {
                // The end state is the same too: the same lines, from the same start.
                Some(was) => lines.extend(old.drain(was..)),
                None => self.end = state,
            }
            self.lines = lines;
        }
        self.text = text;
    }

    /// Every highlight, ordered and non-overlapping, from the text's start.
    pub(crate) fn highlights(&self) -> Vec<Highlight> {
        let mut all = Vec::with_capacity(self.lines.iter().map(|line| line.highlights.len()).sum());
        let mut offset = 0;
        for line in &self.lines {
            all.extend(line.highlights.iter().map(|(range, name)| (offset + range.start..offset + range.end, *name)));
            offset += line.len;
        }
        all
    }

    /// The text last parsed.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

/// One line's highlights, from its start, and the state it leaves.
fn parse_line(
    line: &str,
    mut state: State,
    syntaxes: &SyntaxSet,
    name: &mut impl FnMut(Scope) -> Option<&'static str>,
) -> (Vec<Highlight>, State) {
    let mut highlights = Vec::new();
    let mut push = |range: Range<usize>, scopes: &ScopeStack| {
        if range.is_empty() {
            return;
        }
        if let Some(found) = scopes.scopes.iter().rev().find_map(|scope| name(*scope)) {
            highlights.push((range, found));
        }
    };
    // A line the parser can't take keeps no highlights and leaves the state as it was.
    if let Ok(operations) = state.parser.parse_line(line, syntaxes) {
        let mut cursor = 0;
        for (index, operation) in operations {
            push(cursor..index, &state.scopes);
            let _ = state.scopes.apply(&operation);
            cursor = index;
        }
        push(cursor..line.len(), &state.scopes);
    }
    (highlights, state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

    fn name(scope: Scope) -> Option<&'static str> {
        let scope = scope.build_string();
        ["comment", "string", "keyword", "storage", "entity", "constant", "punctuation", "meta"]
            .into_iter()
            .find(|prefix| scope.starts_with(prefix))
    }

    fn syntax(language: &str) -> &'static SyntaxReference {
        SYNTAXES.find_syntax_by_extension(language).unwrap()
    }

    fn parsed_whole(language: &str, text: &str) -> Vec<Highlight> {
        let mut parsed = ParsedLines::new(syntax(language));
        parsed.update(text.to_owned(), &SYNTAXES, &mut name);
        parsed.highlights()
    }

    /// The same text, edited many ways, highlights as if it were parsed whole.
    fn edits_match_a_whole_parse(language: &str, start: &str, pieces: &[&str]) {
        let mut parsed = ParsedLines::new(syntax(language));
        let mut text = start.to_owned();
        parsed.update(text.clone(), &SYNTAXES, &mut name);
        // A fixed sequence of edits from a small generator, so a failure repeats.
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below.max(1) as u64) as usize
        };
        for step in 0..400 {
            let at = |text: &str, n: usize| (0..=n.min(text.len())).rev().find(|&i| text.is_char_boundary(i)).unwrap();
            let start = at(&text, next(text.len() + 1));
            match next(4) {
                // Delete a run, sometimes across lines.
                0 => {
                    let end = at(&text, start + next(40));
                    text.replace_range(start..end.max(start), "");
                }
                // Paste a block of lines.
                1 => text.insert_str(start, &pieces.join("\n")),
                _ => text.insert_str(start, pieces[next(pieces.len())]),
            }
            parsed.update(text.clone(), &SYNTAXES, &mut name);
            assert_eq!(parsed.text(), text);
            assert_eq!(parsed.highlights(), parsed_whole(language, &text), "{language}, step {step}, text:\n{text}");
        }
    }

    #[test]
    fn tsx_edits_match_a_whole_parse() {
        let start = "import { useState } from \"react\";\n\n/** A button. */\nexport function Button<T>({ label }: { label: string }) {\n  const [n, setN] = useState(0);\n  return <div className=\"x\" onClick={() => setN(n + 1)}>{label} {`${n}`}</div>;\n}\n";
        let pieces = ["/*", "*/", "\n", "\"", "'", "`", "${", "<div>", "</div>", "{", "}", "// note\n", "const a: number = 1;\n", "\n\n", "<T,>", "ñ"];
        edits_match_a_whole_parse("tsx", start, &pieces);
    }

    #[test]
    fn rust_edits_match_a_whole_parse() {
        let start = "/// Docs.\nfn main() {\n    let s = r#\"raw \"quoted\" text\"#;\n    /* nested /* block */ comment */\n    println!(\"{s}\");\n}\n";
        let pieces = ["/*", "*/", "\n", "\"", "r#\"", "\"#", "{", "}", "// x\n", "let x = 1;\n", "'a'"];
        edits_match_a_whole_parse("rs", start, &pieces);
    }

    #[test]
    fn markdown_edits_match_a_whole_parse() {
        let start = "# Title\n\nSome *text* and `code`.\n\n```ts\nconst a = 1;\n```\n\n- item\n";
        let pieces = ["```", "```js\n", "\n", "`", "*", "# ", "- ", "> ", "<!--", "-->"];
        edits_match_a_whole_parse("md", start, &pieces);
    }

    #[test]
    fn opening_a_block_comment_reaches_the_lines_below_and_closing_it_restores_them() {
        let text = "const a = 1;\nconst b = 2;\nconst c = 3;\n";
        let mut parsed = ParsedLines::new(syntax("ts"));
        parsed.update(text.to_owned(), &SYNTAXES, &mut name);
        let opened = text.replacen("const a", "/* const a", 1);
        parsed.update(opened.clone(), &SYNTAXES, &mut name);
        let last = opened.rfind("const c").unwrap();
        assert!(parsed.highlights().iter().any(|(range, name)| range.contains(&last) && *name == "comment"));
        parsed.update(text.to_owned(), &SYNTAXES, &mut name);
        assert_eq!(parsed.highlights(), parsed_whole("ts", text));
    }
}
