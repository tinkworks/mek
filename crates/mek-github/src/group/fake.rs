//! A merge queue for tests that works as the ones outside GitHub do: it tests pull request 5 by pushing the branch
//! `fake-queue/pr-5`, or by opening a pull request of its own from `fake-queue-draft/pr-5`, and takes a pull request
//! out when told to.

use super::queues::{Asked, Candidate, Ejected, Event, Line, MergeQueue, Report};
use super::{Members, name};
use crate::api::{Error, InstallationApi, Sha};
use futures_util::future::BoxFuture;
use http::StatusCode;
use mek_core::clock::lock;
use std::sync::Mutex;

pub(crate) const BOT: &str = "fake-queue[bot]";

#[derive(Debug, Default)]
pub(crate) struct FakeQueue {
    /// What it was told: `<check> <conclusion> <commit>`.
    pub(crate) told: Mutex<Vec<String>>,
    /// The pull requests it took out, and why.
    pub(crate) out: Mutex<Vec<(u64, String)>>,
    /// How many of the next reports it refuses, as if it were down.
    pub(crate) down: Mutex<u32>,
}

fn number(branch: &str) -> Option<u64> {
    branch.strip_prefix("refs/heads/fake-queue/pr-").or_else(|| branch.strip_prefix("refs/heads/fake-queue-draft/pr-"))?.parse().ok()
}

impl MergeQueue for FakeQueue {
    fn recognize(&self, event: &Event<'_>) -> Option<Candidate> {
        let (head, head_ref, base_ref, made) = match event {
            Event::Push { branch, after, sender: Some(BOT), made } if branch.starts_with("refs/heads/fake-queue/") => {
                (*after, *branch, "", *made)
            }
            Event::BotPull { author: BOT, head, head_ref, base_ref, made, .. } if head_ref.starts_with("refs/heads/fake-queue-draft/") => {
                (*head, *head_ref, *base_ref, *made)
            }
            _ => return None,
        };
        Some(Candidate { head: head.clone(), head_ref: head_ref.to_owned(), base: None, base_ref: base_ref.to_owned(), made })
    }

    /// One pull request on the default branch's line, or nothing.
    fn confirm<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate) -> BoxFuture<'a, Result<Option<Line>, Error>> {
        Box::pin(async move {
            let head = Sha::of(&candidate.head);
            let Some(base) = asked.github.parents(&head).await?.into_iter().next() else { return Ok(None) };
            let newest = asked.github.branch_sha(asked.default_branch).await?;
            if base != newest && !asked.github.on_line(&base, &newest).await? {
                return Ok(None);
            }
            Ok(Some(Line { base, merges: vec![head] }))
        })
    }

    fn members<'a>(&'a self, asked: &'a Asked<'a>, candidate: &'a Candidate, line: &'a Line) -> BoxFuture<'a, Result<Members, Error>> {
        Box::pin(name(asked, &candidate.head, number(&candidate.head_ref), &line.merges))
    }

    fn report<'a>(&'a self, github: &'a InstallationApi<'a>, at: &'a Sha, report: &'a Report<'a>) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            {
                let mut down = lock(&self.down);
                if let Some(left) = down.checked_sub(1) {
                    *down = left;
                    return Err(Error::Status { what: "telling the queue", status: StatusCode::BAD_GATEWAY });
                }
            }
            lock(&self.told).push(format!("{} {} {at}", report.name, report.verdict.conclusion.as_str()));
            report.check(github, at).await
        })
    }

    fn eject<'a>(&'a self, _: &'a InstallationApi<'a>, number: u64, why: &'a str) -> BoxFuture<'a, Result<Ejected, Error>> {
        Box::pin(async move {
            lock(&self.out).push((number, why.to_owned()));
            Ok(Ejected::Out)
        })
    }
}
