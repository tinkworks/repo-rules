//! The lines inside a Markdown file's fenced code blocks, for a `forbid` with `code`.

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

use crate::links::{Lines, options};

/// What the fenced code blocks of a file hold, in some languages.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Blocks {
    /// Whether there is such a block, an empty one too.
    pub(crate) any: bool,
    /// Each line inside them and its number in the file, in order. It is the code as rendered: without the `>` or the
    /// indentation of a quote or a list that the block is in.
    pub(crate) lines: Vec<(usize, String)>,
}

/// Reads the fenced code blocks of the Markdown `text` whose language is one of `languages`, or all with `*`.
pub(crate) fn fenced(text: &str, languages: &[String]) -> Blocks {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let at = Lines::of(text);
    let mut found = Blocks::default();
    let mut inside = false;
    for (event, range) in Parser::new_ext(text, options(false)).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                inside = languages.iter().any(|l| l == "*" || l.eq_ignore_ascii_case(language(&info)));
                found.any |= inside;
            }
            Event::End(TagEnd::CodeBlock) => inside = false,
            // A line may come in pieces, and a piece may hold several lines.
            Event::Text(piece) if inside => {
                for (n, part) in (at.at(range.start)..).zip(piece.split_inclusive('\n')) {
                    let part = part.trim_end_matches(['\r', '\n']);
                    match found.lines.last_mut() {
                        Some((last, line)) if *last == n => line.push_str(part),
                        _ => found.lines.push((n, part.to_owned())),
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// The first word of a fence's info string: `rust` of `rust,ignore` and of `rust title="x"`.
fn language(info: &str) -> &str {
    info.trim_start().split(|c: char| c.is_whitespace() || c == ',').next().unwrap_or_default()
}

/// Whether a block's language can be `name`, or it is `*`.
pub(crate) fn is_language(name: &str) -> bool {
    !name.is_empty() && language(name) == name
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines in the blocks of `languages`.
    fn lines(text: &str, languages: &[&str]) -> Vec<(usize, String)> {
        fenced(text, &languages.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>()).lines
    }

    fn want(lines: &[(usize, &str)]) -> Vec<(usize, String)> {
        lines.iter().map(|(n, line)| (*n, (*line).to_owned())).collect()
    }

    #[test]
    fn the_first_word_of_the_info_string_is_the_language() {
        for info in ["sh", "SH", " sh", "sh title=\"x\"", "sh,ignore", "sh\ttitle"] {
            assert_eq!(lines(&format!("```{info}\na\n```\n"), &["bash", "sh"]), want(&[(2, "a")]), "{info:?}");
        }
        for info in ["", "shell", "text sh", "{.sh}"] {
            assert_eq!(lines(&format!("```{info}\na\n```\n"), &["bash", "sh"]), [], "{info:?}");
            assert_eq!(lines(&format!("```{info}\na\n```\n"), &["*"]), want(&[(2, "a")]), "{info:?}");
        }
        assert_eq!(lines("x\n\n    indented\n\n`inline`\n", &["*"]), [], "not fenced");
    }

    #[test]
    fn a_fence_ends_where_commonmark_says() {
        let longer = "````sh\na\n```\nb\n````\nc\n";
        assert_eq!(lines(longer, &["sh"]), want(&[(2, "a"), (3, "```"), (4, "b")]));
        assert_eq!(lines("~~~sh\na\n```\nb\n~~~\nc\n", &["sh"]), want(&[(2, "a"), (3, "```"), (4, "b")]));
        assert_eq!(lines("````md\n```sh\na\n```\n````\n", &["sh"]), [], "a block shown in another");
        assert_eq!(lines("```sh\na\n\nb", &["sh"]), want(&[(2, "a"), (3, ""), (4, "b")]), "never closed");
        assert_eq!(lines("<!--\n```sh\na\n```\n-->\n", &["sh"]), [], "a comment");
    }

    #[test]
    fn a_line_keeps_its_number_and_loses_what_its_block_is_in() {
        let nested = "- x\n\n  ```sh\n  a\n\n    b\n  ```\n\n> ```sh\n> c\n>\n> d\n> ```\n\n1. - ```sh\n     e\n     ```\n";
        assert_eq!(lines(nested, &["sh"]), want(&[(4, "a"), (5, ""), (6, "  b"), (10, "c"), (11, ""), (12, "d"), (16, "e")]));
        assert_eq!(lines("- ```sh\n\ta\n\t\tb\n  ```\n", &["sh"]), want(&[(2, "  a"), (3, "  \tb")]), "tabs");
        assert_eq!(lines("\u{feff}```sh\r\na\r\n\r\nb\r\n```\r\n", &["sh"]), want(&[(2, "a"), (3, ""), (4, "b")]), "CRLF and a mark");
        assert_eq!(lines("```sh\na &amp; \\b\n```\n", &["sh"]), want(&[(2, "a &amp; \\b")]), "as written");
    }

    #[test]
    fn an_empty_block_is_still_one() {
        let sh = ["sh".to_owned()];
        assert_eq!(fenced("```sh\n```\n", &sh), Blocks { any: true, lines: Vec::new() });
        assert!(!fenced("```rust\na\n```\n", &sh).any);
    }
}
