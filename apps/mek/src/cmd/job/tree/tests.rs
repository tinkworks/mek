use super::*;

/// git itself, in `dir` of `scratch`, with no configuration but the repository's.
#[expect(clippy::disallowed_methods, reason = "git itself is what the ids are checked against")]
fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let mut git = std::process::Command::new("git");
    git.arg("-C").arg(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").env("HOME", dir);
    for name in ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL"] {
        git.env(name, "t@example.invalid");
    }
    let out = git.output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

fn said(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args)).expect("text").trim().to_owned()
}

/// Names that a tree orders in another way than their text: a directory counts as if it ended in `/`.
const NAMES: [&str; 12] = ["a", "b-c", "b/c", "b/d/e", "b/d-e", "b/d.e/f", "b/d/f/g/h", "b0", "b.c", "\u{e9}/\u{e9}", "z z/new\nline", "Z"];

#[test]
fn the_id_is_gits_own_for_any_names_and_contents() {
    let scratch = mek_testkit::Scratch::new("tree-id");
    let dir = scratch.path();
    git(dir, &["init", "-q"]);
    for (n, name) in NAMES.iter().enumerate() {
        let at = dir.join(name);
        std::fs::create_dir_all(at.parent().expect("a directory")).expect("made");
        // None, few, and more bytes than a read takes.
        std::fs::write(&at, vec![b'x'; n.saturating_mul(60_000)]).expect("written");
    }
    for n in 0..200 {
        std::fs::write(dir.join(format!("b/{n}")), format!("{n}")).expect("written");
    }
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "one"]);
    let tree = said(dir, &["rev-parse", "HEAD^{tree}"]);
    std::fs::create_dir_all(dir.join("empty/empty")).expect("nothing to git");
    assert!(is(dir, &tree).expect("read"));

    let listing = git(dir, &["ls-tree", "-r", "-z", "--full-tree", "HEAD"]);
    assert_eq!(commits(&listing, &tree, Some(&tree)).expect("the same").len(), 212);
    assert!(commits(&listing, &tree, Some(&"1".repeat(40))).is_err(), "not the tree that mek asked for");
    let short = listing.get(listing.iter().position(|b| *b == 0).expect("a line").saturating_add(1)..).expect("the rest");
    assert!(commits(short, &tree, None).is_err(), "a file is missing from the list");
    std::fs::write(dir.join("more"), "").expect("written");
    assert!(!is(dir, &tree).expect("read"));
    assert!(is(dir, "HEAD").is_err());
}

#[test]
fn an_empty_tree_and_an_old_mode_have_gits_ids() {
    assert_eq!(hex(&root(&Listing::new())), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    assert_eq!(hex(&of_bytes("blob", b"")), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    assert_eq!(id("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"), Some(of_bytes("blob", b"")));
    for not in ["", "e6", "HEAD", "g69de29bb2d1d6434b8b29ae775ad8c2e48c5391", "e69de29bb2d1d6434b8b29ae775ad8c2e48c53911"] {
        assert_eq!(id(not), None, "{not}");
    }
    let listing = listed(format!("100664 blob {}\ta\0", hex(&of_bytes("blob", b""))).as_bytes()).expect("a list");
    let on = |mode| Listing::from([(b"a".to_vec(), Entry { mode, id: of_bytes("blob", b"") })]);
    assert_eq!((differ(&listing, &on(FILE)).len(), differ(&listing, &on(EXECUTABLE)).len()), (0, 1));
    assert_ne!(root(&listing), root(&on(FILE)), "the tree's own id has the mode it was made with");
}

/// What is known of a file is used only while it hasn't changed.
#[test]
#[cfg(unix)]
#[expect(clippy::disallowed_methods, reason = "the file system's own clock has to pass, which no fake moves")]
fn a_known_file_that_changed_is_read_again() {
    let scratch = mek_testkit::Scratch::new("tree-known");
    let (src, git_dir) = (scratch.path().join("src"), scratch.path().join("git"));
    for dir in [&src, &git_dir] {
        std::fs::create_dir_all(dir).expect("made");
    }
    for name in ["same", "changed"] {
        std::fs::write(src.join(name), "one").expect("written");
    }
    let files = on_disk(&src, &Known::default()).expect("read");
    // Just written: a change in the same tick of the clock wouldn't show, so nothing is known yet.
    let stamp = |name: &str| Stamp::of(&std::fs::symlink_metadata(src.join(name)).expect("there"));
    let now = stamp("same");
    assert!(!now.is_past(&now));
    assert!(now.is_past(&Stamp { changed: (now.changed.0.saturating_add(1), now.changed.1), ..now }) || now.changed.1 == 0);
    let recorded = || {
        Known::record(&git_dir, &src, &files).expect("recorded");
        (Known::of(&git_dir).0.len() == 2).then_some(())
    };
    let (clock, budget) = (mek_core::clock::System, mek_core::wait::Budget::TEST);
    mek_core::wait::until_blocking(&clock, std::thread::sleep, "the clock to pass the files' time", budget, recorded).expect("known");

    let wrong = Known(Known::of(&git_dir).0.into_iter().map(|(path, (stamp, _))| (path, (stamp, [7; 20]))).collect());
    assert!(on_disk(&src, &wrong).expect("read").values().all(|e| e.id == [7; 20]), "not read, as its stamp is the same");
    let time = std::fs::metadata(src.join("changed")).and_then(|m| m.modified()).expect("its time");
    std::fs::write(src.join("changed"), "two").expect("written");
    std::fs::File::options().write(true).open(src.join("changed")).and_then(|f| f.set_modified(time)).expect("its time set back");
    let found = on_disk(&src, &wrong).expect("read");
    assert_eq!(found.get(b"changed".as_slice()).map(|e| e.id), Some(of_bytes("blob", b"two")));
    Known::forget(&git_dir).expect("forgotten");
    assert!(Known::of(&git_dir).0.is_empty());
}

/// Files that git can't make the commit's end the job for good, and say which they are.
#[test]
fn files_that_stay_different_are_an_error_of_their_own() {
    let scratch = mek_testkit::Scratch::new("tree-stays");
    let src = scratch.path().join("src");
    std::fs::create_dir_all(src.join(OURS)).expect("made");
    std::fs::write(src.join("a"), "a").expect("written");
    let want = Listing::from([(b"b".to_vec(), Entry { mode: FILE, id: of_bytes("blob", b"b") })]);
    let why = put_right(&src, &want, &Known::default(), || Ok(())).expect_err("nothing wrote `b`").context("more");
    assert_eq!(why.downcast_ref::<NotTheCommits>().expect("its kind").to_string(), "couldn't check: the files aren't the commit's: b");
    assert!(!src.join("a").exists() && src.join(OURS).exists());
    let again = || Ok(std::fs::write(src.join("b"), "b")?);
    put_right(&src, &want, &Known::default(), again).expect("written again");
    let paths: Vec<Vec<u8>> = (0..9).map(|n| format!("p{n}\n").into_bytes()).collect();
    assert_eq!(few(&paths.iter().map(Vec::as_slice).collect::<Vec<_>>()), "p0\\n, p1\\n, p2\\n, p3\\n, p4\\n, and 4 more");
}

/// Compares the files in `MEK_TREE_DIR` with the tree `MEK_TREE_ID`, for a person: how long it took, and whether they match.
#[test]
#[ignore = "for a repository on this computer: MEK_TREE_DIR, MEK_TREE_ID"]
fn a_directory_against_a_tree() {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
    let (dir, tree) = (var("MEK_TREE_DIR"), var("MEK_TREE_ID"));
    for _ in 0..3 {
        let began = std::time::Instant::now();
        let files = on_disk(Path::new(&dir), &Known::default()).expect("read");
        println!("compared {} entries in {} ms: {}", files.len(), began.elapsed().as_millis(), hex(&root(&files)) == tree);
    }
}
