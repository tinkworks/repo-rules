//! The library with no files: a reader that answers from memory.

use std::collections::BTreeMap;

use repo_rules::{Entry, Rules, Tree};

#[test]
fn a_reader_in_memory_gives_the_findings() {
    let rules =
        Rules::parse("[[forbid]]\nid = 'sleep'\nwhy = 'wait on the event'\nfiles = ['src/**/*.rs']\npattern = 'sleep\\('\n").unwrap();
    let files = BTreeMap::from([("src/a.rs", "fn f() {\n    sleep(1);\n}"), ("src/b.rs", "fn g() {}")]);
    let paths: Vec<String> = files.keys().map(|p| (*p).to_owned()).collect();
    assert!(rules.scope(&[]).unwrap().has("src/a.rs"));
    let tree = Tree::new(paths.iter().map(|p| (p.clone(), Entry::File)));
    let mut read = |path: &str| Ok(files[path].to_owned());
    let found = rules.check(&[], &paths, &tree, &mut read, None).unwrap();
    let got: Vec<String> = found.problems.iter().map(ToString::to_string).collect();
    assert_eq!(got, ["src/a.rs:2: [sleep] wait on the event"]);
    assert_eq!((found.problems[0].at(), found.problems[0].id()), ("src/a.rs:2", "sleep"));
}
