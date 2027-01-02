//! What a look reads before its run starts is asked side by side: one after the other, the round trips were most of the time
//! of a push whose jobs take none (#408).

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Barrier;

/// GitHub, which answers nothing about a pull request's merge until every question about it is asked.
struct Together {
    github: Arc<FakeGithub>,
    asked: AtomicUsize,
    all: Barrier,
}

/// The target's tip, the merge's parents and the pipeline in the merge.
const QUESTIONS: usize = 3;

impl Http for Together {
    fn send<'a>(
        &'a self,
        method: http::Method,
        url: &'a str,
        headers: &'a [(http::HeaderName, http::HeaderValue)],
        body: Option<bytes::Bytes>,
    ) -> mek_core::cache::BoxFut<'a, Result<mek_client::Response, mek_client::Error>> {
        let held = ["/branches/", "/git/commits/", "/contents/mek"].iter().any(|part| url.contains(part));
        Box::pin(async move {
            if held {
                self.asked.fetch_add(1, Ordering::Relaxed);
                self.all.wait().await;
            }
            self.github.send(method, url, headers, body).await
        })
    }
}

#[tokio::test]
async fn the_merge_its_target_and_its_pipeline_are_read_at_once() {
    let pem = mek_testkit::rsa_key();
    let clock: SharedClock = Arc::new(Fake::at_unix(1_700_000_000));
    let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
    for commit in [3, 9] {
        github.lock_at(&sha(commit), &lockfile("three"));
    }
    github.file_at(&sha(9), crate::pipeline::FILE, "await lockRules();");
    github.pull(5, &sha(2), &sha(3), &sha(1));
    github.merge(5, &sha(9));
    let http = Arc::new(Together { github: github.clone(), asked: AtomicUsize::new(0), all: Barrier::new(QUESTIONS) });
    let settings = FakeGithub::settings(&pem, "https://api.github.com");
    let (_, worker) = start(settings, http.clone(), clock, Instant::default());
    let pull = PullJob { number: 5, push_time: None, receipt: 0 };
    let job = Job { repository: crate::fake::repository(), kind: Kind::Pull(pull), installation: crate::fake::INSTALLATION };
    // The limit is only for a worker that asks one at a time: it waits for an answer that never comes.
    tokio::time::timeout(Duration::from_mins(1), worker.look_all(&job)).await.expect("each is asked without the others' answers");
    assert_eq!(posted_in(&github, "mek").len(), 1);
    assert_eq!(http.asked.load(Ordering::Relaxed) % QUESTIONS, 0, "nothing is asked twice");
}
