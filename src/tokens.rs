//! A light tokenizer, so a pattern can match code that is split over lines or that names a path in another way.
//!
//! It is not a parser. It knows Rust's comments, strings and character literals, which is enough to tell them apart
//! from code. Everything else is a word (letters, digits, `_`) or one character of punctuation.

use std::borrow::Cow;

use anyhow::bail;

/// A file's tokens as one line of text: comments dropped, one space between two words and no other whitespace, and
/// `.` and `x/..` folded out of the paths in strings. `include_str!(\n    "./../x",\n)` reads `include_str!("../x",)`.
pub(crate) struct Tokens<'a> {
    pub(crate) text: String,
    /// Where each token starts in `text`, and the line it is on in the file. In order.
    starts: Vec<(usize, usize)>,
    /// Each line of each comment, and the line it is on in the file. In order.
    comments: Vec<(usize, &'a str)>,
}

impl<'a> Tokens<'a> {
    /// Reads Rust source. A string or comment that doesn't end is an error: the rest of the file would be misread.
    pub(crate) fn rust(src: &'a str) -> anyhow::Result<Self> {
        // A byte-order mark is no token, as rustc has it.
        let src = src.strip_prefix('\u{feff}').unwrap_or(src);
        let b = src.as_bytes();
        let mut out = Self { text: String::new(), starts: Vec::new(), comments: Vec::new() };
        let (mut i, mut line, mut gap) = (0, 1, false);
        while let Some(&c) = b.get(i) {
            let rest = &src[i..];
            if c.is_ascii_whitespace() {
                line += usize::from(c == b'\n');
                (i, gap) = (i + 1, true);
                continue;
            }
            if let Some(ch) = rest.chars().next().filter(|ch| is_space(*ch)) {
                (i, gap) = (i + ch.len_utf8(), true);
                continue;
            }
            if rest.starts_with("//") {
                let end = rest.find('\n').unwrap_or(rest.len());
                out.comment(&rest[..end], line);
                (i, gap) = (i + end, true);
                continue;
            }
            if rest.starts_with("/*") {
                let end = block_comment(rest).ok_or_else(|| anyhow::anyhow!("a comment at line {line} doesn't end"))?;
                out.comment(&rest[..end], line);
                line += newlines(&rest[..end]);
                (i, gap) = (i + end, true);
                continue;
            }
            let (len, token): (usize, Cow<'_, str>) = if rest.starts_with(is_word_char) {
                let word = rest.find(|ch: char| !is_word_char(ch)).unwrap_or(rest.len());
                raw_string(rest, word, line)?.unwrap_or((word, Cow::Borrowed(&rest[..word])))
            } else if c == b'"' {
                let Some(end) = string_end(rest) else { bail!("a string at line {line} doesn't end") };
                (end + 1, Cow::Owned(format!("\"{}\"", path(&rest[1..end]))))
            } else if c == b'\'' {
                let len = char_literal(rest).unwrap_or(1);
                (len, Cow::Borrowed(&rest[..len]))
            } else {
                let len = rest.chars().next().map_or(1, char::len_utf8);
                (len, Cow::Borrowed(&rest[..len]))
            };
            let after_word = out.text.chars().next_back().is_some_and(is_word_char);
            if gap && after_word && token.starts_with(is_word_char) {
                out.text.push(' ');
            }
            out.starts.push((out.text.len(), line));
            out.text.push_str(&token);
            line += newlines(&rest[..len]);
            (i, gap) = (i + len, false);
        }
        Ok(out)
    }

    /// The line of the file that the token at `at` in `text` starts on, or the one before it if `at` is inside one.
    pub(crate) fn line(&self, at: usize) -> usize {
        let after = self.starts.partition_point(|&(start, _)| start <= at);
        after.checked_sub(1).and_then(|i| self.starts.get(i)).map_or(1, |&(_, line)| line)
    }

    /// The comments on a line of the file, or the parts of them that are there.
    pub(crate) fn comments_on(&self, line: usize) -> impl Iterator<Item = &'a str> {
        let from = self.comments.partition_point(|&(at, _)| at < line);
        self.comments[from..].iter().take_while(move |&&(at, _)| at == line).map(|&(_, text)| text)
    }

    /// Every line of every comment, in order.
    pub(crate) fn comments(&self) -> impl Iterator<Item = &'a str> {
        self.comments.iter().map(|&(_, text)| text)
    }

    fn comment(&mut self, text: &'a str, line: usize) {
        self.comments.extend((line..).zip(text.split('\n').map(|part| part.strip_suffix('\r').unwrap_or(part))));
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn newlines(s: &str) -> usize {
    s.bytes().filter(|&c| c == b'\n').count()
}

/// The length of the comment at the start of `s`. Rust's block comments nest.
fn block_comment(s: &str) -> Option<usize> {
    let (b, mut i, mut depth) = (s.as_bytes(), 0, 0_usize);
    while i < b.len() {
        match (b[i], b.get(i + 1)) {
            (b'/', Some(b'*')) => (i, depth) = (i + 2, depth + 1),
            (b'*', Some(b'/')) => {
                (i, depth) = (i + 2, depth - 1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Where the string that opens at the start of `s` closes.
fn string_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 1;
    while let Some(&c) = b.get(i) {
        match c {
            b'"' => return Some(i),
            // `"` and `\` are ASCII, so skipping one byte never lands in the middle of a character that matters.
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    None
}

/// The length of a character literal at the start of `s`; none if it is a lifetime or a lone quote.
fn char_literal(s: &str) -> Option<usize> {
    let mut chars = s.char_indices().skip(1);
    match chars.next()? {
        // The escaped character is at 2, so the closing quote comes after it: `'\''` is one literal.
        (_, '\\') => s.get(3..)?.find('\'').filter(|&n| n < 10).map(|n| n + 4),
        (_, '\'') => None,
        _ => chars.next().filter(|&(_, c)| c == '\'').map(|(at, _)| at + 1),
    }
}

/// A raw string `r#"…"#` (or `br`, `cr`) whose prefix is the word of length `word` at the start of `s`, on `line`:
/// none if it isn't one, an error if it doesn't end.
fn raw_string(s: &str, word: usize, line: usize) -> anyhow::Result<Option<(usize, Cow<'_, str>)>> {
    if !matches!(&s[..word], "r" | "br" | "cr") {
        return Ok(None);
    }
    let hashes = s[word..].bytes().take_while(|&c| c == b'#').count();
    let open = word + hashes;
    if s.as_bytes().get(open) != Some(&b'"') {
        return Ok(None);
    }
    let close = format!("\"{}", "#".repeat(hashes));
    let Some(end) = s[open + 1..].find(&close) else { bail!("a string at line {line} doesn't end") };
    let content = &s[open + 1..open + 1 + end];
    let fence = &s[word..open];
    let token = format!("{}{fence}\"{}{close}", &s[..word], path(content));
    Ok(Some((open + 1 + end + close.len(), Cow::Owned(token))))
}

/// The whitespace rustc skips beyond ASCII: NEL, the left and right marks and the line and paragraph separators.
fn is_space(ch: char) -> bool {
    matches!(ch, '\u{b}' | '\u{85}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}')
}

/// A path with `.` and `x/..` folded out, by its text alone: `./../../x` is `../../x`, `a/b/../c` is `a/c`. Text
/// without `/` is left alone.
fn path(s: &str) -> Cow<'_, str> {
    if !s.contains('/') {
        return Cow::Borrowed(s);
    }
    let mut out: Vec<&str> = Vec::new();
    for part in s.split('/') {
        match part {
            "." => {}
            ".." if out.last().is_some_and(|last| !matches!(*last, ".." | "")) => {
                out.pop();
            }
            _ => out.push(part),
        }
    }
    match out.as_slice() {
        [""] if s.starts_with('/') => Cow::Borrowed("/"),
        [] | [""] if !s.starts_with('/') => Cow::Borrowed("."),
        _ => Cow::Owned(out.join("/")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(src: &str) -> String {
        Tokens::rust(src).unwrap().text
    }

    #[test]
    fn a_path_that_folds_to_the_root_stays_the_root_and_odd_spaces_are_spaces() {
        assert_eq!(text("f(\"/x/..\")"), "f(\"/\")");
        assert_eq!(text("f(\"/.\")"), "f(\"/\")");
        assert_eq!(text("include_str!\u{2028}(\"x\")"), "include_str!(\"x\")");
    }

    #[test]
    fn whitespace_and_comments_go_and_words_stay_apart() {
        assert_eq!(text("include_str!(\n    \"x\",\n)"), "include_str!(\"x\",)");
        assert_eq!(text("pub   unsafe\n  fn f() {}"), "pub unsafe fn f(){}");
        assert_eq!(text("a // \"\nb /* /* \" */ */ c"), "a b c");
        assert_eq!(text("let s = \"a // b /* c\";"), "let s=\"a // b /* c\";");
        assert_eq!(text("x = r#\"say \"hi\"\"#;"), "x=r#\"say \"hi\"\"#;");
        assert_eq!(text("f(b\"x\", '\"', '\\'', 'a, 'é')"), "f(b\"x\",'\"','\\'','a,'é')");
    }

    #[test]
    fn paths_in_strings_are_folded() {
        for (from, to) in [
            ("./../../x", "../../x"),
            ("a/b/../c", "a/c"),
            ("../src/../../x", "../../x"),
            ("../../x", "../../x"),
            ("/./x", "/x"),
            ("x/..", "."),
            ("./", "."),
            ("a//../b", "a//../b"),
            ("no slash", "no slash"),
            ("https://example.com/./a", "https://example.com/a"),
        ] {
            assert_eq!(path(from), to, "{from}");
            assert_eq!(text(&format!("\"{from}\"")), format!("\"{to}\""), "{from}");
        }
        assert_eq!(text("r#\"./x\"#"), "r#\"x\"#");
    }

    #[test]
    fn a_match_is_on_the_line_its_first_token_is() {
        let t = Tokens::rust("a\n\n  include_str!(\n\"x\")\nb").unwrap();
        let at = |s: &str| t.line(t.text.find(s).unwrap());
        assert_eq!((at("a"), at("include"), at("\"x\""), at("b")), (1, 3, 4, 5));
        let t = Tokens::rust("x = \"one\ntwo\"; y").unwrap();
        assert_eq!(t.line(t.text.find('y').unwrap()), 2, "a string's lines count");
        assert_eq!(Tokens::rust("").unwrap().line(0), 1);
    }

    #[test]
    fn a_comment_is_found_on_each_line_it_is_on() {
        let t = Tokens::rust("a // one\r\n/* two /* in */\n three */ b /* four */\n\"// no\"").unwrap();
        let on = |line| t.comments_on(line).collect::<Vec<_>>();
        assert_eq!(on(1), ["// one"]);
        assert_eq!(on(2), ["/* two /* in */"]);
        assert_eq!(on(3), [" three */", "/* four */"]);
        assert!(on(0).is_empty() && on(4).is_empty(), "a string is no comment");
    }

    #[test]
    fn what_does_not_end_is_an_error() {
        for bad in ["\"abc", "/* /* */", "r#\"abc\"", "x = \"\\\""] {
            assert!(Tokens::rust(bad).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod props {
    use super::*;

    /// A small deterministic generator, so a failure reproduces from its case number.
    struct Gen(u64);

    impl Gen {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % u64::try_from(n).expect("small")).expect("small")
        }
    }

    /// Tokens and what each reads as.
    const TOKENS: &[(&str, &str)] = &[
        ("a", "a"),
        ("b1", "b1"),
        ("_", "_"),
        ("(", "("),
        (")", ")"),
        ("!", "!"),
        (";", ";"),
        ("\"x y\"", "\"x y\""),
        ("\"./a/../b\"", "\"b\""),
        ("\"//\"", "\"//\""),
        ("'c'", "'c'"),
        ("'\\n'", "'\\n'"),
        ("r#\"q\"\"#", "r#\"q\"\"#"),
    ];

    /// What may separate two tokens. The empty one only where it can't join them into one token.
    const GAPS: &[&str] = &["", " ", "\n", "\t\n  ", "/* c\n */", "// \"c\n"];

    #[test]
    fn spacing_and_comments_never_change_the_tokens() {
        for case in 0..3000_u64 {
            let mut g = Gen(case.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let (mut src, mut want, mut lines) = (String::new(), String::new(), Vec::new());
            for _ in 0..g.below(9) {
                let (token, reads) = TOKENS[g.below(TOKENS.len())];
                let mut gap = GAPS[g.below(GAPS.len())];
                let joins = src.ends_with(is_word_char) && token.starts_with(is_word_char);
                if gap.is_empty() && joins {
                    gap = " ";
                }
                if src.is_empty() {
                    gap = "";
                }
                src.push_str(gap);
                if !gap.is_empty() && joins {
                    want.push(' ');
                }
                lines.push((want.len(), 1 + newlines(&src)));
                src.push_str(token);
                want.push_str(reads);
            }
            let got = Tokens::rust(&src).unwrap_or_else(|e| panic!("case {case}: {src:?}: {e}"));
            assert_eq!(got.text, want, "case {case}: {src:?}");
            for (at, line) in lines {
                assert_eq!(got.line(at), line, "case {case}: {src:?} at {at}");
            }
        }
    }

    #[test]
    fn any_text_lexes_or_is_an_error_without_panicking() {
        const ALPHABET: &[char] = &['a', 'r', '#', '"', '\'', '\\', '/', '*', '.', '\n', ' ', 'é'];
        let mut src = String::new();
        for n in 0..ALPHABET.len().pow(5) {
            src.clear();
            let mut k = n;
            for _ in 0..5 {
                src.push(ALPHABET[k % ALPHABET.len()]);
                k /= ALPHABET.len();
            }
            if let Ok(t) = Tokens::rust(&src) {
                assert!(t.starts.windows(2).all(|w| w[0] <= w[1]), "{src:?}");
                assert!(t.starts.iter().all(|&(at, line)| at < t.text.len() && line <= 1 + newlines(&src)), "{src:?}");
            }
        }
    }
}
