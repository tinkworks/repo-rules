//! Reads the TOML of the repository being checked: the rules file and a manifest.
//!
//! Text that is longer than the limit, or nests deeper (brackets and the dots of keys together), is an error and is not parsed.

use anyhow::ensure;
use serde::de::DeserializeOwned;

/// What is parsed. Tests use small ones.
#[derive(Clone, Copy)]
struct Limits {
    bytes: usize,
    /// Brackets and dots of keys that one value is in, and likewise the parts of one table's name.
    levels: usize,
}

const USUAL: Limits = Limits {
    // Many times the longest rules file or manifest that people write: those have tens of kilobytes.
    bytes: 1024 * 1024,
    // A rules file nests four levels, and a manifest about as many.
    levels: 32,
};

/// The TOML `text` as a `T`.
pub(crate) fn parse<T: DeserializeOwned>(text: &str) -> anyhow::Result<T> {
    fits(text, USUAL)?;
    Ok(toml::from_str(text)?)
}

fn fits(text: &str, Limits { bytes, levels }: Limits) -> anyhow::Result<()> {
    ensure!(text.len() <= bytes, "it has {} bytes, more than the {bytes} that are read", text.len());
    if let Some(at) = nests_deeper(text, levels) {
        let line = text[..at].matches('\n').count() + 1;
        anyhow::bail!("line {line} nests more than {levels} levels deep");
    }
    Ok(())
}

/// Where the text first nests deeper than `most`. The text is split as the parser does it, also where it is no TOML: a quote
/// inside a bare word opens no string there, and a string on one line ends with the line. Where that can't tell, such as after a
/// bracket that closes another kind, it counts too much, never too little.
fn nests_deeper(text: &str, most: usize) -> Option<usize> {
    let b = text.as_bytes();
    // Each open bracket, with the dots of the key it is the value of.
    let mut open: Vec<(u8, usize)> = Vec::new();
    // The dots of the key being read, and the levels above it.
    let (mut dots, mut above) = (0, 0);
    let mut at = if text.starts_with('\u{feff}') { '\u{feff}'.len_utf8() } else { 0 };
    while let Some(&c) = b.get(at) {
        let rest = &b[at..];
        at += match c {
            b'.' => {
                dots += 1;
                1
            }
            b'[' | b'{' => {
                open.push((c, dots));
                above += dots + 1;
                dots = 0;
                1
            }
            b']' | b'}' => {
                let opens = if c == b']' { b'[' } else { b'{' };
                if let Some((_, before)) = open.pop_if(|(kind, _)| *kind == opens) {
                    above -= before + 1;
                    dots = before;
                }
                1
            }
            b',' | b'\n' => {
                // Inside brackets a line may end anywhere, and only a comma ends an item.
                if (c == b',') != open.is_empty() {
                    dots = 0;
                }
                1
            }
            b'=' | b' ' | b'\t' | b'\r' => 1,
            b'#' => until(rest, |c| matches!(c, b'\r' | b'\n')),
            b'"' | b'\'' => string(rest),
            _ => until(rest, |c| b".=,[]{} \t#\r\n".contains(&c)),
        };
        if above + dots > most {
            return Some(at - 1);
        }
    }
    None
}

/// How many bytes come before one that `ends` it, or all of them.
fn until(b: &[u8], ends: impl Fn(u8) -> bool) -> usize {
    b.iter().position(|c| ends(*c)).unwrap_or(b.len())
}

/// The length of the string at the start of `b`, which is a quote.
fn string(b: &[u8]) -> usize {
    let quote = b[0];
    let long = b.starts_with(&[quote; 3]);
    let mut at = if long { 3 } else { 1 };
    while let Some(&c) = b.get(at) {
        if c == b'\\' && quote == b'"' {
            at += if matches!(b.get(at + 1), Some(b'\\' | b'"')) { 2 } else { 1 };
        } else if long && b[at..].starts_with(&[quote; 3]) {
            // Up to two more quotes are the string's own.
            return at + 3 + b[at + 3..].iter().take(2).take_while(|c| **c == quote).count();
        } else if !long && c == quote {
            return at + 1;
        } else if !long && c == b'\n' {
            return at;
        } else {
            at += 1;
        }
    }
    b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The least limit that lets the text through.
    fn levels(text: &str) -> usize {
        (0..=text.len()).find(|most| nests_deeper(text, *most).is_none()).expect("no byte is more than a level")
    }

    #[test]
    fn brackets_and_dots_count_together() {
        for (text, want) in [
            ("a = 1", 0),
            ("a.b.c = 1", 2),
            ("[a.b.c]\nd.e = [1]", 3),
            ("a = [[1], [2, [3]]]", 3),
            ("a.b = { c.d = [{ e.f = 1 }] }", 6),
            ("a = [1.5, 2.5, 3.5]", 2),
            ("a = [\n1.5,\n2.5,\n]\nb.c = 1", 2),
            ("a.b = 1\nc.d = 1", 1),
            ("a = { b.c = 1, d.e = 1 }", 2),
        ] {
            assert_eq!(levels(text), want, "{text}");
        }
    }

    #[test]
    fn what_is_in_a_string_or_a_comment_does_not_count() {
        for text in [
            "a = '[[[...'",
            r#"a = "[[\"[[\\" # [[["#,
            "a = '''\n[['[[''\n[[''''' # [[",
            "a = \"\"\"\n[[\\\"\"\"[[\"\"\"\"\"",
            "\u{feff}'[[' = 1 # [[\r\n'[' = 1",
        ] {
            assert_eq!(levels(text), 0, "{text}");
            assert!(toml::from_str::<toml::Table>(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn brackets_count_in_text_that_is_no_toml_too() {
        // In each, the parser takes the brackets at the end for brackets.
        for text in ["a\" = [[[", "a = x'[[[", "a = '\n[[[", "a = \"\\\n[[[", "# \r[[[", "a = [}[}[", "a = {]{]{"] {
            assert_eq!(levels(text), 3, "{text:?}");
        }
    }

    #[test]
    fn long_or_deep_text_is_an_error_just_past_the_limit() {
        let small = Limits { bytes: 9, levels: 2 };
        assert!(fits("a = [[]]\n", small).is_ok());
        assert_eq!(fits("a = [[]]\n\n", small).unwrap_err().to_string(), "it has 10 bytes, more than the 9 that are read");
        assert_eq!(fits("\na=[[[]]]", small).unwrap_err().to_string(), "line 2 nests more than 2 levels deep");
        assert_eq!(fits("a.b.c.d=1", small).unwrap_err().to_string(), "line 1 nests more than 2 levels deep");
        let nested = |n: usize| format!("a = {}{}", "[".repeat(n), "]".repeat(n));
        assert!(parse::<toml::Table>(&nested(USUAL.levels)).is_ok());
        assert!(parse::<toml::Table>(&nested(USUAL.levels + 1)).unwrap_err().to_string().contains("nests more than 32 levels"));
    }
}
