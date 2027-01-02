//! Which packs and refs a repository has in object storage: one row per repository, changed only by
//! compare-and-swap on its generation. Two machines may publish at once during a deploy; the one whose
//! row is stale loses and starts over from the fresh one. A later push path changes refs the same way.

use crate::Ref;
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(any(test, feature = "postgres"))]
/// The most packs a row is read with: far above [`crate::remote::COMPACT_AT`], which keeps it small.
const MAX_PACKS_READ: usize = 4096;

/// One pack in object storage: its content's SHA-256 (which names it) and its length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pack {
    /// Lower-case hex, 64 characters.
    pub sha256: String,
    /// In bytes.
    pub size: u64,
}

/// A pack's index, kept beside it so that filling a mirror needn't build it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackIndex {
    /// The pack's SHA-256.
    pub pack: String,
    /// The index's, which names it in object storage.
    pub sha256: String,
    /// The index's length in bytes.
    pub size: u64,
}

/// A repository's row. The packs, all together, hold every object the refs reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// 1 for the first row, one more for every change.
    pub generation: u64,
    /// Every branch and tag, sorted by name.
    pub refs: Vec<Ref>,
    /// The packs, oldest first.
    pub packs: Vec<Pack>,
    /// The indexes of those packs that have one stored. A pack may have none: its index is then built.
    pub indexes: Vec<PackIndex>,
}

/// Why the manifest couldn't be read or written.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The database failed.
    #[error("the manifest's database: {0}")]
    Store(String),
    /// A row that doesn't read.
    #[error("a manifest row that doesn't read: {0}")]
    Row(&'static str),
}

/// The rows.
pub trait Manifest: Send + Sync {
    /// `repository`'s row, if it has one.
    fn read<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<Row>, ManifestError>>;
    /// Stores `row` if the stored row's generation is `expected` (`None`: there is none) and `row`'s is
    /// the one after. Whether it did: `false` means someone else changed it first.
    fn swap<'a>(&'a self, repository: &'a str, expected: Option<u64>, row: &'a Row) -> BoxFut<'a, Result<bool, ManifestError>>;
    /// Replaces the indexes of the row that is still at `generation`, which stays as it is: they change
    /// nothing of what the row holds. Whether it did.
    fn set_indexes<'a>(&'a self, repository: &'a str, generation: u64, indexes: &'a [PackIndex])
    -> BoxFut<'a, Result<bool, ManifestError>>;
}

/// The generation after `expected`, which `row` must carry.
fn follows(expected: Option<u64>, row: &Row) -> bool {
    expected.unwrap_or(0).checked_add(1) == Some(row.generation)
}

/// [`Manifest`] in memory, for tests.
#[derive(Default)]
pub struct MemManifest {
    rows: Mutex<HashMap<String, Row>>,
}

impl Manifest for MemManifest {
    fn read<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<Row>, ManifestError>> {
        Box::pin(async move { Ok(lock(&self.rows).get(repository).cloned()) })
    }

    fn swap<'a>(&'a self, repository: &'a str, expected: Option<u64>, row: &'a Row) -> BoxFut<'a, Result<bool, ManifestError>> {
        Box::pin(async move {
            let mut rows = lock(&self.rows);
            let won = rows.get(repository).map(|r| r.generation) == expected && follows(expected, row);
            if won {
                rows.insert(repository.to_owned(), row.clone());
            }
            Ok(won)
        })
    }

    fn set_indexes<'a>(
        &'a self,
        repository: &'a str,
        generation: u64,
        indexes: &'a [PackIndex],
    ) -> BoxFut<'a, Result<bool, ManifestError>> {
        Box::pin(async move {
            let mut rows = lock(&self.rows);
            let Some(row) = rows.get_mut(repository).filter(|row| row.generation == generation) else { return Ok(false) };
            row.indexes = indexes.to_vec();
            Ok(true)
        })
    }
}

#[cfg(any(test, feature = "postgres"))]
/// Refs as `<object> <name>` lines.
fn refs_text(refs: &[Ref]) -> String {
    refs.iter().map(|r| format!("{} {}\n", r.object, r.name)).collect()
}

#[cfg(any(test, feature = "postgres"))]
/// Packs as `<sha256> <size>` lines.
fn packs_text(packs: &[Pack]) -> String {
    packs.iter().map(|p| format!("{} {}\n", p.sha256, p.size)).collect()
}

#[cfg(any(test, feature = "postgres"))]
fn read_refs(text: &str) -> Result<Vec<Ref>, ManifestError> {
    text.lines()
        .map(|line| {
            let (object, name) = line.split_once(' ').ok_or(ManifestError::Row("a ref line"))?;
            let r = Ref { name: name.to_owned(), object: object.to_owned() };
            if crate::remote::ref_reads(&r) { Ok(r) } else { Err(ManifestError::Row("a ref")) }
        })
        .collect()
}

#[cfg(any(test, feature = "postgres"))]
fn read_packs(text: &str) -> Result<Vec<Pack>, ManifestError> {
    let packs = text
        .lines()
        .take(MAX_PACKS_READ.saturating_add(1))
        .map(|line| {
            let (sha256, size) = line.split_once(' ').ok_or(ManifestError::Row("a pack line"))?;
            let size = size.parse().map_err(|_| ManifestError::Row("a pack's size"))?;
            let pack = Pack { sha256: sha256.to_owned(), size };
            if crate::remote::pack_reads(&pack) { Ok(pack) } else { Err(ManifestError::Row("a pack")) }
        })
        .collect::<Result<Vec<_>, _>>()?;
    if packs.len() > MAX_PACKS_READ {
        return Err(ManifestError::Row("too many packs"));
    }
    Ok(packs)
}

#[cfg(any(test, feature = "postgres"))]
/// Indexes as `<pack sha256> <index sha256> <size>` lines.
fn indexes_text(indexes: &[PackIndex]) -> String {
    indexes.iter().map(|i| format!("{} {} {}\n", i.pack, i.sha256, i.size)).collect()
}

#[cfg(any(test, feature = "postgres"))]
/// The lines that read. One that doesn't is left out, not an error: its pack is indexed again.
fn read_indexes(text: &str) -> Vec<PackIndex> {
    text.lines()
        .take(MAX_PACKS_READ)
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (pack, sha256, size) = (parts.next()?, parts.next()?, parts.next()?.parse().ok()?);
            let reads = |sha256: &str| crate::remote::pack_reads(&Pack { sha256: sha256.to_owned(), size });
            (parts.next().is_none() && reads(pack) && reads(sha256)).then(|| PackIndex {
                pack: pack.to_owned(),
                sha256: sha256.to_owned(),
                size,
            })
        })
        .collect()
}

#[cfg(feature = "postgres")]
pub use pg::PgManifest;

#[cfg(feature = "postgres")]
mod pg {
    use super::{
        BoxFut, Manifest, ManifestError, PackIndex, Row, follows, indexes_text, packs_text, read_indexes, read_packs, read_refs, refs_text,
    };
    use mek_db::pg::Pool;
    use std::time::Duration;

    /// How long one statement may take: a stalled one must not keep a boot or a mirror waiting.
    const STATEMENT: Duration = Duration::from_secs(10);

    /// [`Manifest`] in Postgres, in the table `mek_git_manifest`.
    pub struct PgManifest {
        pool: Pool,
    }

    impl PgManifest {
        /// The rows in `pool`'s database. Connects only when asked.
        #[must_use]
        pub fn new(pool: Pool) -> PgManifest {
            PgManifest { pool }
        }
    }

    fn store(e: impl std::fmt::Display) -> ManifestError {
        ManifestError::Store(e.to_string())
    }

    async fn timed<T, E: std::fmt::Display>(work: impl Future<Output = Result<T, E>>) -> Result<T, ManifestError> {
        match tokio::time::timeout(STATEMENT, work).await {
            Ok(done) => done.map_err(store),
            Err(elapsed) => Err(store(elapsed)),
        }
    }

    impl Manifest for PgManifest {
        fn read<'a>(&'a self, repository: &'a str) -> BoxFut<'a, Result<Option<Row>, ManifestError>> {
            Box::pin(async move {
                let client = timed(self.pool.get()).await?;
                let query = "SELECT generation, refs, packs, indexes FROM mek_git_manifest WHERE repository = $1";
                let Some(row) = timed(client.query_opt(query, &[&repository])).await? else { return Ok(None) };
                let generation: i64 = row.try_get(0).map_err(store)?;
                let generation = u64::try_from(generation).map_err(|_| ManifestError::Row("a generation"))?;
                let refs: String = row.try_get(1).map_err(store)?;
                let packs: String = row.try_get(2).map_err(store)?;
                let indexes: String = row.try_get(3).map_err(store)?;
                Ok(Some(Row { generation, refs: read_refs(&refs)?, packs: read_packs(&packs)?, indexes: read_indexes(&indexes) }))
            })
        }

        fn swap<'a>(&'a self, repository: &'a str, expected: Option<u64>, row: &'a Row) -> BoxFut<'a, Result<bool, ManifestError>> {
            Box::pin(async move {
                if !follows(expected, row) {
                    return Ok(false);
                }
                let generation = i64::try_from(row.generation).map_err(|_| ManifestError::Row("a generation"))?;
                let (refs, packs, indexes) = (refs_text(&row.refs), packs_text(&row.packs), indexes_text(&row.indexes));
                let client = timed(self.pool.get()).await?;
                let written = match expected {
                    None => {
                        let insert = "INSERT INTO mek_git_manifest (repository, generation, refs, packs, indexes)
                                      VALUES ($1, $2, $3, $4, $5) ON CONFLICT (repository) DO NOTHING";
                        timed(client.execute(insert, &[&repository, &generation, &refs, &packs, &indexes])).await?
                    }
                    Some(expected) => {
                        let expected = i64::try_from(expected).map_err(|_| ManifestError::Row("a generation"))?;
                        let update = "UPDATE mek_git_manifest SET generation = $2, refs = $3, packs = $4, indexes = $5
                                      WHERE repository = $1 AND generation = $6";
                        timed(client.execute(update, &[&repository, &generation, &refs, &packs, &indexes, &expected])).await?
                    }
                };
                Ok(written > 0)
            })
        }

        fn set_indexes<'a>(
            &'a self,
            repository: &'a str,
            generation: u64,
            indexes: &'a [PackIndex],
        ) -> BoxFut<'a, Result<bool, ManifestError>> {
            Box::pin(async move {
                let generation = i64::try_from(generation).map_err(|_| ManifestError::Row("a generation"))?;
                let indexes = indexes_text(indexes);
                let client = timed(self.pool.get()).await?;
                let update = "UPDATE mek_git_manifest SET indexes = $2 WHERE repository = $1 AND generation = $3";
                Ok(timed(client.execute(update, &[&repository, &indexes, &generation])).await? > 0)
            })
        }
    }
}

/// The contract every [`Manifest`] keeps, on rows of a repository of its own.
///
/// # Panics
/// If it doesn't.
#[cfg(any(test, feature = "fake"))]
pub async fn conformance(manifest: &dyn Manifest) {
    let row = |generation, commit: &str| Row {
        generation,
        refs: vec![Ref { name: "refs/heads/main".to_owned(), object: commit.repeat(40) }],
        packs: vec![Pack { sha256: "a".repeat(64), size: 7 }],
        indexes: Vec::new(),
    };
    let repository = "conformance/manifest";
    assert_eq!(manifest.read(repository).await.expect("read"), None, "none yet");
    assert!(!manifest.swap(repository, Some(1), &row(2, "1")).await.expect("swap"), "nothing to replace");
    assert!(!manifest.swap(repository, None, &row(2, "1")).await.expect("swap"), "the first is generation 1");
    assert!(manifest.swap(repository, None, &row(1, "1")).await.expect("swap"));
    assert!(!manifest.swap(repository, None, &row(1, "2")).await.expect("swap"), "only one first");
    assert_eq!(manifest.read(repository).await.expect("read"), Some(row(1, "1")));
    assert!(!manifest.swap(repository, Some(1), &row(3, "2")).await.expect("swap"), "one generation at a time");
    assert!(manifest.swap(repository, Some(1), &row(2, "2")).await.expect("swap"));
    assert!(!manifest.swap(repository, Some(1), &row(2, "3")).await.expect("swap"), "a stale writer loses");
    assert_eq!(manifest.read(repository).await.expect("read"), Some(row(2, "2")));
    let indexes = vec![PackIndex { pack: "a".repeat(64), sha256: "b".repeat(64), size: 9 }];
    assert!(!manifest.set_indexes(repository, 1, &indexes).await.expect("set"), "a stale generation");
    assert!(!manifest.set_indexes("conformance/none", 1, &indexes).await.expect("set"), "no row");
    assert!(manifest.set_indexes(repository, 2, &indexes).await.expect("set"));
    assert_eq!(manifest.read(repository).await.expect("read"), Some(Row { indexes: indexes.clone(), ..row(2, "2") }));
    assert!(manifest.swap(repository, Some(2), &Row { indexes, ..row(3, "2") }).await.expect("swap"), "the generation stayed");
    assert!(manifest.swap(repository, Some(3), &row(4, "2")).await.expect("swap"));
    let empty = Row { generation: 1, refs: Vec::new(), packs: Vec::new(), indexes: Vec::new() };
    assert!(manifest.swap("conformance/empty", None, &empty).await.expect("swap"), "a repository each");
    assert_eq!(manifest.read("conformance/empty").await.expect("read"), Some(empty));
    assert_eq!(manifest.read(repository).await.expect("read"), Some(row(4, "2")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_keeps_the_contract() {
        conformance(&MemManifest::default()).await;
    }

    #[test]
    fn rows_that_dont_read_are_refused() {
        let commit = "1".repeat(40);
        let refs = vec![Ref { name: "refs/tags/v1".to_owned(), object: commit.clone() }];
        assert_eq!(read_refs(&refs_text(&refs)).expect("reads"), refs);
        let packs = vec![Pack { sha256: "b".repeat(64), size: 1 }];
        assert_eq!(read_packs(&packs_text(&packs)).expect("reads"), packs);
        for bad in ["x", &format!("{commit} HEAD"), &format!("{commit} refs/heads/a b"), "zz refs/heads/a"] {
            assert!(read_refs(bad).is_err(), "{bad}");
        }
        for bad in ["x", &format!("{} -1", "b".repeat(64)), &format!("{} 1", "B".repeat(64)), &format!("{} 1", "../".repeat(30))] {
            assert!(read_packs(bad).is_err(), "{bad}");
        }
        assert!(read_packs(&format!("{} {}", "b".repeat(64), u64::MAX)).is_err(), "over the largest pack");
        let indexes = vec![PackIndex { pack: "b".repeat(64), sha256: "c".repeat(64), size: 2 }];
        let bad = format!("x\n{} ../ 1\n{}", "b".repeat(64), indexes_text(&indexes));
        assert_eq!(read_indexes(&bad), indexes, "a line that doesn't read is left out");
    }
}
