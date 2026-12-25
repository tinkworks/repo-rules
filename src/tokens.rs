//! A light tokenizer, so a pattern can match code that is split over lines or that names a path in another way.
//!
//! It is not a parser. It knows Rust's comments, strings and character literals, which is enough to tell them apart
//! from code. Everything else is a word (letters, digits, `_`) or one character of punctuation.

use std::borrow::Cow;
use std::ops::Range;

use anyhow::bail;

/// A file's tokens as one line of text: comments dropped, one space between two words and no other whitespace, and
/// `.` and `x/..` folded out of the paths in strings. `include_str!(\n    "./../x",\n)` reads `include_str!("../x",)`.
pub(crate) struct Tokens<'a> {
    pub(crate) text: String,
    /// Where each token starts in `text`, and the line it is on in the file. In order.
    starts: Vec<(usize, usize)>,
    /// Where each token is in the file, less its byte-order mark. In order, as `starts` is.
    spans: Vec<Range<usize>>,
    /// Where each comment is, likewise.
    comment_spans: Vec<Range<usize>>,
    /// Each line of each comment, and the line it is on in the file. In order.
    comments: Vec<(usize, &'a str)>,
}

impl<'a> Tokens<'a> {
    /// Reads Rust source. A string or comment that doesn't end is an error: the rest of the file would be misread.
    pub(crate) fn rust(src: &'a str) -> anyhow::Result<Self> {
        // A byte-order mark is no token, as rustc has it.
        let src = src.strip_prefix('\u{feff}').unwrap_or(src);
        let b = src.as_bytes();
        let mut out = Self { text: String::new(), starts: Vec::new(), spans: Vec::new(), comment_spans: Vec::new(), comments: Vec::new() };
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
                out.comment_spans.push(i..i + end);
                out.comment(&rest[..end], line);
                (i, gap) = (i + end, true);
                continue;
            }
            if rest.starts_with("/*") {
                let end = block_comment(rest).ok_or_else(|| anyhow::anyhow!("a comment at line {line} doesn't end"))?;
                out.comment_spans.push(i..i + end);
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
            out.spans.push(i..i + len);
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

/// Rust source with its comments, the items under `#[cfg(test)]` or both read as spaces. Every line stays where it was, and
/// ends where what is left of it ends: a line that was only a comment is empty.
pub(crate) fn without(src: &str, comments: bool, tests: bool) -> anyhow::Result<String> {
    let body = src.strip_prefix('\u{feff}').unwrap_or(src);
    // `src`, not `body`: this strips the mark itself, and a second one is text.
    let tokens = Tokens::rust(src)?;
    let mut gone = if tests { test_items(body, &tokens.spans) } else { Vec::new() };
    if comments {
        gone.extend(tokens.comment_spans);
        gone.sort_unstable_by_key(|r| r.start);
    }
    let mut out = src[..src.len() - body.len()].to_owned();
    let mut at = 0;
    for r in gone {
        // A comment in a test item is gone with it.
        if r.start < at {
            continue;
        }
        out.push_str(&body[at..r.start]);
        for c in body[r.clone()].chars() {
            if c == '\n' {
                trim_line(&mut out);
            }
            out.push(if c == '\n' { c } else { ' ' });
        }
        at = r.end;
        if matches!(body[at..].trim_start_matches('\r').chars().next(), None | Some('\n')) {
            trim_line(&mut out);
        }
    }
    out.push_str(&body[at..]);
    Ok(out)
}

fn trim_line(out: &mut String) {
    out.truncate(out.trim_end_matches([' ', '\t']).len());
}

/// Where the outermost items under `#[cfg(test)]` are, each from its first attribute to its closing brace or `;`. In order.
fn test_items(src: &str, spans: &[Range<usize>]) -> Vec<Range<usize>> {
    let tokens: Vec<&str> = spans.iter().map(|s| &src[s.clone()]).collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < tokens.len() {
        let (mut item, mut test) = (i, false);
        while let Some(len) = attribute(&tokens[item..]) {
            test |= tokens[item..item + len] == ["#", "[", "cfg", "(", "test", ")", "]"];
            item += len;
        }
        if let Some(len) = test.then_some(item).and_then(|item| item_len(&tokens[item..])) {
            let end = item + len;
            out.push(spans[i].start..spans[end - 1].end);
            i = end;
        } else {
            i = item.max(i + 1);
        }
    }
    out
}

/// How many tokens the outer attribute at the start of `tokens` has.
fn attribute(tokens: &[&str]) -> Option<usize> {
    if !tokens.starts_with(&["#", "["]) {
        return None;
    }
    let mut depth = 0_usize;
    for (i, token) in tokens.iter().enumerate() {
        match *token {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// How many tokens the item at the start of `tokens` has. None if it isn't an item (a field, a statement) or has no end:
/// then it is not known what to leave out, so nothing is.
fn item_len(tokens: &[&str]) -> Option<usize> {
    let mut first = 0;
    if tokens.first() == Some(&"pub") {
        first = 1;
        if tokens.get(1) == Some(&"(") {
            first = tokens.iter().position(|t| *t == ")")? + 1;
        }
    }
    // Whether a brace ends the item. In a value, a type or a `use` it doesn't: only `;` does.
    let braced = match *tokens.get(first)? {
        "mod" | "fn" | "async" | "unsafe" | "extern" | "impl" | "struct" | "enum" | "trait" | "macro_rules" => true,
        "const" => matches!(*tokens.get(first + 1)?, "fn" | "async" | "unsafe" | "extern" | "{"),
        "static" | "type" | "use" => false,
        _ => return None,
    };
    // How many `(`, `[` or `{` are open, and how many `<` outside them.
    let (mut depth, mut angles) = (0_usize, 0_usize);
    for (i, token) in tokens.iter().enumerate().skip(first) {
        match *token {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth = depth.checked_sub(1)?;
                // The braces in `Buf<{ N }>` are a value too.
                let value = angles > 0 && matches!(tokens.get(i + 1), Some(&(">" | ",")));
                if depth == 0 && braced && *token == "}" && !value {
                    return Some(i + 1);
                }
            }
            ";" if depth == 0 => return Some(i + 1),
            "<" if depth == 0 => angles += 1,
            // Not the arrow in `-> T`. One that closes no `<` here ends the generics this is a parameter of: not an item.
            ">" if depth == 0 && tokens[i - 1] != "-" => angles = angles.checked_sub(1)?,
            _ => {}
        }
    }
    None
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
    fn a_comment_left_out_keeps_the_lines_and_what_is_around_it() {
        let gone = |src| without(src, true, false).unwrap();
        assert_eq!(gone("a; // one\r\n  // two\nb"), "a;\n\nb");
        assert_eq!(gone("a/* é */b /* x\n y */ c\n/** d */"), "a       b\n      c\n");
        assert_eq!(gone("\u{feff}// a\n\"// b\"  \n'\"' // c"), "\u{feff}\n\"// b\"  \n'\"'");
        assert_eq!(gone("\u{feff}\u{feff}é // é\nb"), "\u{feff}\u{feff}é\nb", "only the first mark is one");
        assert!(without("/* a", true, false).is_err());
    }

    #[test]
    fn a_test_item_is_left_out_up_to_its_end() {
        // What is left out is between `<<` and `>>`.
        for marked in [
            "a(); <<#[cfg(test)] mod tests { fn f() { \"}\"; '}'; /* } */ } }>> b();",
            "<<#[cfg(test)]\n#[inline]\npub(crate) fn f(a: [u8; 2]) -> u8 { a[0] }>>\nfn g() {}",
            "<<#[expect(x, reason = \"]\")] #[cfg(test)] fn f() {}>> fn g() {}",
            "<<#[cfg(test)] mod tests;>> mod b;",
            "<<#[cfg(test)] use a::{b, c};>> use d;",
            "<<#[cfg(test)] const A: B = B { c: 1 }.d();>> e();",
            "<<#[cfg(test)] pub const unsafe fn f() {}>> g();",
            "<<#[cfg(test)] impl A<{ N }, { M }> for B { fn f() {} }>> g();",
            "<<#[cfg(test)] fn f<T: Fn() -> B<{ N }>>() -> A<{ N }> {}>> g();",
            "[<<#[cfg(test)] unsafe { a() }>>, unsafe { b() }]",
            "<<#[ cfg ( test ) ] // why\nstruct A(u8);>> g();",
            "mod a { <<#[cfg(test)] fn f() {}>> fn g() {} } <<#[cfg(test)] macro_rules! m { () => {} }>> h();",
            // Not read as `#[cfg(test)]`, not an item, or without an end.
            "#[cfg(any(test, a))] fn f() {}",
            "#[cfg(not(test))] fn f() {}",
            "#![cfg(test)] fn f() {}",
            "\"#[cfg(test)]\"; fn f() {}",
            "// #[cfg(test)]\nfn f() {}",
            "struct A { #[cfg(test)] a: B, b: C } fn f() {}",
            "fn f<#[cfg(test)] const N: usize>() { a.unwrap(); } use b;",
            "#[cfg(test)] fn f() {",
            "m! { #[cfg(test)] fn f } fn g() {}",
            "#[cfg(test)]",
            "#[cfg(test)] pub",
            "#[cfg(test)] pub(crate",
            "#[cfg(test",
        ] {
            let src = marked.replace("<<", "").replace(">>", "");
            let (mut want, mut rest) = (Vec::new(), marked);
            let mut at = 0;
            while let Some((before, (item, after))) = rest.split_once("<<").and_then(|(b, r)| Some((b, r.split_once(">>")?))) {
                want.push(at + before.len()..at + before.len() + item.len());
                (at, rest) = (at + before.len() + item.len(), after);
            }
            assert_eq!(test_items(&src, &Tokens::rust(&src).unwrap().spans), want, "{marked}");
        }
        assert_eq!(without("a\n#[cfg(test)]\nfn f() {\n} // b\nc", false, true).unwrap(), "a\n\n\n  // b\nc");
        assert_eq!(without("a\n#[cfg(test)]\nfn f() { // b\n}\nc // d", true, true).unwrap(), "a\n\n\n\nc");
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
            let bare = without(&src, true, true).unwrap();
            assert_eq!(newlines(&bare), newlines(&src), "case {case}: {src:?}");
            let bare = Tokens::rust(&bare).unwrap();
            assert_eq!((bare.text, bare.starts), (got.text.clone(), got.starts.clone()), "case {case}: {src:?}");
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
