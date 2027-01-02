//! What a check keeps of what it finds: a rule's id and reason once, and no more findings than anyone reads.
//!
//! What is over a limit is counted and not kept, and its text is never written. The first finding is always kept, so a
//! broken rule never looks whole. The ones kept are the first ones found, so the same files give the same report.

use std::fmt::{self, Display, Write};
use std::sync::Arc;

/// How much a check keeps. Tests use small ones.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    /// Problems, and apart from them notes.
    pub(crate) lines: usize,
    /// Bytes of them as they are printed.
    pub(crate) bytes: usize,
    /// Values that one `agree` compares.
    pub(crate) values: usize,
    /// Bytes of those values.
    pub(crate) value_bytes: usize,
    /// Bytes read through symlinks, a file again for each symlink to it.
    pub(crate) linked_bytes: usize,
    /// Links to other sites kept to be fetched, one again for each rule that checks it.
    pub(crate) links: usize,
    /// Bytes of those links, and of the names of the files they are in.
    pub(crate) link_bytes: usize,
    /// Files that `counts` gives a number for, one again for each rule.
    pub(crate) counts: usize,
}

impl Limits {
    pub(crate) const USUAL: Self = Self {
        // Nobody reads a hundred thousand lines, and the first ones already say which rule to change.
        lines: 100_000,
        // That many lines of 160 bytes, more than a usual one has.
        bytes: 16 * 1024 * 1024,
        // Lists that people keep in step have thousands of values, not a million.
        values: 1_000_000,
        value_bytes: 64 * 1024 * 1024,
        // Symlinks are for a few shared files, and this is more text than most repositories have.
        linked_bytes: 256 * 1024 * 1024,
        // Far more than a site with many pages has, each of them fetched.
        links: 1_000_000,
        link_bytes: 64 * 1024 * 1024,
        // One line of output each.
        counts: 1_000_000,
    };
}

/// Bytes shown of one piece of a file, such as a value or a link: far longer than one that is written by hand.
const QUOTE: usize = 4096;

/// Bytes of one message that is made for its finding: room for a few quotes, a long reason and a list of folders.
const MESSAGE: usize = 64 * 1024;

/// One broken rule. Its `Display` is the line the command prints: `at: [id] message`.
#[derive(Debug, PartialEq, Eq)]
pub struct Problem {
    /// `path:line`, or the rules file's entry that is out of date.
    at: String,
    id: Arc<str>,
    message: Arc<str>,
}

impl Problem {
    /// `path:line`, or the rules file's entry that is out of date.
    pub fn at(&self) -> &str {
        &self.at
    }

    /// The id of the rule that is broken.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The rule's reason, or what is out of date.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: [{}] {}", self.at, self.id, self.message)
    }
}

/// Something printed on a line of its own.
pub(crate) trait Line {
    /// Its bytes as printed, what it shares with others too.
    fn size(&self) -> usize;
}

impl Line for Problem {
    fn size(&self) -> usize {
        self.at.len() + self.id.len() + self.message.len() + ": [] \n".len()
    }
}

impl Line for String {
    fn size(&self) -> usize {
        self.len() + 1
    }
}

/// The first lines offered, up to the limits, and how many came after.
pub(crate) struct Kept<T> {
    pub(crate) lines: Vec<T>,
    pub(crate) left_out: usize,
    bytes: usize,
    limits: Limits,
}

impl<T: Line> Kept<T> {
    pub(crate) fn new(limits: Limits) -> Self {
        Self::after(Vec::new(), 0, limits)
    }

    /// Goes on after `lines`, and `left_out` more that were not kept.
    pub(crate) fn after(lines: Vec<T>, left_out: usize, limits: Limits) -> Self {
        Self { bytes: lines.iter().map(Line::size).sum(), lines, left_out, limits }
    }

    /// Keeps what `make` gives if there is room. Once there was none, nothing more is kept, however short: what is shown has
    /// no gaps.
    pub(crate) fn offer(&mut self, make: impl FnOnce() -> T) {
        if self.left_out == 0 && (self.lines.is_empty() || self.lines.len() < self.limits.lines) {
            let line = make();
            let bytes = self.bytes.saturating_add(line.size());
            if self.lines.is_empty() || bytes <= self.limits.bytes {
                self.bytes = bytes;
                self.lines.push(line);
                return;
            }
        }
        self.left_out += 1;
    }
}

impl Kept<String> {
    /// A note. Its text is written only if it is kept.
    pub(crate) fn note(&mut self, text: fmt::Arguments<'_>) {
        self.offer(|| cut(text));
    }
}

/// The problems of a check, each of the rule that [`rule`](Self::rule) named last.
pub(crate) struct Problems {
    pub(crate) kept: Kept<Problem>,
    id: Arc<str>,
    why: Arc<str>,
}

impl Problems {
    pub(crate) fn new(limits: Limits) -> Self {
        Self { kept: Kept::new(limits), id: Arc::default(), why: Arc::default() }
    }

    /// The rule whose problems come next.
    pub(crate) fn rule(&mut self, id: &str, why: &str) {
        (self.id, self.why) = (id.into(), why.into());
    }

    /// A problem that the rule's reason says all about.
    pub(crate) fn why(&mut self, at: fmt::Arguments<'_>) {
        self.kept.offer(|| Problem { at: at.to_string(), id: Arc::clone(&self.id), message: Arc::clone(&self.why) });
    }

    /// A problem with a message of its own, which is written only if it is kept.
    pub(crate) fn says(&mut self, at: fmt::Arguments<'_>, message: fmt::Arguments<'_>) {
        self.kept.offer(|| Problem { at: at.to_string(), id: Arc::clone(&self.id), message: cut(message).into() });
    }
}

/// The text, up to the longest a message may be. What comes after that is not even written.
fn cut(text: fmt::Arguments<'_>) -> String {
    struct Short(String);
    impl Write for Short {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let end = s.floor_char_boundary(MESSAGE - self.0.len());
            self.0.push_str(&s[..end]);
            if end < s.len() { Err(fmt::Error) } else { Ok(()) }
        }
    }
    let mut short = Short(String::new());
    if short.write_fmt(text).is_err() {
        short.0.push_str("... (cut)");
    }
    short.0
}

/// A piece of a file as a message shows it: whole, unless nobody would read it.
pub(crate) struct Quote<'a>(pub(crate) &'a str);

impl Display for Quote<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.len() <= QUOTE {
            return f.write_str(self.0);
        }
        write!(f, "{}... ({} bytes)", &self.0[..self.0.floor_char_boundary(QUOTE)], self.0.len())
    }
}

/// `items` with commas between.
pub(crate) fn listed<T: Display>(items: impl Iterator<Item = T> + Clone) -> impl Display {
    fmt::from_fn(move |f| {
        for (i, item) in items.clone().enumerate() {
            write!(f, "{}{item}", if i == 0 { "" } else { ", " })?;
        }
        Ok(())
    })
}

/// Counts what must be kept whole, such as the values one `agree` finds. Too many are an error: a part of them can't say
/// that all are good.
pub(crate) struct Budget {
    items: usize,
    bytes: usize,
}

impl Budget {
    /// Room for so many items, and so many bytes of them.
    pub(crate) fn new(items: usize, bytes: usize) -> Self {
        Self { items, bytes }
    }

    /// Takes the room of one more item. Whether there was any.
    #[must_use]
    pub(crate) fn take(&mut self, bytes: usize) -> bool {
        let (Some(items), Some(bytes)) = (self.items.checked_sub(1), self.bytes.checked_sub(bytes)) else { return false };
        (self.items, self.bytes) = (items, bytes);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(lines: usize, bytes: usize) -> Limits {
        Limits { lines, bytes, ..Limits::USUAL }
    }

    fn whys(lines: usize, bytes: usize, offered: usize) -> (Vec<String>, usize) {
        let mut problems = Problems::new(limits(lines, bytes));
        problems.rule("id", "why");
        for n in 0..offered {
            problems.why(format_args!("f:{n}"));
        }
        (problems.kept.lines.iter().map(ToString::to_string).collect(), problems.kept.left_out)
    }

    #[test]
    fn the_first_findings_are_kept_and_the_rest_counted() {
        let all = ["f:0: [id] why", "f:1: [id] why", "f:2: [id] why"];
        let each = all[0].len() + 1;
        assert_eq!(whys(3, 1000, 3), (all.map(String::from).to_vec(), 0), "just at the limit");
        assert_eq!(whys(2, 1000, 3), (all[..2].iter().map(ToString::to_string).collect(), 1));
        assert_eq!(whys(9, 3 * each, 3).1, 0, "just at the limit in bytes");
        assert_eq!(whys(9, 3 * each - 1, 3).1, 1);
        // Whatever the limits, one broken rule is never none.
        assert_eq!(whys(0, 0, 3), (vec![all[0].to_owned()], 2));
    }

    #[test]
    fn nothing_is_written_or_kept_after_the_first_left_out() {
        let mut kept = Kept::new(limits(9, 4));
        kept.offer(|| "a".to_owned());
        kept.offer(|| "too long".to_owned());
        kept.offer(|| unreachable!("there was no room"));
        assert_eq!((kept.lines, kept.left_out), (vec!["a".to_owned()], 2));
    }

    #[test]
    fn a_rule_says_its_reason_once_in_memory() {
        let mut problems = Problems::new(Limits::USUAL);
        problems.rule("id", "why");
        problems.why(format_args!("a"));
        problems.why(format_args!("b"));
        let [a, b] = &problems.kept.lines[..] else { panic!("two") };
        assert!(Arc::ptr_eq(&a.message, &b.message) && Arc::ptr_eq(&a.id, &b.id));
    }

    #[test]
    fn a_long_quote_or_message_is_cut_between_letters() {
        let at = |n: usize| "é".repeat(n / 2);
        assert_eq!(Quote(&at(QUOTE)).to_string(), at(QUOTE));
        assert_eq!(Quote(&format!("a{}", at(QUOTE))).to_string(), format!("a{}... ({} bytes)", at(QUOTE - 2), QUOTE + 1));
        assert_eq!(cut(format_args!("{}", at(MESSAGE))), at(MESSAGE));
        assert_eq!(cut(format_args!("a{}{}", at(MESSAGE), "never")), format!("a{}... (cut)", at(MESSAGE - 2)));
    }
}
