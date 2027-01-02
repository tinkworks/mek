//! The files of the commits that runs look at, one place for all of this mek's runs. A run takes a tree when it reads it
//! and keeps none: runs wait for their turn (`turns.rs`) and for machines, and many wait at once. A tree that is no longer
//! here is listed again.

use crate::mirrored::Mirror;
use mek_core::clock::lock;
use mek_runs::Kind;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// The files of a commit, shared by whoever reads them now.
pub(crate) type Tree = Arc<Listing>;

/// One file, symbolic link or submodule of a commit: where it is, what it is, and its blob's id (a submodule's commit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TreeEntry<'a> {
    pub(crate) path: &'a str,
    pub(crate) kind: Kind,
    pub(crate) sha: &'a str,
}

/// The entries of a tree, in two pieces of memory however many they are: what is freed in many small pieces, by another
/// thread than made them, stays with the process.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// Each entry's path and id, one after the other.
    text: String,
    places: Vec<Place>,
}

/// An entry's place in the text. It begins where the one before ends.
#[derive(Debug)]
struct Place {
    path_end: usize,
    sha_end: usize,
    kind: Kind,
}

impl Listing {
    pub(crate) fn push(&mut self, entry: TreeEntry<'_>) {
        self.text.push_str(entry.path);
        let path_end = self.text.len();
        self.text.push_str(entry.sha);
        self.places.push(Place { path_end, sha_end: self.text.len(), kind: entry.kind });
    }

    pub(crate) fn len(&self) -> usize {
        self.places.len()
    }

    /// The entry at `at`, counted from 0 in the order of the listing.
    pub(crate) fn get(&self, at: usize) -> Option<TreeEntry<'_>> {
        let place = self.places.get(at)?;
        let start = at.checked_sub(1).and_then(|before| self.places.get(before)).map_or(0, |before| before.sha_end);
        Some(TreeEntry {
            path: self.text.get(start..place.path_end)?,
            kind: place.kind,
            sha: self.text.get(place.path_end..place.sha_end)?,
        })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = TreeEntry<'_>> {
        (0..self.len()).filter_map(|at| self.get(at))
    }

    /// What it takes in memory, in bytes.
    fn size(&self) -> usize {
        self.text.capacity().saturating_add(self.places.capacity().saturating_mul(size_of::<Place>()))
    }
}

impl<'a> FromIterator<TreeEntry<'a>> for Listing {
    fn from_iter<I: IntoIterator<Item = TreeEntry<'a>>>(entries: I) -> Listing {
        let mut out = Listing::default();
        entries.into_iter().for_each(|entry| out.push(entry));
        out
    }
}

/// What the kept trees take together, in bytes: two of the longest that mek lists (`mek_git`'s limit), so that a run finds
/// its target's and its merge's.
const MOST_BYTES: usize = 32 << 20;

/// The most trees kept, however short: each look goes through them.
const MOST_TREES: usize = 64;

struct Kept {
    repository: String,
    commit: String,
    tree: Tree,
    bytes: usize,
}

pub(crate) struct Trees {
    most: usize,
    /// The one used last is at the end.
    kept: Mutex<VecDeque<Kept>>,
    /// Held while the mirror lists one: a listing takes more than the tree it makes.
    listing: Mutex<()>,
    /// Every tree that was kept, to tell which of them somebody still holds.
    #[cfg(test)]
    made: Mutex<Vec<std::sync::Weak<Listing>>>,
}

impl Default for Trees {
    fn default() -> Trees {
        Trees::of(MOST_BYTES)
    }
}

impl Trees {
    pub(crate) fn of(most: usize) -> Trees {
        Trees {
            most,
            kept: Mutex::default(),
            listing: Mutex::default(),
            #[cfg(test)]
            made: Mutex::default(),
        }
    }

    /// The tree of `commit`, if it is here.
    pub(crate) fn get(&self, repository: &str, commit: &str) -> Option<Tree> {
        let mut kept = lock(&self.kept);
        let at = kept.iter().position(|kept| kept.commit == commit && kept.repository == repository)?;
        let found = kept.remove(at)?;
        let tree = Arc::clone(&found.tree);
        kept.push_back(found);
        Some(tree)
    }

    /// Keeps the tree of `commit`, in place of those that nobody used for the longest time.
    pub(crate) fn keep(&self, repository: &str, commit: &str, mut listing: Listing) -> Tree {
        listing.text.shrink_to_fit();
        listing.places.shrink_to_fit();
        let (bytes, tree) = (listing.size(), Arc::new(listing));
        #[cfg(test)]
        lock(&self.made).push(Arc::downgrade(&tree));
        let mut kept = lock(&self.kept);
        kept.retain(|kept| kept.commit != commit || kept.repository != repository);
        kept.push_back(Kept { repository: repository.to_owned(), commit: commit.to_owned(), tree: Arc::clone(&tree), bytes });
        let over = |kept: &VecDeque<Kept>| {
            kept.len() > MOST_TREES || kept.iter().map(|kept| kept.bytes).fold(0, usize::saturating_add) > self.most
        };
        while kept.len() > 1 && over(&kept) {
            kept.pop_front();
        }
        tree
    }

    /// The tree of `commit`, from `mirror` if it isn't here. One is listed at a time. Blocks.
    pub(crate) fn listed(&self, mirror: &Mirror, repository: &str, commit: &str) -> Result<Tree, mek_git::Error> {
        if let Some(tree) = self.get(repository, commit) {
            return Ok(tree);
        }
        let _one = lock(&self.listing);
        // Another run may have listed it meanwhile.
        if let Some(tree) = self.get(repository, commit) {
            return Ok(tree);
        }
        Ok(self.keep(repository, commit, mirror.list(commit)?))
    }

    /// How many trees somebody still holds, and what they take together.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        let held: Vec<Tree> = lock(&self.made).iter().filter_map(std::sync::Weak::upgrade).collect();
        (held.len(), held.iter().map(|tree| tree.size()).sum())
    }

    /// How many trees were listed.
    #[cfg(test)]
    pub(crate) fn listings(&self) -> usize {
        lock(&self.made).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: usize) -> Listing {
        let paths: Vec<String> = (0..files).map(|n| format!("{n:08}")).collect();
        let mut tree: Listing = paths.iter().map(|path| TreeEntry { path, kind: Kind::File, sha: "abcdef" }).collect();
        tree.text.shrink_to_fit();
        tree.places.shrink_to_fit();
        tree
    }

    #[test]
    fn a_listing_gives_back_what_it_was_given() {
        let entries = [
            TreeEntry { path: "a", kind: Kind::File, sha: "01" },
            TreeEntry { path: "", kind: Kind::Link, sha: "" },
            TreeEntry { path: "d/\u{e9}\u{fffd}", kind: Kind::Submodule, sha: "0203" },
        ];
        let listing: Listing = entries.into_iter().collect();
        assert_eq!(listing.iter().collect::<Vec<_>>(), entries);
        assert_eq!((listing.len(), listing.get(3)), (3, None));
        assert_eq!(Listing::default().iter().count(), 0);
    }

    #[test]
    fn the_trees_used_last_are_kept_within_the_limit() {
        let one = tree(100).size();
        let trees = Trees::of(one * 2);
        for commit in ["a", "b"] {
            trees.keep("o/r", commit, tree(100));
        }
        assert!(trees.get("o/r", "a").is_some());
        trees.keep("o/r", "c", tree(100));
        let here = |commit: &str| trees.get("o/r", commit).is_some();
        assert_eq!([here("a"), here("b"), here("c")], [true, false, true], "`b` was used the longest ago");
        assert_eq!(trees.held(), (2, one * 2));
        assert!(trees.get("o/other", "a").is_none(), "another repository's");

        // One over the limit alone is kept until the next.
        trees.keep("o/r", "d", tree(300));
        assert_eq!(trees.held(), (1, one * 3));
        trees.keep("o/r", "e", tree(1));
        assert_eq!(trees.held().0, 1);
    }

    #[test]
    fn short_trees_are_counted_too() {
        let trees = Trees::default();
        for n in 0..MOST_TREES + 5 {
            trees.keep("o/r", &n.to_string(), tree(1));
        }
        assert_eq!(trees.held().0, MOST_TREES);
        trees.keep("o/r", "68", tree(1));
        assert_eq!(trees.held().0, MOST_TREES, "the same commit again takes its own place");
    }

    /// Whoever reads a tree keeps it until it is done, whatever is kept here.
    #[test]
    fn a_tree_in_use_outlives_its_place() {
        let trees = Trees::of(0);
        let used = trees.keep("o/r", "a", tree(3));
        trees.keep("o/r", "b", tree(3));
        assert!(trees.get("o/r", "a").is_none());
        assert_eq!((used.len(), trees.held().0), (3, 2));
        drop(used);
        assert_eq!(trees.held().0, 1);
    }
}
