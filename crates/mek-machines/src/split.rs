//! Which share runs which test of a partitioned `test()` that builds once (#407), by how long each took on main.
//!
//! The machine that built the archive lists its tests, gives each the time main's own run recorded ([`Times`]; one it
//! doesn't know counts as the median) and makes one nextest filterset for each share ([`shares`]). mek keeps that split and
//! gives it to every share of the commit, whatever its machine runs.
//!
//! **No test is lost or run twice, whatever the times say:** the sets of all shares but the last are disjoint by how they
//! are made, and the last share's is everything else, a test the list didn't have too.
//!
//! What can't be split well is not split here, and nextest's own `count:m/n` stands: fewer than half of the tests have a
//! time, a share would get no test, the filtersets would be too long for a command's arguments, or the times say that
//! `count:` does as well.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

/// The most the filtersets of all shares but the last may hold together. The last one's holds them all, and one argument
/// of a command may be 128 KiB on Linux.
const MAX_FILTERS: usize = 32 << 10;

/// The longest text of a split, as [`text`] writes it.
pub const MAX_TEXT: usize = 128 << 10;

/// The longest text of recorded times that is read or written: simee's 18,405 tests are about 1 MB in four files.
pub const MAX_TIMES: usize = 4 << 20;

/// The longest list of tests that is read.
pub const MAX_LIST: u64 = 64 << 20;

/// How long each test took, in milliseconds, by its binary's nextest id and its name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Times(BTreeMap<String, BTreeMap<String, u64>>);

impl Times {
    /// Adds what [`Times::text`] wrote. A line that is none of it is left out: that test's time is unknown.
    pub fn read(&mut self, text: &str) {
        let mut binary = None;
        for line in text.lines() {
            match line.strip_prefix('\t') {
                None => binary = Some(line),
                Some(test) => {
                    if let (Some(binary), Some((ms, name))) = (binary, test.split_once('\t'))
                        && let Ok(ms) = ms.parse()
                    {
                        self.add(binary, name, ms);
                    }
                }
            }
        }
    }

    fn add(&mut self, binary: &str, name: &str, ms: u64) {
        self.0.entry(binary.to_owned()).or_default().insert(name.to_owned(), ms);
    }

    /// A line for each binary, and below it one for each of its tests, `\t<ms>\t<name>`.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        for (binary, tests) in &self.0 {
            text.push_str(binary);
            text.push('\n');
            for (name, ms) in tests {
                text.push_str(&format!("\t{ms}\t{name}\n"));
            }
        }
        text
    }

    /// The times in nextest's `JUnit` report: each `<testcase name=… classname=<binary> time=<seconds>`. What a test printed
    /// can't be taken for one, as its `<` is escaped there.
    #[must_use]
    pub fn of_junit(xml: &str) -> Times {
        let mut times = Times::default();
        for case in xml.split("<testcase ").skip(1) {
            let tag = case.split('>').next().unwrap_or_default();
            let (Some(name), Some(binary), Some(ms)) =
                (attribute(tag, "name"), attribute(tag, "classname"), attribute(tag, "time").and_then(|t| millis(&t)))
            else {
                continue;
            };
            if ![&name, &binary].iter().any(|s| s.is_empty() || s.contains(char::is_control)) {
                times.add(&binary, &name, ms);
            }
        }
        times
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn of(&self, binary: &str, name: &str) -> Option<u64> {
        self.0.get(binary)?.get(name).copied()
    }
}

/// The value of `name="…"` in a tag, its entities read.
fn attribute(tag: &str, name: &str) -> Option<String> {
    // The space tells `name=` from `classname=`; the tag's first attribute follows the split, which took its space.
    let value = match tag.strip_prefix(&format!("{name}=\"")) {
        Some(value) => value,
        None => tag.split_once(&format!(" {name}=\""))?.1,
    };
    let value = value.split('"').next()?;
    let read = value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'");
    Some(read.replace("&amp;", "&"))
}

/// `12.345` seconds as milliseconds.
fn millis(seconds: &str) -> Option<u64> {
    let (whole, part) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let part: String = part.chars().chain("000".chars()).take(3).collect();
    whole.parse::<u64>().ok()?.checked_mul(1000)?.checked_add(part.parse().ok()?)
}

/// The tests a whole run would run, by binary, from `cargo nextest list --message-format json`: not the ignored ones, nor
/// those that the repository's default filter leaves out.
///
/// # Errors
/// When it isn't such a list.
pub fn listed(json: &[u8]) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct List {
        rust_suites: BTreeMap<String, Suite>,
    }
    #[derive(Deserialize)]
    struct Suite {
        #[serde(default)]
        testcases: BTreeMap<String, Case>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Case {
        filter_match: Match,
    }
    #[derive(Deserialize)]
    struct Match {
        status: String,
    }
    let list: List = serde_json::from_slice(json).map_err(|e| format!("nextest's list isn't read: {e}"))?;
    let runs = |suite: Suite| suite.testcases.into_iter().filter(|(_, c)| c.filter_match.status == "matches").map(|(name, _)| name);
    Ok(list.rust_suites.into_iter().map(|(binary, suite)| (binary, runs(suite).collect())).collect())
}

/// Tests that go to one share together.
struct Unit<'a> {
    ms: u64,
    binary: &'a str,
    /// One test, or all of the binary's that have no unit of their own.
    test: Option<&'a str>,
}

/// One nextest filterset for each of `n` shares, which together take every test once; `None` where `count:` stands.
#[must_use]
pub fn shares(tests: &BTreeMap<String, BTreeSet<String>>, times: &Times, n: u8) -> Option<Vec<String>> {
    let count = usize::from(n);
    let all: usize = tests.values().map(BTreeSet::len).sum();
    let mut known: Vec<u64> = tests.iter().flat_map(|(b, names)| names.iter().filter_map(|t| times.of(b, t))).collect();
    if count < 2 || known.is_empty() || known.len() < all.div_ceil(2) {
        return None;
    }
    known.sort_unstable();
    let median = known.get(known.len() / 2).copied().unwrap_or_default();
    // A test of no time still takes some: none is free, or they would all go to one share.
    let weighed: BTreeMap<&str, Vec<(u64, &str)>> = tests
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(b, names)| (b.as_str(), names.iter().map(|t| (times.of(b, t).unwrap_or(median).max(1), t.as_str())).collect()))
        .collect();
    let total = weighed.values().flatten().fold(0u64, |sum, (ms, _)| sum.saturating_add(*ms));
    // The longer the largest unit, the fewer tests are named: start at a twentieth of a share.
    let mut most = total.checked_div(u64::from(n).saturating_mul(20)).unwrap_or_default().max(1);
    loop {
        let (owners, longest) = dealt(units(&weighed, most), count);
        if let Some(filters) = filters(&owners, count) {
            return (longest < counted(&weighed, count)).then_some(filters);
        }
        if most >= total {
            return None;
        }
        most = most.saturating_mul(2);
    }
}

/// Each binary's tests as one unit of at most `most` milliseconds, its longest tests taken out as units of their own until
/// it is.
fn units<'a>(weighed: &BTreeMap<&'a str, Vec<(u64, &'a str)>>, most: u64) -> Vec<Unit<'a>> {
    let mut units = Vec::new();
    for (&binary, tests) in weighed {
        let mut rest = tests.iter().fold(0u64, |sum, (ms, _)| sum.saturating_add(*ms));
        let mut left = tests.len();
        let mut longest: Vec<(u64, &str)> = tests.iter().filter(|(_, name)| plain(name) && plain(binary)).copied().collect();
        longest.sort_by(|a, b| b.cmp(a));
        for (ms, name) in longest {
            if rest <= most || left < 2 {
                break;
            }
            units.push(Unit { ms, binary, test: Some(name) });
            (rest, left) = (rest.saturating_sub(ms), left.saturating_sub(1));
        }
        units.push(Unit { ms: rest, binary, test: None });
    }
    units
}

/// Whether a filterset names `name` as it is, with nothing to escape.
fn plain(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:-./".contains(&b))
}

/// Gives each unit, the longest first, to the share with the least so far. What each share has, and how long the one with
/// the most takes. The last share gets the binaries a filterset can't name: it has what no other names.
fn dealt(mut units: Vec<Unit<'_>>, count: usize) -> (Vec<Vec<Unit<'_>>>, u64) {
    units.sort_by(|a, b| (plain(a.binary), b.ms, a.binary, a.test).cmp(&(plain(b.binary), a.ms, b.binary, b.test)));
    let mut loads = vec![0u64; count];
    let mut owners: Vec<Vec<Unit<'_>>> = (0..count).map(|_| Vec::new()).collect();
    for unit in units {
        let least = (0..count).min_by_key(|i| loads.get(*i).copied()).unwrap_or_default();
        let to = if plain(unit.binary) { least } else { count.saturating_sub(1) };
        if let (Some(load), Some(owner)) = (loads.get_mut(to), owners.get_mut(to)) {
            *load = load.saturating_add(unit.ms);
            owner.push(unit);
        }
    }
    (owners, loads.into_iter().max().unwrap_or_default())
}

/// How long the longest share takes when nextest deals each binary's tests in turn (`count:m/n`).
fn counted(weighed: &BTreeMap<&str, Vec<(u64, &str)>>, count: usize) -> u64 {
    let mut loads = vec![0u64; count];
    for tests in weighed.values() {
        for (load, (ms, _)) in (0..count).cycle().zip(tests) {
            if let Some(load) = loads.get_mut(load) {
                *load = load.saturating_add(*ms);
            }
        }
    }
    loads.into_iter().max().unwrap_or_default()
}

/// The filtersets; `None` when they are too long, or a share has no test, which nextest calls a failure.
fn filters(owners: &[Vec<Unit<'_>>], count: usize) -> Option<Vec<String>> {
    if owners.iter().any(Vec::is_empty) {
        return None;
    }
    // The tests with a unit of their own, which their binary's other tests leave out.
    let mut alone: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for unit in owners.iter().flatten() {
        if let Some(test) = unit.test {
            alone.entry(unit.binary).or_default().push(test);
        }
    }
    let named = |tests: &[&str]| tests.iter().map(|t| format!("test(={t})")).collect::<Vec<_>>().join(" + ");
    let mut filters = Vec::with_capacity(count);
    for units in owners.iter().take(count.saturating_sub(1)) {
        let mut own: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut terms = Vec::new();
        for unit in units {
            match (unit.test, alone.get(unit.binary)) {
                (Some(test), _) => own.entry(unit.binary).or_default().push(test),
                (None, None) => terms.push(format!("binary_id(={})", unit.binary)),
                (None, Some(others)) => terms.push(format!("(binary_id(={}) - ({}))", unit.binary, named(others))),
            }
        }
        terms.extend(own.iter().map(|(binary, tests)| format!("(binary_id(={binary}) & ({}))", named(tests))));
        filters.push(terms.join(" + "));
    }
    if filters.iter().map(String::len).fold(0, usize::saturating_add) > MAX_FILTERS {
        return None;
    }
    let others = filters.iter().map(|f| format!("({f})")).collect::<Vec<_>>().join(" + ");
    filters.push(format!("all() - ({others})"));
    Some(filters)
}

/// A split as mek keeps it: the filtersets as JSON, or nothing where `count:` stands.
#[must_use]
pub fn text(filters: Option<&[String]>) -> String {
    filters.map_or_default(|f| serde_json::json!(f).to_string())
}

/// What [`text`] wrote: a filterset for each of `n` shares, or `None` where `count:` stands.
///
/// # Errors
/// When it is neither.
pub fn read(text: &str, n: u8) -> Result<Option<Vec<String>>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    let filters: Vec<String> = serde_json::from_str(text).map_err(|e| format!("a split that doesn't read: {e}"))?;
    let whole = text.len() <= MAX_TEXT && filters.len() == usize::from(n) && filters.iter().all(|f| !f.is_empty() && !f.contains('\0'));
    if whole { Ok(Some(filters)) } else { Err(format!("a split that isn't one of {n} shares")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tests(binaries: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        binaries.iter().map(|(b, names)| ((*b).to_owned(), names.iter().map(|n| (*n).to_owned()).collect())).collect()
    }

    fn times(of: &[(&str, &str, u64)]) -> Times {
        let mut times = Times::default();
        for (b, t, ms) in of {
            times.add(b, t, *ms);
        }
        times
    }

    /// Whether nextest would run `name` of `binary` under `filter`: the few operators [`filters`] writes, `+`, `-` and `&`,
    /// each between two operands or in a chain of `+`.
    fn takes(filter: &str, binary: &str, name: &str) -> bool {
        let (value, rest) = expression(filter, binary, name);
        assert!(rest.is_empty(), "left over: {rest}");
        value
    }

    fn expression<'a>(text: &'a str, binary: &str, name: &str) -> (bool, &'a str) {
        let (mut value, mut text) = operand(text, binary, name);
        loop {
            let Some(rest) = text.strip_prefix(' ') else { return (value, text) };
            let (operator, rest) = rest.split_at(2);
            let (other, rest) = operand(rest, binary, name);
            value = match operator {
                "+ " => value || other,
                "- " => value && !other,
                "& " => value && other,
                _ => panic!("no operator: {operator}"),
            };
            text = rest;
        }
    }

    fn operand<'a>(text: &'a str, binary: &str, name: &str) -> (bool, &'a str) {
        if let Some(rest) = text.strip_prefix("all()") {
            return (true, rest);
        }
        for (set, is) in [("binary_id(=", binary), ("test(=", name)] {
            if let Some(rest) = text.strip_prefix(set) {
                let (named, rest) = rest.split_once(')').expect("closed");
                return (named == is, rest);
            }
        }
        let (value, rest) = expression(text.strip_prefix('(').expect("an operand"), binary, name);
        (value, rest.strip_prefix(')').expect("closed"))
    }

    fn owners(filters: &[String], binary: &str, name: &str) -> Vec<usize> {
        (0..filters.len()).filter(|i| takes(&filters[*i], binary, name)).collect()
    }

    #[test]
    fn a_slow_test_has_a_share_to_itself_and_the_rest_share_the_others() {
        let list = tests(&[("a", &["slow", "x", "y"]), ("b", &["z"]), ("c::e2e", &["w"])]);
        let times = times(&[("a", "slow", 46_000), ("a", "x", 900), ("a", "y", 1_000), ("b", "z", 1_000), ("c::e2e", "w", 1_100)]);
        let filters = shares(&list, &times, 2).expect("split");
        let alone = owners(&filters, "a", "slow");
        for (binary, name) in [("a", "x"), ("a", "y"), ("b", "z"), ("c::e2e", "w")] {
            assert_ne!(owners(&filters, binary, name), alone, "{filters:?}");
        }
    }

    #[test]
    fn what_cant_be_split_well_is_left_to_count() {
        let list = tests(&[("a", &["1", "2", "3", "4"])]);
        let known = times(&[("a", "1", 9_000), ("a", "2", 10), ("a", "3", 9_000), ("a", "4", 10)]);
        assert!(shares(&list, &known, 2).is_some());
        assert_eq!(shares(&list, &Times::default(), 2), None, "nothing recorded");
        assert_eq!(shares(&list, &times(&[("a", "1", 9_000)]), 2), None, "times of another list");
        assert_eq!(shares(&list, &known, 1), None);
        assert_eq!(shares(&list, &known, 5), None, "a share with no test fails");
        assert_eq!(shares(&BTreeMap::new(), &known, 2), None);
        let even = times(&[("a", "1", 10), ("a", "2", 10), ("a", "3", 10), ("a", "4", 10)]);
        assert_eq!(shares(&list, &even, 2), None, "count: does as well");
    }

    /// An unknown test counts as the median of the known ones: here 1,000 ms, so the three go apart from the long one.
    #[test]
    fn an_unknown_test_counts_as_the_median() {
        let list = tests(&[("a", &["1"]), ("b", &["2"]), ("c", &["3"]), ("d", &["4"]), ("e", &["new"])]);
        let times = times(&[("a", "1", 3_000), ("b", "2", 1_000), ("c", "3", 1_000), ("d", "4", 10)]);
        let filters = shares(&list, &times, 2).expect("split");
        let of = |b, t| owners(&filters, b, t);
        assert_eq!(of("e", "new"), of("b", "2"), "{filters:?}");
        assert_eq!(of("e", "new"), of("c", "3"), "{filters:?}");
        assert_ne!(of("e", "new"), of("a", "1"), "{filters:?}");
    }

    #[test]
    fn a_name_that_a_filterset_would_misread_is_never_named() {
        let list = tests(&[("a", &["f(x), y)", "g"]), ("b", &["h"]), ("odd id)", &["i"])]);
        let times = times(&[("a", "f(x), y)", 9_000), ("a", "g", 8_000), ("b", "h", 7_000), ("odd id)", "i", 1_000)]);
        let filters = shares(&list, &times, 2).expect("split");
        assert!(filters.iter().all(|f| !f.contains("f(x)") && !f.contains("odd")), "{filters:?}");
        assert_eq!(owners(&filters, "odd id)", "i"), [1]);
    }

    /// More long tests than a command's arguments may name: fewer are named, and none is lost.
    #[test]
    fn filtersets_stay_within_what_a_command_takes() {
        let names: Vec<String> = (0..20_000).map(|i| format!("a_module::with_a_long_name::a_test_of_some_kind_{i}")).collect();
        let list: BTreeMap<_, BTreeSet<_>> =
            (0..40).map(|b| (format!("crate-{b}"), names.iter().skip(b * 500).take(500).cloned().collect())).collect();
        let mut times = Times::default();
        for (b, tests) in &list {
            for (i, t) in tests.iter().enumerate() {
                times.add(b, t, if i % 4 == 0 { 5_000 } else { 1 });
            }
        }
        let filters = shares(&list, &times, 4).expect("split");
        assert!(text(Some(&filters)).len() <= MAX_TEXT && filters.iter().all(|f| f.len() < 128 << 10));
    }

    #[test]
    fn junit_and_the_list_read_as_nextest_writes_them() {
        let xml = "<testsuites time=\"1.0\"><testsuite name=\"z\" tests=\"2\">\n\
            <testcase name=\"b\" classname=\"z::e2e\" timestamp=\"2027-01-01T15:34:37.030-06:00\" time=\"0.011\">\
            <system-out>&lt;testcase name=&quot;no&quot; time=&quot;9&quot;</system-out></testcase>\
            <testcase name=\"m::d&lt;u8&gt;\" classname=\"z\" time=\"12.3\"/><testcase name=\"none\" classname=\"z\"/></testsuite>";
        let read = Times::of_junit(xml);
        assert_eq!(read, times(&[("z::e2e", "b", 11), ("z", "m::d<u8>", 12_300)]));
        let json = br#"{"test-count":3,"rust-suites":{"z":{"status":"listed","testcases":{
            "a":{"kind":"test","ignored":false,"filter-match":{"status":"matches"}},
            "c":{"ignored":true,"filter-match":{"status":"mismatch","reason":"ignored"}}}},"y":{"status":"skipped","testcases":{}}}}"#;
        assert_eq!(listed(json), Ok(tests(&[("y", &[]), ("z", &["a"])])));
        assert!(listed(b"{}").is_err() && listed(b"no").is_err());
    }

    #[test]
    fn a_split_reads_back_and_another_ones_doesnt() {
        let filters = ["a".to_owned(), "b".to_owned()];
        assert_eq!(read(&text(Some(&filters)), 2), Ok(Some(filters.to_vec())));
        assert_eq!(read(&text(None), 2), Ok(None));
        for bad in ["[\"a\"]", "[\"a\",\"\"]", "[1,2]", "x"] {
            assert!(read(bad, 2).is_err(), "{bad}");
        }
    }

    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// Whatever the list and the times, a split takes every test exactly once, one the list didn't have too, gives every
        /// share a test, and its longest share is no longer than `count:`'s.
        #[test]
        fn every_test_is_in_exactly_one_share() {
            // A test: its binary, its name, and its time on main, where 0 is unknown.
            let test = gens::tuple((gens::u64_range(0..=5), gens::u64_range(0..=30), gens::u64_range(0..=9)));
            let given = gens::tuple((gens::vec(test, 0..=80), gens::u64_range(1..=6)));
            property(given, |_cx, (given, n): (Vec<(u64, u64, u64)>, u64)| {
                let n = u8::try_from(n).expect("small");
                let (mut list, mut times) = (BTreeMap::<String, BTreeSet<String>>::new(), Times::default());
                for (b, t, ms) in &given {
                    // One binary and some tests whose names a filterset can't hold.
                    let binary = if *b == 5 { "odd)".to_owned() } else { format!("crate-{b}::e2e") };
                    let name = if *t > 28 { format!("m::t({t})") } else { format!("m::t{t}") };
                    if *ms > 0 {
                        times.add(&binary, &name, ms.pow(4));
                    }
                    list.entry(binary).or_default().insert(name);
                }
                let Some(filters) = shares(&list, &times, n) else { return };
                prop_assert_eq!(filters.len(), usize::from(n));
                let mut ran = vec![0u32; filters.len()];
                for (binary, names) in &list {
                    for name in names {
                        let owners = owners(&filters, binary, name);
                        prop_assert_eq!(owners.len(), 1);
                        ran[owners[0]] += 1;
                    }
                    prop_assert_eq!(owners(&filters, binary, "new").len(), 1);
                }
                prop_assert_eq!(owners(&filters, "new", "new").len(), 1);
                prop_assert!(ran.iter().all(|tests| *tests > 0));
            })
            .check();
        }

        #[test]
        fn times_read_back_as_written() {
            let test = gens::tuple((gens::u64_range(0..=4), gens::u64_range(0..=40), gens::u64_range(0..=u64::MAX)));
            property(gens::vec(test, 0..=60), |_cx, given: Vec<(u64, u64, u64)>| {
                let mut times = Times::default();
                for (b, t, ms) in &given {
                    times.add(&format!("c{b}"), &format!("t {t}"), *ms);
                }
                let mut read = Times::default();
                read.read(&times.text());
                prop_assert_eq!(&read, &times);
            })
            .check();
        }
    }
}
