//! Which files a pull request is tested with, and the layer below it in a stack.

use super::{Files, Pipeline};
use crate::api::{Error, File, InstallationApi, Pull, Sha};
use crate::lock::JUDGE;
use crate::pipeline;

/// The files a pull request is tested with: GitHub's merge of it into its target's newest commit, and the pipeline in
/// them. A fork's own pipeline is never run: the target's is.
///
/// `known` keeps whether the pipeline is there for a head, so that polling for the merge commit asks GitHub only
/// for the pull request: one call a poll rather than four.
pub(super) async fn files(github: &InstallationApi<'_>, pull: &Pull, known: &mut Option<(Sha, bool)>) -> Result<Files, Error> {
    let Some(merge) = &pull.merge else {
        if pull.mergeable != Some(false) && matches!(known, Some((head, true)) if *head == pull.head) {
            return Err(Error::NotMerged);
        }
        // A pull request's `base.sha` can lag behind the target branch once the branch moves, while
        // GitHub's merge commit is made on the newer tip. Ask the branch for its current commit.
        let base = github.branch_sha(&pull.base_branch).await?;
        if !pipeline_known(github, pull, &base, known).await? {
            return Ok(Files::Legacy);
        }
        if pull.mergeable == Some(false) {
            return Ok(Files::Verdict(pipeline::conflict(), format!("{JUDGE} conflict {base}")));
        }
        return Err(Error::NotMerged);
    };
    let what = "reading the pipeline";
    // Side by side, as none needs another's answer. The file is read before the merge is known to be the right one, but only
    // on the first look at a head: while mek polls for a newer merge it would be one more call a poll.
    let early = async {
        if pull.fork || known.is_some() { None } else { Some(github.file(what, merge, pipeline::FILE, pipeline::MAX_SOURCE).await) }
    };
    let (tip, parents, early) = tokio::join!(github.branch_sha(&pull.base_branch), github.parents(merge), early);
    let tip = tip?;
    // GitHub can still show the merge of an older commit of the pull request: that one isn't it. Its merge into an
    // older commit of the target is, as on GitHub's own runners: GitHub makes it again only when it gets round to
    // it, which on a busy target (simee's main, every few minutes) was not within 40 polls, and those pull requests
    // went unjudged (2026-12-19, 17:25 to 18:02 UTC).
    let base = match parents?.as_slice() {
        [onto, of] if *of == pull.head && (*onto == tip || github.on_line(onto, &tip).await?) => onto.clone(),
        _ => return if pipeline_known(github, pull, &tip, known).await? { Err(Error::NotMerged) } else { Ok(Files::Legacy) },
    };
    let at = if pull.fork { &base } else { merge };
    let file = match early {
        Some(file) => file?,
        None => github.file(what, at, pipeline::FILE, pipeline::MAX_SOURCE).await?,
    };
    Ok(match pipeline::source(file) {
        None => Files::Legacy,
        Some(Err(verdict)) => Files::Verdict(verdict, format!("{JUDGE} unread {merge}")),
        Some(Ok(source)) => Files::Pipeline(Pipeline { source, base, merge: merge.clone() }),
    })
}

/// The most pull requests below one in a stack.
const MAX_BELOW: usize = 16;

/// The layer below `pull` in a stack, if it is one: its branch is on the branch of the repository's one open pull
/// request from that branch, and so on down to the default branch. Never for a fork's pull request.
pub(super) async fn layer_below(github: &InstallationApi<'_>, pull: &Pull) -> Result<Option<mek_runs::Below>, Error> {
    if pull.fork {
        return Ok(None);
    }
    let mut first = None;
    let mut on = pull.base_branch.clone();
    for _ in 0..MAX_BELOW {
        let Some((number, head, base)) = github.open_pull_from(&on).await? else { return Ok(None) };
        let head = mek_runs::Commit::new(head.as_str()).ok_or(Error::Answer { what: "reading the pull request below" })?;
        first.get_or_insert(mek_runs::Below { number, head });
        if base == pull.default_branch {
            return Ok(first);
        }
        on = base;
    }
    Ok(None)
}

/// [`has_pipeline`], kept in `known` for the pull request's head.
async fn pipeline_known(github: &InstallationApi<'_>, pull: &Pull, base: &Sha, known: &mut Option<(Sha, bool)>) -> Result<bool, Error> {
    if let Some((head, there)) = known
        && *head == pull.head
    {
        return Ok(*there);
    }
    let there = has_pipeline(github, pull, base).await?;
    *known = Some((pull.head.clone(), there));
    Ok(there)
}

/// Whether the target has a pipeline, or the pull request adds one: for when there are no merged files to look in.
pub(super) async fn has_pipeline(github: &InstallationApi<'_>, pull: &Pull, base: &Sha) -> Result<bool, Error> {
    let commits = if pull.fork { vec![base] } else { vec![base, &pull.head] };
    for at in commits {
        if !matches!(github.file("reading the pipeline", at, pipeline::FILE, pipeline::MAX_SOURCE).await?, File::Missing) {
            return Ok(true);
        }
    }
    Ok(false)
}
