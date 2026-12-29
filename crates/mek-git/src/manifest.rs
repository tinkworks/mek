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

/// A repository's row. The packs, all together, hold every object the refs reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// 1 for the first row, one more for every change.
    pub generation: u64,
    /// Every branch and tag, sorted by name.
    pub refs: Vec<Ref>,
    /// The packs, oldest first.
    pub packs: Vec<Pack>,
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

#[cfg(feature = "postgres")]
pub use pg::PgManifest;

#[cfg(feature = "postgres")]
mod pg {
    use super::{BoxFut, Manifest, ManifestError, Row, follows, packs_text, read_packs, read_refs, refs_text};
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
                let query = "SELECT generation, refs, packs FROM mek_git_manifest WHERE repository = $1";
                let Some(row) = timed(client.query_opt(query, &[&repository])).await? else { return Ok(None) };
                let generation: i64 = row.try_get(0).map_err(store)?;
                let generation = u64::try_from(generation).map_err(|_| ManifestError::Row("a generation"))?;
                let refs: String = row.try_get(1).map_err(store)?;
                let packs: String = row.try_get(2).map_err(store)?;
                Ok(Some(Row { generation, refs: read_refs(&refs)?, packs: read_packs(&packs)? }))
            })
        }

        fn swap<'a>(&'a self, repository: &'a str, expected: Option<u64>, row: &'a Row) -> BoxFut<'a, Result<bool, ManifestError>> {
            Box::pin(async move {
                if !follows(expected, row) {
                    return Ok(false);
                }
                let generation = i64::try_from(row.generation).map_err(|_| ManifestError::Row("a generation"))?;
                let (refs, packs) = (refs_text(&row.refs), packs_text(&row.packs));
                let client = timed(self.pool.get()).await?;
                let written = match expected {
                    None => {
                        let insert = "INSERT INTO mek_git_manifest (repository, generation, refs, packs) VALUES ($1, $2, $3, $4)
                                      ON CONFLICT (repository) DO NOTHING";
                        timed(client.execute(insert, &[&repository, &generation, &refs, &packs])).await?
                    }
                    Some(expected) => {
                        let expected = i64::try_from(expected).map_err(|_| ManifestError::Row("a generation"))?;
                        let update = "UPDATE mek_git_manifest SET generation = $2, refs = $3, packs = $4
                                      WHERE repository = $1 AND generation = $5";
                        timed(client.execute(update, &[&repository, &generation, &refs, &packs, &expected])).await?
                    }
                };
                Ok(written > 0)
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
    let empty = Row { generation: 1, refs: Vec::new(), packs: Vec::new() };
    assert!(manifest.swap("conformance/empty", None, &empty).await.expect("swap"), "a repository each");
    assert_eq!(manifest.read("conformance/empty").await.expect("read"), Some(empty));
    assert_eq!(manifest.read(repository).await.expect("read"), Some(row(2, "2")));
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
    }
}
