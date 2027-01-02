//! What makes two dispatches the same job: [`dispatch_key`], and [`legacy_key`], which the version before it computed.
//!
//! A mek that starts again runs the pull request's pipeline again, with new job ids; with this key, the job it
//! dispatches finds the machine an earlier start left running and takes its report rather than start another
//! ([`mek_machines::dispatch::Dispatcher::run`]). So a key must be the same for the same call, and differ for any two
//! calls that could give different answers: a call that took another call's machine would report its answer.
//!
//! Everything that can make two calls of one function different is a field of [`Spec`], or is where the call runs: the
//! place (`on`: Fly's machines, or a runner) and the machine's size, which `Machines::run` is given beside the spec and
//! the dispatchers of both places share one board. Each is hashed below, or is named in the pattern as left out with its
//! reason; the pattern names every field, so a new field of `Spec` doesn't build until someone decides which it is. The
//! pool a call asks for (`Machines::run`'s other argument) is a function of the function and its options, which are in
//! the spec already, and only chooses which warm slot hosts the job, not what the job does. Not secrets: a key is a digest of what it covers, and none of
//! what is left out as a secret goes into it, so it is safe to log.

use mek_machines::Size;
use mek_machines::built::Built;
use mek_machines::fetch::{Cache, Download, Fetch};
use mek_machines::grotz::RemoteCache;
use mek_machines::job::{Handoff, OverlayFile, Part, Source, Spec};
use mek_machines::muztazh::Crates;
use ring::digest::{Context, SHA256};

/// Names the layout below. A change to what the key covers changes this, and [`legacy_key`] stays what the version
/// before computed: an old key is JSON, so it can never equal one of these.
const FORMAT: &str = "mek dispatch 2";

/// Where a call runs, for its key: [`PLACE_FLY`] or [`PLACE_RUNNER`].
pub(crate) const PLACE_FLY: &str = "fly";
pub(crate) const PLACE_RUNNER: &str = "runner";

/// The key of the job `spec` asks for on `place` at `size`: `v2:` and 64 hex digits, a SHA-256 over every field that can change what the job
/// does, each written with its length in front, so that no two different calls give the same bytes.
pub(crate) fn dispatch_key(spec: &Spec, place: &str, size: Size) -> String {
    // Out, and why:
    // - `id`: each dispatch's own; the booking's id replaces it.
    // - `source`'s `token`: a bearer secret that expires within the hour and is new for every dispatch.
    // - `fetch.cache`'s `levels` and `put` URLs: signed for each dispatch. That a job may save (`put`) is in.
    //   Which level they name follows from the commit (a pull request's merge, or main's push) and `clean`.
    // - `fetch.remote_cache`: its upstream and headers have the app's name and the key, and are new for each
    //   dispatch; the flags that say whether the job uses it and may write are in `argv` and `action_results`.
    // - `handoff`'s `get` and `put` URLs: signed for each dispatch. Which end the job is follows from its
    //   `argv` (the build, a share), and the archive's name, path and root are in.
    // - `handoff`'s `split` and `record`: signed for each dispatch too, and they change neither what is built nor which
    //   tests run. The split a share runs by is in its `argv`.
    // - `fetch.built`'s URLs: signed for each dispatch. Which set it is, and whether the job puts or gets it, is in.
    // - `Cache::part_bytes`: how the store is cut, not what the job does.
    let Spec {
        id: _,
        function,
        source,
        workspace,
        prepare,
        fetch,
        git,
        tree,
        packages,
        argv,
        env,
        time_limit_secs,
        overlay,
        network,
        handoff,
        round,
        parts,
    } = spec;
    let Source::Tarball { url, token: _, commit } = source;
    let Fetch { downloads, cache, remote_cache, built, muztazh } = fetch;
    let mut hash = Hash::new();
    hash.str(place);
    hash.str(size.name);
    hash.str(function);
    hash.str(url);
    hash.str(commit);
    hash.str(workspace);
    hash.list(prepare, |h, command| h.strs(command));
    hash.strs(argv);
    // A pipeline's `env` comes from the call's options; before this, a call that differed only in it had another's key.
    hash.list(env, |h, (name, value)| {
        h.str(name);
        h.str(value);
    });
    hash.flag(*git);
    hash.u64(*time_limit_secs);
    hash.json(network);
    hash.option(packages.as_ref(), |h, names| h.strs(names));
    hash.list(overlay, |h, file| {
        let OverlayFile { path, sha256, mode } = file;
        h.str(path);
        h.option(sha256.as_ref(), |h, s| h.str(s));
        h.option(mode.as_ref(), |h, s| h.str(s));
    });
    hash.list(downloads, |h, download| {
        let Download { url, sha256, to, unpack } = download;
        h.str(url);
        h.str(sha256);
        h.str(to);
        h.json(unpack);
    });
    hash.option(cache.as_ref(), |h, cache| {
        let Cache { key, levels: _, put, part_bytes: _, paths, clean, crates } = cache;
        h.str(key);
        h.strs(paths);
        h.flag(*clean);
        h.flag(put.is_some());
        // Only when set: every other job keeps the key it had.
        if *crates {
            h.str("crates");
        }
    });
    hash.option(remote_cache.as_ref(), |h, remote| {
        let RemoteCache { upstream: _, headers: _, action_results } = remote;
        h.flag(*action_results);
    });
    hash_dependencies(&mut hash, muztazh.as_ref(), built.as_ref());
    // The archive a job builds or runs from is part of what it is: shares of other builds have the same command.
    hash.option(handoff.as_ref(), |h, handoff| {
        let Handoff { key, path, root, get: _, put: _, split: _, record: _ } = handoff;
        h.str(key);
        h.str(path);
        h.option(root.as_ref(), |h, root| h.str(root));
    });
    // A later round does the work again: never the machine of an earlier one.
    hash.u64(u64::from(round.unsigned_abs()));
    hash.flag(round.is_negative());
    // Only when there are any: a job with none keeps the key it had before `together`, and everything above says where
    // it ends, so the two can't give the same bytes.
    if !parts.is_empty() {
        hash.list(parts, |h, part| {
            let Part { function, workspace, prepare, argv, env, stage } = part;
            h.str(function);
            h.str(workspace);
            h.list(prepare, |h, command| h.strs(command));
            h.strs(argv);
            h.list(env, |h, (name, value)| {
                h.str(name);
                h.str(value);
            });
            h.u64(u64::from(*stage));
        });
    }
    // Only when it is named, as above. A machine that an earlier mek started compares no files, and is never taken for this.
    if let Some(tree) = tree {
        hash.str("tree");
        hash.str(tree);
    }
    format!("v2:{}", hash.finish())
}

/// Where a job's dependencies come from: only what is set, so every other job keeps the key it had.
fn hash_dependencies(hash: &mut Hash, muztazh: Option<&Crates>, built: Option<&Built>) {
    if let Some(Crates { index, repository: _ }) = muztazh {
        hash.str("muztazh");
        hash.str(index);
    }
    // A trial with a set is never taken for the job whose answer counts.
    if let Some(Built { name, image, get, put }) = built {
        hash.str("built");
        hash.str(name);
        hash.str(image);
        hash.flag(get.is_some());
        hash.flag(put.is_some());
    }
}

/// The key the version before this one computed for `spec`, which left `env` out of a pipeline's jobs (#490). It is
/// only to find the booking and the machine that version started, so that the new version stops it: a machine of the
/// old kind can't be told from one for another call with the same old key, and is never taken for this one.
///
/// Remove it once no machine of that version can still run: a job's time limit is at most the longest of
/// `commands`' limits, so one release later.
pub(crate) fn legacy_key(spec: &Spec) -> String {
    let Source::Tarball { commit, .. } = &spec.source;
    let mut key = serde_json::json!([commit, spec.workspace, spec.function, spec.argv]);
    let serde_json::Value::Array(parts) = &mut key else { return key.to_string() };
    if let Some(handoff) = &spec.handoff {
        parts.push(serde_json::json!(handoff.key));
    }
    if !spec.overlay.is_empty() || spec.env.contains_key("MEK_BOX_RUN") {
        parts.push(serde_json::json!(spec.overlay));
        parts.push(serde_json::json!(spec.env));
    }
    if let Some(packages) = &spec.packages {
        parts.push(serde_json::json!({"packages": packages}));
    }
    if spec.round > 1 {
        parts.push(serde_json::json!({"round": spec.round}));
    }
    key.to_string()
}

/// A SHA-256 over fields that each say how long they are, so that where one ends and the next begins is part of
/// what is hashed: `["ab", "c"]` and `["a", "bc"]` are different bytes, as are one field and two.
struct Hash(Context);

impl Hash {
    fn new() -> Self {
        let mut hash = Hash(Context::new(&SHA256));
        hash.str(FORMAT);
        hash
    }

    fn u64(&mut self, n: u64) {
        self.0.update(&n.to_be_bytes());
    }

    fn len(&mut self, n: usize) {
        self.u64(u64::try_from(n).unwrap_or(u64::MAX));
    }

    fn flag(&mut self, on: bool) {
        self.0.update(&[u8::from(on)]);
    }

    fn str(&mut self, text: &str) {
        self.len(text.len());
        self.0.update(text.as_bytes());
    }

    fn strs<S: AsRef<str>>(&mut self, texts: &[S]) {
        self.list(texts, |h, text| h.str(text.as_ref()));
    }

    /// A value whose serde form is its name: the enums a spec sends to the machine.
    fn json<T: serde::Serialize>(&mut self, value: &T) {
        self.str(&serde_json::to_string(value).unwrap_or_default());
    }

    /// Whether there is one, then it.
    fn option<T>(&mut self, value: Option<T>, each: impl FnOnce(&mut Self, T)) {
        self.flag(value.is_some());
        if let Some(value) = value {
            each(self, value);
        }
    }

    /// How many, then each.
    fn list<T>(&mut self, items: impl IntoIterator<Item = T, IntoIter: ExactSizeIterator>, mut each: impl FnMut(&mut Self, T)) {
        let items = items.into_iter();
        self.len(items.len());
        for item in items {
            each(self, item);
        }
    }

    fn finish(self) -> String {
        self.0.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use mek_machines::fetch::Unpack;
    use mek_machines::job::Network;

    use super::*;

    /// The key of `spec` on Fly's machines at the size a pipeline's calls use.
    fn dispatch_key(spec: &Spec) -> String {
        super::dispatch_key(spec, PLACE_FLY, Size::PERFORMANCE_8X)
    }

    /// A spec with every field at a value of its own, which a test changes one of.
    fn base() -> Spec {
        Spec {
            id: "id-1".to_owned(),
            function: "lint".to_owned(),
            source: Source::Tarball {
                url: "https://example.invalid/o/r/tarball/abc".to_owned(),
                token: "t1".to_owned(),
                commit: "abc".to_owned(),
            },
            workspace: String::new(),
            prepare: vec![vec!["rustup".to_owned(), "show".to_owned()]],
            fetch: Fetch {
                downloads: vec![Download {
                    url: "https://example.invalid/d".to_owned(),
                    sha256: "00".to_owned(),
                    to: "bin/d".to_owned(),
                    unpack: Unpack::Executable,
                }],
                cache: Some(Cache { key: "k".to_owned(), paths: vec![".cache/x".to_owned()], ..Cache::default() }),
                ..Fetch::default()
            },
            git: false,
            tree: None,
            packages: None,
            argv: vec!["cargo".to_owned(), "clippy".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 600,
            overlay: Vec::new(),
            network: Network::None,
            handoff: None,
            round: 1,
            parts: Vec::new(),
        }
    }

    fn part() -> Part {
        Part {
            function: "textLint".to_owned(),
            workspace: String::new(),
            prepare: Vec::new(),
            argv: Vec::new(),
            env: BTreeMap::new(),
            stage: 0,
        }
    }

    fn object() -> mek_machines::fetch::Object {
        mek_machines::fetch::Object { manifest: String::new(), parts: Vec::new() }
    }

    fn built(put: Option<mek_machines::fetch::Object>) -> Built {
        Built { name: "n".to_owned(), image: "i".to_owned(), get: None, put }
    }

    /// Each of these changes one field a job's answer can depend on; each must change the key.
    fn variants() -> Vec<(&'static str, Spec)> {
        let with = |f: &dyn Fn(&mut Spec)| {
            let mut spec = base();
            f(&mut spec);
            spec
        };
        let handoff = |key: &str, path: &str| Handoff {
            key: key.to_owned(),
            path: path.to_owned(),
            root: None,
            get: None,
            put: None,
            split: None,
            record: None,
        };
        vec![
            ("function", with(&|s| s.function = "docs".to_owned())),
            (
                "url",
                with(&|s| {
                    s.source = Source::Tarball {
                        url: "https://example.invalid/o/other/tarball/abc".to_owned(),
                        token: "t1".to_owned(),
                        commit: "abc".to_owned(),
                    }
                }),
            ),
            (
                "commit",
                with(&|s| {
                    s.source = Source::Tarball {
                        url: "https://example.invalid/o/r/tarball/abc".to_owned(),
                        token: "t1".to_owned(),
                        commit: "abf".to_owned(),
                    }
                }),
            ),
            ("workspace", with(&|s| s.workspace = "sub".to_owned())),
            ("prepare", with(&|s| s.prepare.push(vec!["cargo".to_owned(), "fetch".to_owned()]))),
            ("prepare words", with(&|s| s.prepare = vec![vec!["rustup".to_owned()], vec!["show".to_owned()]])),
            ("download url", with(&|s| s.fetch.downloads[0].url = "https://example.invalid/e".to_owned())),
            ("download sha", with(&|s| s.fetch.downloads[0].sha256 = "01".to_owned())),
            ("download to", with(&|s| s.fetch.downloads[0].to = "bin/e".to_owned())),
            ("download unpack", with(&|s| s.fetch.downloads[0].unpack = Unpack::Zip)),
            ("built", with(&|s| s.fetch.built = Some(built(None)))),
            ("built put", with(&|s| s.fetch.built = Some(built(Some(object()))))),
            ("no downloads", with(&|s| s.fetch.downloads.clear())),
            ("no cache", with(&|s| s.fetch.cache = None)),
            ("cache key", with(&|s| s.fetch.cache.as_mut().expect("a cache").key = "k2".to_owned())),
            ("cache paths", with(&|s| s.fetch.cache.as_mut().expect("a cache").paths.push(".cache/y".to_owned()))),
            ("cache clean", with(&|s| s.fetch.cache.as_mut().expect("a cache").clean = true)),
            ("cache crates", with(&|s| s.fetch.cache.as_mut().expect("a cache").crates = true)),
            ("muztazh", with(&|s| s.fetch.muztazh = Some(mek_machines::muztazh::Crates::at("https://example.invalid", "o/r")))),
            ("git", with(&|s| s.git = true)),
            ("tree", with(&|s| s.tree = Some("def".to_owned()))),
            ("no packages", with(&|s| s.packages = Some(Vec::new()))),
            ("packages", with(&|s| s.packages = Some(vec!["nasm".to_owned()]))),
            ("argv", with(&|s| s.argv.push("--all".to_owned()))),
            ("env", with(&|s| drop(s.env.insert("RUSTFLAGS_X".to_owned(), "1".to_owned())))),
            ("env value", with(&|s| drop(s.env.insert("A".to_owned(), "1".to_owned())))),
            ("time limit", with(&|s| s.time_limit_secs = 601)),
            ("overlay", with(&|s| s.overlay.push(OverlayFile { path: "x".to_owned(), sha256: None, mode: None }))),
            ("overlay content", with(&|s| s.overlay.push(OverlayFile { path: "x".to_owned(), sha256: Some("ab".to_owned()), mode: None }))),
            ("network", with(&|s| s.network = Network::Full)),
            ("handoff", with(&|s| s.handoff = Some(handoff("one", "a")))),
            ("handoff key", with(&|s| s.handoff = Some(handoff("two", "a")))),
            ("handoff path", with(&|s| s.handoff = Some(handoff("one", "b")))),
            ("handoff root", with(&|s| s.handoff = Some(Handoff { root: Some("/cache".to_owned()), ..handoff("one", "a") }))),
            ("round", with(&|s| s.round = 2)),
            ("first round", with(&|s| s.round = 0)),
            ("parts", with(&|s| s.parts = vec![part()])),
            ("two parts", with(&|s| s.parts = vec![part(), part()])),
            ("part function", with(&|s| s.parts = vec![Part { function: "format".to_owned(), ..part() }])),
            ("part workspace", with(&|s| s.parts = vec![Part { workspace: "sub".to_owned(), ..part() }])),
            ("part prepare", with(&|s| s.parts = vec![Part { prepare: vec![vec!["a".to_owned()]], ..part() }])),
            ("part argv", with(&|s| s.parts = vec![Part { argv: vec!["a".to_owned()], ..part() }])),
            ("part env", with(&|s| s.parts = vec![Part { env: BTreeMap::from([("A".to_owned(), "1".to_owned())]), ..part() }])),
            ("part stage", with(&|s| s.parts = vec![Part { stage: 1, ..part() }])),
        ]
    }

    #[test]
    fn calls_that_differ_in_any_field_have_different_keys() {
        let base_key = dispatch_key(&base());
        let mut seen = BTreeMap::from([(base_key.clone(), "base")]);
        for (name, spec) in variants() {
            let key = dispatch_key(&spec);
            assert_ne!(key, base_key, "{name} is part of what a job is");
            assert!(seen.insert(key, name).is_none(), "{name} has the key of {seen:?}");
        }
    }

    /// #490: two calls of one function that differ only in `env`.
    #[test]
    fn two_calls_that_differ_only_in_env_are_two_jobs() {
        let with = |value: &str| Spec { env: BTreeMap::from([("LIBSQLITE3_SYS_USE_PKG_CONFIG".to_owned(), value.to_owned())]), ..base() };
        assert_ne!(dispatch_key(&with("1")), dispatch_key(&with("0")));
        assert_ne!(dispatch_key(&with("1")), dispatch_key(&base()));
        assert_eq!(dispatch_key(&with("1")), dispatch_key(&with("1")));
    }

    /// What differs for each dispatch of the same call is not part of the key, or a restart would never find its machine.
    #[test]
    fn what_is_new_for_each_dispatch_is_left_out() {
        let mut other = base();
        other.id = "id-2".to_owned();
        let Source::Tarball { url, commit, .. } = other.source.clone();
        other.source = Source::Tarball { url, token: "t2".to_owned(), commit };
        let cache = other.fetch.cache.as_mut().expect("a cache");
        cache.part_bytes = 7;
        cache.levels.clear();
        other.handoff = None;
        assert_eq!(dispatch_key(&base()), dispatch_key(&other));
        let signed = |get: &str| Spec {
            handoff: Some(Handoff {
                key: "a".to_owned(),
                path: "p".to_owned(),
                root: None,
                get: Some(get.to_owned()),
                put: None,
                split: None,
                record: Some(get.to_owned()),
            }),
            ..base()
        };
        assert_eq!(dispatch_key(&signed("https://x/1")), dispatch_key(&signed("https://x/2")), "a new signature is the same job");
    }

    /// `test()` and `test({ on: "mac" })` are the same spec on two dispatchers that share one board: the place is in the key.
    #[test]
    fn where_a_call_runs_is_part_of_what_it_is() {
        let spec = base();
        let on = |place: &str, size: Size| super::dispatch_key(&spec, place, size);
        let fly = on(PLACE_FLY, Size::PERFORMANCE_8X);
        assert_ne!(fly, on(PLACE_RUNNER, Size::OWN));
        assert_ne!(fly, on(PLACE_RUNNER, Size::PERFORMANCE_8X), "the place alone");
        assert_ne!(fly, on(PLACE_FLY, Size::PERFORMANCE_16X), "the size alone");
        assert_eq!(fly, on(PLACE_FLY, Size::PERFORMANCE_8X));
    }

    #[test]
    fn a_key_has_no_text_of_the_call_in_it() {
        let spec = Spec { env: BTreeMap::from([("A".to_owned(), "a-value-that-is-not-for-logs".to_owned())]), ..base() };
        let key = dispatch_key(&spec);
        assert!(key.starts_with("v2:") && key.len() == 3 + 64 && key[3..].bytes().all(|b| b.is_ascii_hexdigit()), "{key}");
    }

    /// The old key was JSON; a new one never is, so no new key equals an old one.
    #[test]
    fn the_old_keys_are_unchanged_and_never_equal_a_new_one() {
        assert_eq!(legacy_key(&base()), serde_json::json!(["abc", "", "lint", ["cargo", "clippy"]]).to_string());
        for (_, spec) in variants().into_iter().chain([("base", base())]) {
            assert_ne!(legacy_key(&spec), dispatch_key(&spec));
        }
        // What the old key left out is the reason for the new one.
        let with = |value: &str| Spec { env: BTreeMap::from([("A".to_owned(), value.to_owned())]), ..base() };
        assert_eq!(legacy_key(&with("1")), legacy_key(&with("2")));
    }

    /// Property (tear-pbt): any two calls that differ have different keys, and two that don't have the same.
    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// What makes a call: small texts that are made of what a join would blur (separators, quotes, a NUL, an empty).
        const TEXTS: &[&str] = &["", "a", "b", "ab", ",", "\"", "[", "]", "\0", "\n", ":", "a,b", "[\"a\"]", "v2:"];

        #[derive(Clone, Debug, PartialEq)]
        struct Call {
            function: String,
            workspace: String,
            commit: String,
            argv: Vec<String>,
            prepare: Vec<Vec<String>>,
            env: Vec<(String, String)>,
            packages: Option<Vec<String>>,
            limit: u64,
            round: i32,
        }

        fn spec(call: &Call, token: &str) -> Spec {
            Spec {
                id: format!("id-{token}"),
                function: call.function.clone(),
                source: Source::Tarball { url: String::new(), token: token.to_owned(), commit: call.commit.clone() },
                workspace: call.workspace.clone(),
                prepare: call.prepare.clone(),
                argv: call.argv.clone(),
                env: call.env.iter().cloned().collect(),
                packages: call.packages.clone(),
                time_limit_secs: call.limit,
                round: call.round,
                fetch: Fetch::default(),
                ..base()
            }
        }

        fn m(n: u64, by: u64) -> u64 {
            n.checked_rem(by).unwrap_or(0)
        }

        /// What a call is, as a number's worth of choices: the same for the same `n`s.
        fn call(n: &[u64]) -> Call {
            let mut it = n.iter().copied().cycle();
            let mut next = move || it.next().unwrap_or(0);
            let text = |next: &mut dyn FnMut() -> u64| {
                TEXTS[usize::try_from(m(next(), u64::try_from(TEXTS.len()).unwrap_or(1))).unwrap_or(0)].to_owned()
            };
            let texts = |next: &mut dyn FnMut() -> u64| (0..m(next(), 4)).map(|_| text(next)).collect::<Vec<_>>();
            Call {
                function: text(&mut next),
                workspace: text(&mut next),
                commit: text(&mut next),
                argv: texts(&mut next),
                prepare: (0..m(next(), 3)).map(|_| texts(&mut next)).collect(),
                env: (0..m(next(), 3)).map(|_| (text(&mut next), text(&mut next))).collect(),
                packages: (m(next(), 2) == 0).then(|| texts(&mut next)),
                limit: m(next(), 3),
                round: i32::try_from(m(next(), 3)).unwrap_or(0),
            }
        }

        fn same(a: &Call, b: &Call) -> bool {
            // The env of a spec is a map: the last of a name wins.
            let map = |c: &Call| c.env.iter().cloned().collect::<BTreeMap<_, _>>();
            (&a.function, &a.workspace, &a.commit, &a.argv, &a.prepare, &a.packages, a.limit, a.round)
                == (&b.function, &b.workspace, &b.commit, &b.argv, &b.prepare, &b.packages, b.limit, b.round)
                && map(a) == map(b)
        }

        #[test]
        fn different_calls_give_different_keys() {
            let choices = || gens::vec(gens::u64_range(0..=u64::MAX), 0..=24);
            property((choices(), choices()), |_cx, (a, b): (Vec<u64>, Vec<u64>)| {
                let (a, b) = (call(&a), call(&b));
                let (ka, kb) = (dispatch_key(&spec(&a, "t1")), dispatch_key(&spec(&b, "t2")));
                prop_assert_eq!(same(&a, &b), ka == kb, "{a:?} and {b:?}");
            })
            .check();
        }

        /// The ways to blur two fields into one: move a character, or a whole field, across the boundary between two.
        #[test]
        fn moving_text_across_a_boundary_changes_the_key() {
            property((gens::vec(gens::u64_range(0..=u64::MAX), 1..=24), gens::u64_range(0..=u64::MAX)), |_cx, (n, at): (Vec<u64>, u64)| {
                let a = call(&n);
                let mut b = a.clone();
                // Join two adjacent words of argv, or split one in two, with no change to the text they spell.
                let i = usize::try_from(at % 8).unwrap_or(0);
                if i + 1 < b.argv.len() {
                    let tail = b.argv.remove(i + 1);
                    b.argv[i].push_str(&tail);
                } else if let Some(word) = b.argv.get(i).filter(|w| w.len() > 1).cloned() {
                    b.argv[i] = word[..1].to_owned();
                    b.argv.insert(i + 1, word[1..].to_owned());
                } else {
                    return;
                }
                prop_assert!(dispatch_key(&spec(&a, "t")) != dispatch_key(&spec(&b, "t")), "{a:?} and {b:?}");
            })
            .check();
        }
    }
}
