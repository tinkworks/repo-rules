//! Checks a repository's written rules without compiling anything.
//!
//! This is the library behind the `repo-rules` command. It takes the rules file's text, the list of files in scope
//! and a reader for their text; it doesn't run git, open a connection, print or exit. Files come through the reader, so a caller can
//! serve them from memory or its own store. Turn the default features off to leave out what only the command needs.

#![warn(missing_docs)]
#![warn(clippy::print_stdout, clippy::print_stderr, clippy::exit)]

mod blocks;
mod config;
mod links;
mod report;
mod rules;
mod sites;
mod tokens;
mod tree;

pub use report::Problem;
pub use rules::{Base, Change, Changes, Checked, Count, Read, Rules, Scope};
pub use sites::{Answer, Cache, Fetch, Method, Request, Response, Sites, Visited};
pub use tree::{Entry, Found, Tree};
