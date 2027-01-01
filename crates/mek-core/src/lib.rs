//! Dependency-light building blocks shared by the server, client and CLI.
//!
//! Everything that reads time takes a [`clock::Clock`] so tests drive it with [`clock::Fake`]
//! instead of sleeping. Nothing here depends on an async runtime.

pub mod cache;
pub mod circuitbreaker;
pub mod clock;
pub mod eventbus;
pub mod grotz;
pub mod idgen;
pub mod kv;
pub mod packages;
pub mod paginator;
pub mod quota;
pub mod random;
pub mod ratelimit;
pub mod retry;
pub mod shell_inputs;
pub mod span;
pub mod stats;
pub mod text;
pub mod wait;

#[cfg(test)]
pub(crate) mod testutil {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    /// Polls a future that never really waits (fake sleepers, ready futures) to completion.
    pub(crate) fn block_on<F: Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }
}

/// `mek-core` is the crate everything else depends on, so its compile sits on every build's
/// critical path and any edit to it rebuilds its dependents. It stays splittable only while its
/// top-level modules form a DAG: a cycle (`a` uses `crate::b`, `b` uses `crate::a`) can't be moved
/// into separate crates without first breaking it. This test fails when one forms, while it is
/// still small. See docs/development.md, "Which crate gates the build".
#[cfg(test)]
mod module_graph {
    use std::collections::{BTreeMap, BTreeSet};

    /// Top-level module of each source file under `src/`, and the `crate::<module>` paths it
    /// names. `src/a.rs` and `src/a/**` are module `a`; `lib.rs` is the root and is skipped.
    fn edges(src: &std::path::Path) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut stack = vec![src.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|e| e != "rs") {
                    continue;
                }
                let rel = path.strip_prefix(src).expect("under src");
                let first = rel.components().next().expect("a component").as_os_str().to_string_lossy();
                let module = first.trim_end_matches(".rs").to_owned();
                if module == "lib" {
                    continue;
                }
                let text = std::fs::read_to_string(&path).expect("read source");
                let uses = out.entry(module.clone()).or_default();
                uses.extend(referenced_modules(&text).into_iter().filter(|m| *m != module));
            }
        }
        out
    }

    /// Module names after `crate::` or `super::` in `text`, including each item of a
    /// `crate::{a::X, b}` group. It also sees comments and strings, and `super::` inside a nested
    /// module, so it can report a cycle that isn't there. It misses a module reached only through
    /// a re-export in `lib.rs` (`crate::Name`).
    fn referenced_modules(text: &str) -> BTreeSet<String> {
        ["crate::", "super::"]
            .iter()
            .flat_map(|prefix| text.match_indices(prefix))
            .flat_map(|(i, m)| first_segments(&text[i + m.len()..]))
            .filter(|name| !name.is_empty() && name != "testutil")
            .collect()
    }

    /// The first path segment of `rest`, or of each top-level item when `rest` starts a `{...}`
    /// group.
    fn first_segments(rest: &str) -> Vec<String> {
        let ident = |s: &str| s.trim_start().chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<String>();
        let Some(group) = rest.strip_prefix('{') else {
            return vec![ident(rest)];
        };
        let (mut depth, mut start, mut out) = (0_usize, 0, Vec::new());
        for (i, c) in group.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth > 0 => depth -= 1,
                ',' | '}' if depth == 0 => {
                    out.push(ident(&group[start..i]));
                    start = i + 1;
                    if c == '}' {
                        break;
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Strongly connected components with more than one module (Tarjan).
    fn cycles(graph: &BTreeMap<String, BTreeSet<String>>) -> Vec<Vec<String>> {
        struct St<'a> {
            g: &'a BTreeMap<String, BTreeSet<String>>,
            index: BTreeMap<&'a str, usize>,
            low: BTreeMap<&'a str, usize>,
            on: BTreeSet<&'a str>,
            stack: Vec<&'a str>,
            out: Vec<Vec<String>>,
        }
        fn visit<'a>(s: &mut St<'a>, v: &'a str) {
            let i = s.index.len();
            s.index.insert(v, i);
            s.low.insert(v, i);
            s.stack.push(v);
            s.on.insert(v);
            for w in s.g.get(v).into_iter().flatten() {
                let w = w.as_str();
                if !s.g.contains_key(w) {
                    continue;
                }
                if !s.index.contains_key(w) {
                    visit(s, w);
                    let lw = s.low[w];
                    let lv = s.low.get_mut(v).expect("visited");
                    *lv = (*lv).min(lw);
                } else if s.on.contains(w) {
                    let iw = s.index[w];
                    let lv = s.low.get_mut(v).expect("visited");
                    *lv = (*lv).min(iw);
                }
            }
            if s.low[v] == s.index[v] {
                let mut comp = Vec::new();
                while let Some(w) = s.stack.pop() {
                    s.on.remove(w);
                    comp.push(w.to_owned());
                    if w == v {
                        break;
                    }
                }
                if comp.len() > 1 {
                    comp.sort();
                    s.out.push(comp);
                }
            }
        }
        let mut s = St { g: graph, index: BTreeMap::new(), low: BTreeMap::new(), on: BTreeSet::new(), stack: Vec::new(), out: Vec::new() };
        for v in graph.keys() {
            if !s.index.contains_key(v.as_str()) {
                visit(&mut s, v);
            }
        }
        s.out
    }

    fn graph(pairs: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        pairs.iter().map(|(k, vs)| ((*k).to_owned(), vs.iter().map(|v| (*v).to_owned()).collect())).collect()
    }

    #[test]
    fn top_level_modules_have_no_cycles() {
        // Run time, not `env!`: see docs/development.md, "Baked paths".
        let dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
        let g = edges(&std::path::Path::new(&dir).join("src"));
        assert!(g.contains_key("clock") && g["retry"].contains("clock"), "the scan found the modules: {g:?}");
        let found = cycles(&g);
        assert!(found.is_empty(), "module cycles in mek-core (break them before they grow): {found:?}\ngraph: {g:?}");
    }

    #[test]
    fn finds_cycles_and_ignores_dags() {
        assert_eq!(cycles(&graph(&[("a", &["b"]), ("b", &["c"]), ("c", &[])])), Vec::<Vec<String>>::new());
        assert_eq!(cycles(&graph(&[("a", &["b"]), ("b", &["c"]), ("c", &["a"]), ("d", &["a"])])), vec![vec!["a", "b", "c"]]);
        assert_eq!(cycles(&graph(&[("a", &["b"]), ("b", &["a"]), ("c", &["d"]), ("d", &["c"])])).len(), 2);
        assert_eq!(
            referenced_modules("use crate::clock::{Clock, Fake};\nlet x = crate::kv::Store::new(); crate::testutil::f();"),
            ["clock", "kv"].map(String::from).into()
        );
        let modules = |text| referenced_modules(text).into_iter().collect::<Vec<_>>();
        assert_eq!(modules("use crate::{retry::{Policy, Sleeper}, kv};"), ["kv", "retry"]);
        assert_eq!(modules("use crate::{\n    clock::Clock,\n    stats::{self, Summary},\n};\nfn f() {}"), ["clock", "stats"]);
        assert_eq!(modules("use super::retry::Sleeper;"), ["retry"]);
        assert_eq!(modules("use super::{kv, clock::Clock};"), ["clock", "kv"]);
    }
}
