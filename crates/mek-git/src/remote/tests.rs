//! Publish and hydrate with real git, a bucket in memory and the manifest in memory.

use super::*;
use crate::fake::{FakeS3, Fault};
use crate::manifest::{MemManifest, PackIndex};
use mek_core::clock::{Fake, System};
use mek_testkit::Scratch;

fn work(dir: &Path, args: &[&str]) -> String {
    let mut command = crate::git(&dir.join(".git"));
    command.arg("--work-tree").arg(dir).args(args);
    command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
    command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
    String::from_utf8_lossy(&crate::run("test", &mut command).expect("git in the source").stdout).trim().to_owned()
}

/// A source repository, a bucket, a manifest, and machines that mirror the one through the others.
struct World {
    scratch: Scratch,
    s3: Arc<FakeS3>,
    manifest: Arc<MemManifest>,
    clock: SharedClock,
    commits: std::cell::Cell<u32>,
}

fn name() -> Name {
    Name::parse("tinkworks/mek").expect("a name")
}

impl World {
    fn new(tag: &str) -> World {
        let scratch = Scratch::new(tag);
        let source = scratch.join("source");
        std::fs::create_dir(&source).expect("dir");
        work(&source, &["init", "--quiet", "--initial-branch=main"]);
        let clock: SharedClock = Arc::new(Fake::at_unix(1_797_642_000));
        let s3 = Arc::new(FakeS3::new(clock.clone()));
        let world = World { scratch, s3, manifest: Arc::default(), clock, commits: std::cell::Cell::new(0) };
        world.commit(10);
        world
    }

    fn source(&self) -> PathBuf {
        self.scratch.join("source")
    }

    /// A commit of a file of about `bytes` bytes that don't compress.
    fn commit(&self, bytes: usize) -> String {
        let n = self.commits.get().saturating_add(1);
        self.commits.set(n);
        let mut state = u64::from(n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let content: Vec<u8> = (0..bytes)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        std::fs::write(self.source().join(format!("f{n}")), content).expect("write");
        work(&self.source(), &["add", "-A"]);
        work(&self.source(), &["commit", "--quiet", "-m", &n.to_string()]);
        work(&self.source(), &["rev-parse", "HEAD"])
    }

    /// A machine with a disk of its own.
    fn machine(&self, disk: &str) -> Remote {
        let store = Store::new(self.scratch.join(disk));
        Remote::new(store, self.s3.bucket(), self.s3.clone(), self.manifest.clone(), self.clock.clone())
    }

    fn fetch(&self, machine: &Remote) {
        machine.store().fetch(&System, &name(), self.source().to_str().expect("UTF-8"), None).expect("fetch");
    }

    /// What `mek serve` does on a push.
    async fn mirror(&self, machine: &Remote) -> Published {
        let session = machine.begin(&name()).await;
        self.fetch(machine);
        session.publish().await.expect("publish")
    }

    async fn row(&self) -> Row {
        self.manifest.read("tinkworks/mek").await.expect("read").expect("a row")
    }

    /// An empty machine fills itself and has exactly the row, and git finds nothing wrong.
    async fn hydrates(&self, disk: &str) -> Remote {
        let machine = self.machine(disk);
        drop(machine.begin(&name()).await);
        assert!(machine.store().exists(&name()), "a mirror");
        assert_eq!(machine.store().refs(&name()).expect("refs"), self.row().await.refs);
        let path = machine.store().path(&name());
        crate::run("fsck", crate::git(&path).args(["fsck", "--full", "--no-dangling"])).expect("whole");
        machine
    }

    fn stored(&self, row: &Row) {
        for pack in &row.packs {
            let body = self.s3.get(&key(&name(), &pack.sha256)).expect("stored before the row names it");
            assert_eq!((u64::try_from(body.len()).ok(), sha256(&body)), (Some(pack.size), pack.sha256.clone()));
        }
    }
}

#[tokio::test]
async fn a_publish_fills_an_empty_machine_and_later_ones_add_only_what_is_new() {
    let world = World::new("remote-publish");
    let a = world.machine("a");
    assert!(matches!(world.mirror(&a).await, Published::Stored { generation: 1, packs: 1, .. }));
    let first = world.row().await;
    world.stored(&first);
    assert_eq!(world.mirror(&a).await, Published::Unchanged);
    assert_eq!(world.s3.requests().len(), 2, "the pack and its index, and nothing new");

    let b = world.hydrates("b").await;
    assert_eq!(world.s3.requests().iter().filter(|(m, _)| *m == "GET").count(), 2);
    drop(b.begin(&name()).await);
    assert_eq!(world.s3.requests().len(), 4, "a mirror at the row's generation downloads nothing");

    world.commit(20_000);
    work(&world.source(), &["tag", "-a", "v1", "-m", "v1"]);
    work(&world.source(), &["branch", "topic"]);
    let Published::Stored { generation: 2, packs: 2, bytes } = world.mirror(&a).await else { panic!("published") };
    assert!(bytes > 20_000 && bytes < 22_000, "only what is new: {bytes}");
    let second = world.row().await;
    assert_eq!(second.packs[0], first.packs[0]);
    world.stored(&second);

    // B catches up: one more pack. Then a deleted branch and a rewind, which add no objects.
    drop(b.begin(&name()).await);
    assert_eq!(world.s3.requests().iter().filter(|(m, _)| *m == "GET").count(), 4);
    assert_eq!(b.store().refs(&name()).expect("refs"), second.refs);
    work(&world.source(), &["branch", "-D", "topic"]);
    work(&world.source(), &["reset", "--quiet", "--hard", "HEAD~1"]);
    assert!(matches!(world.mirror(&a).await, Published::Stored { generation: 3, packs: 2, bytes: 0 }));
    drop(b.begin(&name()).await);
    assert_eq!(b.store().refs(&name()).expect("refs"), world.row().await.refs);
    world.hydrates("c").await;
}

/// A mirror filled from the bucket has what the packs of earlier pushes brought along, and serves none of it.
#[tokio::test]
async fn a_filled_mirror_serves_only_what_its_refs_reach() {
    use crate::serve::tests::gives;
    let world = World::new("remote-unreached");
    let a = world.machine("a");
    let first = work(&world.source(), &["rev-parse", "HEAD"]);
    let gone = world.commit(10);
    world.mirror(&a).await;
    work(&world.source(), &["reset", "--quiet", "--hard", "HEAD~1"]);
    let main = world.commit(10);
    world.mirror(&a).await;
    let b = world.hydrates("b").await;
    assert!(b.store().has(&name(), &[&gone]).expect("has"), "the packs bring it along");
    for (id, given) in [(&first, true), (&main, true), (&gone, false)] {
        assert_eq!(gives(b.store(), &name(), id).await, given, "{id}");
    }
    // The same after a mirror that was there catches up: `a` moves the branch back once more.
    work(&world.source(), &["reset", "--quiet", "--hard", &first]);
    world.mirror(&a).await;
    drop(b.begin(&name()).await);
    assert!(!gives(b.store(), &name(), &main).await && gives(b.store(), &name(), &first).await);
}

#[tokio::test]
async fn packs_are_cut_and_compacted_and_the_old_ones_stay() {
    let world = World::new("remote-compact");
    let a = world.machine("a").with_limits(1 << 20, 3);
    for _ in 0..3 {
        world.commit(700_000);
    }
    let Published::Stored { packs, .. } = world.mirror(&a).await else { panic!("published") };
    assert!(packs >= 2, "cut at 1 MiB: {packs}");
    // A repository bigger than the limit's worth of packs isn't packed again at every push.
    let full = world.row().await.packs.len();
    let mut old = world.row().await;
    let row = loop {
        world.commit(100);
        world.mirror(&a).await;
        let row = world.row().await;
        world.stored(&row);
        if row.packs.len() < old.packs.len() {
            break row;
        }
        assert_eq!(row.packs.len(), old.packs.len() + 1, "one more pack");
        assert!(row.packs.len() < full + 8, "packed again");
        old = row;
    };
    assert!(old.packs.len() > full, "small packs gathered first");
    assert!(old.packs.iter().all(|p| world.s3.get(&key(&name(), &p.sha256)).is_some()), "a reader of an older row finds its packs");
    assert!(row.packs.len() <= full + 1);
    world.hydrates("b").await;
}

#[tokio::test]
async fn a_failed_upload_leaves_the_row_and_the_next_publish_stores_it() {
    let world = World::new("remote-torn");
    let a = world.machine("a");
    for fault in [Fault::Cut, Fault::Torn, Fault::Status(500)] {
        world.s3.fail("PUT", fault, SENDS);
        let session = a.begin(&name()).await;
        world.fetch(&a);
        let error = session.publish().await.expect_err("no upload");
        assert!(!error.to_string().contains("X-Amz"), "no signed URL in {error}");
        assert_eq!(world.manifest.read("tinkworks/mek").await.expect("read"), None, "{fault:?}");
        assert!(!a.store().path(&name()).join("mek-publish").exists(), "nothing left behind");
    }
    // One that fails once is sent again.
    world.s3.fail("PUT", Fault::Torn, 1);
    assert!(matches!(world.mirror(&a).await, Published::Stored { generation: 1, .. }));
    world.stored(&world.row().await);
    // A refusal isn't sent again: the pack is only asked for, in case it is there already.
    world.commit(10);
    world.s3.fail("PUT", Fault::Status(403), 1);
    let before = world.s3.requests().len();
    let session = a.begin(&name()).await;
    world.fetch(&a);
    session.publish().await.expect_err("refused");
    let asked: Vec<&str> = world.s3.requests()[before..].iter().map(|(method, _)| *method).collect();
    // The pack's index goes beside it: the refusal and the look are the pack's.
    assert_eq!(asked.iter().filter(|method| **method == "GET").count(), 1, "{asked:?}");
}

#[tokio::test]
async fn a_pack_a_locked_bucket_already_holds_is_stored() {
    let world = World::new("remote-locked");
    let a = world.machine("a");
    // The first publish uploads, and is cut off before the row: the same pack comes again.
    world.mirror(&a).await;
    let row = world.row().await;
    let fresh = Arc::new(MemManifest::default());
    let store = Store::new(world.scratch.join("a"));
    let b = Remote::new(store, world.s3.bucket(), world.s3.clone(), fresh.clone(), world.clock.clone());
    world.s3.fail("PUT", Fault::Status(409), 1);
    assert!(matches!(world.mirror(&b).await, Published::Stored { .. }));
    assert_eq!(fresh.read("tinkworks/mek").await.expect("read").map(|r| r.packs), Some(row.packs));
}

#[tokio::test]
async fn a_failed_download_is_never_a_mirror() {
    let world = World::new("remote-download");
    let a = world.machine("a");
    world.mirror(&a).await;
    world.commit(10);
    world.mirror(&a).await;
    let b = world.machine("b");
    let nothing_left = || {
        assert!(!b.store().exists(&name()), "no mirror");
        assert!(!b.store().path(&name()).exists() && !b.store().staging(&name()).exists(), "nothing left behind");
    };
    for fault in [Fault::Cut, Fault::Status(503)] {
        world.s3.fail("GET", fault, SENDS);
        drop(b.begin(&name()).await);
        nothing_left();
    }
    // The first pack arrives, the second doesn't.
    let second = key(&name(), &world.row().await.packs[1].sha256);
    let body = world.s3.get(&second);
    world.s3.set(&second, None);
    drop(b.begin(&name()).await);
    nothing_left();
    world.s3.set(&second, body);
    // What a mek that was killed halfway left.
    std::fs::create_dir_all(b.store().staging(&name()).join("objects")).expect("dir");
    drop(b.begin(&name()).await);
    assert!(b.store().exists(&name()));
    assert!(!b.store().staging(&name()).exists());
}

#[tokio::test]
async fn a_missing_or_wrong_pack_is_fetched_from_the_remote_and_published_anew() {
    let world = World::new("remote-corrupt");
    let a = world.machine("a");
    world.mirror(&a).await;
    for (disk, broken) in [("b", Some(Bytes::from_static(b"PACKnot"))), ("c", None)] {
        let row = world.row().await;
        let at = key(&name(), &row.packs[0].sha256);
        world.s3.set(&at, broken.clone());
        let machine = world.machine(disk);
        let session = machine.begin(&name()).await;
        assert!(!machine.store().exists(&name()));
        world.fetch(&machine);
        // The same refs as the row's, and still published: the row's packs are at fault.
        let Published::Stored { generation, packs: 1, .. } = session.publish().await.expect("publish") else { panic!("{disk}") };
        assert_eq!(generation, row.generation + 1);
        world.stored(&world.row().await);
        world.hydrates(&format!("{disk}-after")).await;
    }
}

#[tokio::test]
async fn the_loser_of_a_swap_fetches_again_and_never_puts_older_refs_back() {
    let world = World::new("remote-race");
    let (a, b) = (world.machine("a"), world.machine("b"));
    world.mirror(&a).await;
    // B reads the row and fetches, then A sees a newer push and publishes first.
    let slow = b.begin(&name()).await;
    world.fetch(&b);
    let newer = world.commit(10);
    assert!(matches!(world.mirror(&a).await, Published::Stored { generation: 2, .. }));
    let row = world.row().await;
    // B has something to say (a tag only it was told of), and is too late.
    work(&world.source(), &["tag", "v2"]);
    world.fetch(&b);
    assert_eq!(slow.publish().await.expect("publish"), Published::Lost);
    assert_eq!(world.row().await, row);
    assert!(matches!(world.mirror(&b).await, Published::Stored { generation: 3, .. }));
    let row = world.row().await;
    assert!(row.refs.iter().any(|r| r.name == "refs/heads/main" && r.object == newer));
    world.hydrates("c").await;
}

#[tokio::test]
async fn without_a_manifest_nothing_is_written() {
    struct Down;
    impl Manifest for Down {
        fn read<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<Row>, ManifestError>> {
            Box::pin(std::future::ready(Err(ManifestError::Store("down".to_owned()))))
        }
        fn swap<'a>(&'a self, _: &'a str, _: Option<u64>, _: &'a Row) -> BoxFut<'a, Result<bool, ManifestError>> {
            Box::pin(std::future::ready(Err(ManifestError::Store("down".to_owned()))))
        }
        fn set_indexes<'a>(&'a self, _: &'a str, _: u64, _: &'a [PackIndex]) -> BoxFut<'a, Result<bool, ManifestError>> {
            Box::pin(std::future::ready(Err(ManifestError::Store("down".to_owned()))))
        }
    }
    let world = World::new("remote-down");
    let store = Store::new(world.scratch.join("a"));
    let a = Remote::new(store, world.s3.bucket(), world.s3.clone(), Arc::new(Down), world.clock.clone());
    assert_eq!(world.mirror(&a).await, Published::Skipped);
    assert_eq!(world.s3.requests(), Vec::new());
}

mod model {
    //! Two writers over one manifest, their fetches and publishes interleaved with pushes.

    use super::*;
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    /// How many commits of the source's one line `commit` has.
    fn age(world: &World, row: &Row) -> u32 {
        let main = row.refs.iter().find(|r| r.name == "refs/heads/main").expect("main");
        work(&world.source(), &["rev-list", "--count", &main.object]).parse().expect("a count")
    }

    async fn run(steps: &[u64]) -> Result<(), String> {
        let world = World::new("remote-model");
        let machines = [world.machine("a").with_limits(PACK_SIZE, 3), world.machine("b").with_limits(PACK_SIZE, 3)];
        let mut open: [Option<Session<'_>>; 2] = [None, None];
        let mut last = (0, 0);
        for step in steps {
            let writer = usize::from(step % 3 == 2);
            if step % 3 == 0 {
                world.commit(10);
                continue;
            }
            if let Some(session) = open[writer].take() {
                let before = world.manifest.read("tinkworks/mek").await.map_err(|e| e.to_string())?;
                let base = match &session.base {
                    Base::Read(row) => row.as_ref().map(|r| r.generation),
                    Base::Unread => None,
                };
                let done = session.publish().await.map_err(|e| e.to_string())?;
                let stale = before.as_ref().map(|r| r.generation) != base;
                if matches!(done, Published::Stored { .. }) && stale {
                    return Err(format!("a stale writer stored: {done:?}"));
                }
            } else {
                let session = machines[writer].begin(&name()).await;
                world.fetch(&machines[writer]);
                open[writer] = Some(session);
            }
            let Some(row) = world.manifest.read("tinkworks/mek").await.map_err(|e| e.to_string())? else { continue };
            let now = (row.generation, age(&world, &row));
            if now.0 < last.0 || now.1 < last.1 {
                return Err(format!("the row went back: {last:?} then {now:?}"));
            }
            last = now;
            world.stored(&row);
        }
        drop(open);
        if last.0 > 0 {
            world.hydrates("fresh").await;
        }
        Ok(())
    }

    #[test]
    fn two_writers_never_move_the_row_back_and_it_always_hydrates() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("a runtime");
        property(gens::vec(gens::u64_range(0..=8), 0..=14), |_cx, steps: Vec<u64>| {
            let ran = runtime.block_on(run(&steps));
            prop_assert!(ran.is_ok(), "{steps:?}: {ran:?}");
        })
        .runs(12)
        // Each step is a few git processes: seconds on a loaded machine.
        .slow_case_ms(None)
        .check();
    }
}

#[test]
fn the_git_bucket_takes_the_caches_key_and_never_its_bucket() {
    let cache = [
        ("MEK_CACHE_ENDPOINT", "https://acct.r2.cloudflarestorage.com"),
        ("MEK_CACHE_BUCKET", "mek-cache"),
        ("MEK_CACHE_KEY_ID", "id"),
        ("MEK_CACHE_SECRET", "s3cret"),
    ];
    let env =
        |more: &'static [(&str, &str)]| move |name: &str| more.iter().chain(&cache).find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned());
    assert_eq!(bucket_from_env(env(&[])).err(), Some("MEK_GIT_BUCKET"), "never the cache's by default");
    let bucket = bucket_from_env(env(&[("MEK_GIT_BUCKET", "mek-git")])).expect("a bucket");
    assert_eq!((bucket.bucket.as_str(), bucket.key_id.as_str(), bucket.region.as_str()), ("mek-git", "id", "auto"));
    assert!(!format!("{bucket:?}").contains("s3cret"));
    let own = bucket_from_env(env(&[("MEK_GIT_BUCKET", "g"), ("MEK_GIT_KEY_ID", "other"), ("MEK_GIT_REGION", "weur")])).expect("own");
    assert_eq!((own.key_id.as_str(), own.region.as_str()), ("other", "weur"));
    assert_eq!(bucket_from_env(env(&[("MEK_GIT_BUCKET", "mek-cache")])).err(), Some("MEK_GIT_BUCKET"));
    assert_eq!(bucket_from_env(env(&[("MEK_GIT_BUCKET", "A b")])).err(), Some("MEK_GIT_BUCKET"));
    assert_eq!(bucket_from_env(env(&[("MEK_GIT_BUCKET", "g"), ("MEK_GIT_ENDPOINT", "http://x")])).err(), Some("MEK_GIT_ENDPOINT"));
    let alone = |name: &str| (name == "MEK_GIT_BUCKET").then(|| "g".to_owned());
    assert_eq!(bucket_from_env(alone).err(), Some("MEK_GIT_ENDPOINT"));
}

/// The one pack's stored index in `row`, as its key.
fn stored_key(row: &Row) -> String {
    assert_eq!(row.indexes.len(), row.packs.len(), "an index for each pack");
    index_key(&name(), &row.indexes[0].sha256)
}

/// An empty machine fills itself from `row`: what it did.
async fn fills(world: &World, disk: &str, row: &Row) -> (Hydrated, Vec<String>) {
    let machine = world.machine(disk);
    let done = machine.hydrate(&name(), row).await.expect("hydrate").expect("filled");
    let path = machine.store().path(&name());
    crate::run("fsck", crate::git(&path).args(["fsck", "--full", "--no-dangling"])).expect("whole");
    done
}

#[tokio::test]
async fn a_packs_index_is_stored_beside_it_and_used_to_fill() {
    let world = World::new("remote-index");
    let a = world.machine("a");
    world.mirror(&a).await;
    let row = world.row().await;
    let body = world.s3.get(&stored_key(&row)).expect("stored before the row names it");
    assert!(matches(&body, row.indexes[0].size, &row.indexes[0].sha256));
    let (done, unused) = fills(&world, "b", &row).await;
    assert_eq!((done.packs, done.reused, unused), (1, 1, Vec::new()));
}

#[tokio::test]
async fn a_missing_or_wrong_index_is_built_and_stored_again() {
    let world = World::new("remote-index-bad");
    let a = world.machine("a");
    world.mirror(&a).await;
    let row = world.row().await;
    let at = stored_key(&row);
    let good = world.s3.get(&at).expect("an index");
    let changed = with_another_id(&good);
    // One the row itself records, so that only the check of what the refs reach can tell.
    let mut recorded = row.clone();
    recorded.indexes[0].sha256 = sha256(&changed);
    for (disk, row, body) in [
        ("missing", &row, None),
        ("wrong", &row, Some(changed.clone())),
        ("short", &row, Some(good.slice(..100))),
        ("recorded", &recorded, Some(changed)),
    ] {
        let at = index_key(&name(), &row.indexes[0].sha256);
        world.s3.set(&at, body);
        let (done, unused) = fills(&world, disk, row).await;
        assert_eq!((done.reused, unused), (0, vec![row.packs[0].sha256.clone()]), "{disk}");
    }
    world.s3.set(&at, None);
    let b = world.machine("b");
    world.mirror(&b).await;
    assert_eq!(world.row().await, row, "the same row");
    assert_eq!(world.s3.get(&at), Some(good), "the index is there again");
}

/// A row as a mek that stores no indexes left it.
#[tokio::test]
async fn a_row_without_indexes_gets_them_from_the_machine_that_built_them() {
    let world = World::new("remote-index-old");
    let a = world.machine("a");
    world.mirror(&a).await;
    let full = world.row().await;
    assert!(world.manifest.set_indexes("tinkworks/mek", 1, &[]).await.expect("set"));
    let b = world.machine("b");
    assert_eq!(world.mirror(&b).await, Published::Unchanged);
    assert_eq!(world.row().await, full);
    // And with something new to publish.
    assert!(world.manifest.set_indexes("tinkworks/mek", 1, &[]).await.expect("set"));
    let c = world.machine("c");
    world.commit(10);
    assert!(matches!(world.mirror(&c).await, Published::Stored { generation: 2, packs: 2, .. }));
    let row = world.row().await;
    assert_eq!(row.indexes.len(), 2);
    assert_eq!(fills(&world, "d", &row).await.0.reused, 2);
}

/// A whole index that names another object than the pack holds: its own checksum is right.
fn with_another_id(index: &[u8]) -> Bytes {
    let mut body = index.split_at(index.len().saturating_sub(20)).0.to_vec();
    // The first object's id, past the header and the fan-out table.
    body[1032] ^= 1;
    let own = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &body);
    body.extend_from_slice(own.as_ref());
    Bytes::from(body)
}

/// The fill at boot takes a session and drops it: a later one stores the index it couldn't use.
#[tokio::test]
async fn an_index_the_boot_fill_couldnt_use_is_stored_by_a_later_session() {
    let world = World::new("remote-index-later");
    let a = world.machine("a");
    world.mirror(&a).await;
    let row = world.row().await;
    let at = stored_key(&row);
    let good = world.s3.get(&at).expect("an index");
    // Damaged where it is stored, and gone.
    for (disk, body) in [("damaged", Some(good.slice(..100))), ("gone", None)] {
        world.s3.set(&at, body);
        let b = world.machine(disk);
        drop(b.begin(&name()).await);
        assert_eq!(world.row().await.indexes, Vec::new(), "{disk}: forgotten");
        assert_eq!(world.mirror(&b).await, Published::Unchanged);
        assert_eq!(world.row().await, row, "{disk}");
        assert_eq!(world.s3.get(&at), Some(good.clone()), "{disk}: stored again");
    }
    // A wrong one that the row records.
    let wrong = with_another_id(&good);
    let recorded = PackIndex { sha256: sha256(&wrong), ..row.indexes[0].clone() };
    world.s3.set(&index_key(&name(), &recorded.sha256), Some(wrong));
    assert!(world.manifest.set_indexes("tinkworks/mek", row.generation, &[recorded]).await.expect("set"));
    let c = world.machine("c");
    drop(c.begin(&name()).await);
    assert_eq!(world.mirror(&c).await, Published::Unchanged);
    assert_eq!(world.row().await, row, "the right one is recorded");
}

#[tokio::test]
async fn an_index_that_isnt_whole_is_never_stored() {
    let world = World::new("remote-index-local");
    let a = world.machine("a");
    world.mirror(&a).await;
    let row = world.row().await;
    let b = world.hydrates("b").await;
    assert!(world.manifest.set_indexes("tinkworks/mek", row.generation, &[]).await.expect("set"));
    let file = b.store().path(&name()).join("objects").join("pack").join(format!("pack-{}.idx", row.packs[0].sha256));
    let mut body = std::fs::read(&file).expect("an index");
    body[1032] ^= 1;
    std::fs::remove_file(&file).expect("remove");
    std::fs::write(&file, body).expect("write");
    let before = world.s3.requests().len();
    b.store_missing_indexes(&name(), &world.row().await).await;
    assert_eq!(world.s3.requests().len(), before, "nothing is sent");
    assert_eq!(world.row().await.indexes, Vec::new());
}

/// A bucket that never answers for an index.
struct Stalled(Arc<FakeS3>);

impl Transport for Stalled {
    fn send<'a>(&'a self, method: &'static str, url: &'a str, body: Option<Bytes>) -> BoxFut<'a, Result<(u16, Bytes), String>> {
        if url.split('?').next().is_some_and(|path| std::path::Path::new(path).extension().is_some_and(|e| e == "idx")) {
            return Box::pin(std::future::pending());
        }
        self.0.send(method, url, body)
    }
}

#[tokio::test]
async fn a_stalled_index_transfer_is_given_up_and_the_pack_goes_on() {
    let world = World::new("remote-index-stalled");
    let stalled = |disk: &str| {
        let transport = Arc::new(Stalled(world.s3.clone()));
        let store = Store::new(world.scratch.join(disk));
        Remote::new(store, world.s3.bucket(), transport, world.manifest.clone(), world.clock.clone()).with_index_limit(Duration::ZERO)
    };
    let a = stalled("a");
    assert!(matches!(world.mirror(&a).await, Published::Stored { .. }));
    assert_eq!(world.row().await.indexes, Vec::new(), "the upload is given up");
    // A machine that fills itself builds the index, and stores it.
    assert_eq!(world.mirror(&world.machine("b")).await, Published::Unchanged);
    assert_eq!(world.row().await.indexes.len(), 1);
    let d = stalled("d");
    drop(d.begin(&name()).await);
    assert!(d.store().exists(&name()), "filled, with the index built");
}
