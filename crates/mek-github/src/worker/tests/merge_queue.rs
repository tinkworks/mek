//! A merge queue other than GitHub's, through the same interface: [`FakeQueue`] tests pull request 5 of
//! [`queued_app`] by pushing a branch, or by opening a pull request of its own, as `sha(0x30)`.

use super::*;
use crate::group::fake::{BOT, FakeQueue};
use crate::group::queues::{Ejected, queues};
use mek_core::clock::lock;

const BRANCH: &str = "fake-queue/pr-5";
const DRAFT: &str = "fake-queue-draft/pr-5";

/// [`queued_app`], with the fake queue beside GitHub's.
async fn other_queue(program: &str) -> (App, Arc<Scripted>, Arc<FakeQueue>) {
    let (mut app, machines) = queued_app(program).await;
    let queue = Arc::new(FakeQueue::default());
    app.receiver.queues.push(queue.clone());
    (app, machines, queue)
}

/// A push of `after` to `branch` by `sender`.
fn push(branch: &str, after: &str, sender: &str) -> serde_json::Value {
    let mut body: serde_json::Value =
        serde_json::from_slice(&crate::fake::push_delivery(&format!("refs/heads/{branch}"), after)).expect("json");
    body["sender"] = json!({"login": sender, "type": "Bot"});
    body
}

/// Pull request 9, which the queue's bot opened from `branch` of the repository itself to test `sha(0x30)`.
fn draft(branch: &str) -> serde_json::Value {
    let mut body: serde_json::Value = serde_json::from_slice(&delivery("opened", 9)).expect("json");
    let repo = json!({"full_name": crate::fake::REPOSITORY});
    body["pull_request"]["user"] = json!({"login": BOT, "type": "Bot"});
    body["pull_request"]["head"] = json!({"sha": sha(0x30), "ref": branch, "repo": repo});
    body["pull_request"]["base"] = json!({"sha": sha(3), "ref": "trunk", "repo": repo});
    body
}

impl App {
    fn send(&self, event: &str, body: &serde_json::Value) -> Answer {
        let body = body.to_string();
        let signature = Signature::parse(sign(body.as_bytes()).as_bytes()).expect("a signature");
        self.receiver.receive(&signature, Some(event.as_bytes()), body.as_bytes())
    }

    /// The waiting jobs, taken.
    fn waiting(&self) -> Vec<Kind> {
        std::iter::from_fn(|| self.worker.queue.take(false)).map(|job| job.kind).collect()
    }
}

/// Either way a queue tests a candidate, it is judged as GitHub's group is: with the rights and answers of the pull
/// request it holds, in the group's scope, and the queue is told.
#[tokio::test]
async fn a_candidate_of_another_queue_is_judged_as_a_group_and_the_queue_is_told() {
    for (event, body) in [("push", push(BRANCH, &sha(0x30), BOT)), ("pull_request", draft(DRAFT))] {
        let (app, machines, queue) = other_queue("await Promise.all([format(), shellTest()]);").await;
        let before = lock(&machines.specs).len();
        assert_eq!(app.send(event, &body), Answer::Queued);
        app.work().await;
        assert_eq!(lock(&machines.specs).len() - before, 1, "{event}: format's answer is the pull request's, shellTest reads git");
        assert!(app.group_summary().starts_with("Pull requests in this group: #5."), "{event}: {}", app.group_summary());
        assert!(app.group_jobs(Scope::Group(5)).await.is_some(), "{event}");
        assert_eq!(*lock(&queue.told), [format!("mek success {}", sha(0x30))], "{event}");
        assert!(app.named().contains(&format!("mek success on {}", sha(0x30))), "{event}: {:?}", app.named());

        let posted = app.named().len();
        assert_eq!(app.send(event, &body), Answer::Queued);
        app.work().await;
        assert_eq!((app.named().len(), lock(&queue.told).len()), (posted, 1), "{event}: a replayed delivery says nothing");
    }
}

/// The check is posted after the queue was told, so a queue that was down when mek answered is told on the retry.
#[tokio::test]
async fn a_queue_that_is_down_is_told_later() {
    let (app, _machines, queue) = other_queue("await format();").await;
    *lock(&queue.down) = 1;
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    app.work().await;
    let verdict = format!("mek success {}", sha(0x30));
    assert_eq!(*lock(&queue.told), [verdict]);
    assert_eq!(app.named().iter().filter(|n| **n == format!("mek success on {}", sha(0x30))).count(), 1, "{:?}", app.named());
}

/// Without a pipeline the queue is told of the check on `Cargo.lock`, and when mek gives up, of that.
#[tokio::test]
async fn a_queue_is_told_of_every_kind_of_answer() {
    let mut app = group_app(&lockfile("two"));
    let queue = Arc::new(FakeQueue::default());
    app.receiver.queues.push(queue.clone());
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    app.work().await;
    assert_eq!(*lock(&queue.told), [format!("{CHECK} failure {}", sha(0x30))]);

    let (app, _machines, queue) = other_queue("await format();").await;
    app.github.file_at(&sha(0x30), crate::pipeline::FILE, "await format();");
    app.github.trouble(Trouble::Broken("/repos/octo/repo/git/commits/"));
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    app.work().await;
    assert_eq!(*lock(&queue.told), [format!("mek failure {}", sha(0x30))], "not judged, and the queue doesn't wait for it");
}

/// A candidate that isn't made on the default branch would run a pipeline of its own choosing.
#[tokio::test]
async fn a_candidate_that_isnt_on_the_default_branch_is_not_judged() {
    let (app, machines, queue) = other_queue("await shellTest();").await;
    app.github.parents_of(&sha(0x30), &[sha(0x77)]);
    let (before, posted) = (lock(&machines.specs).len(), app.named().len());
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    app.work().await;
    assert_eq!((lock(&machines.specs).len(), app.named().len()), (before, posted));
    assert!(lock(&queue.told).is_empty());
}

/// Only a bot's pull request from the repository's own branch is offered to a queue, whatever its branch is called.
#[tokio::test]
async fn a_persons_or_a_forks_pull_request_is_never_a_candidate() {
    type Change = fn(&mut serde_json::Value);
    let (app, _machines, _queue) = other_queue("await format();").await;
    assert_eq!(app.send("pull_request", &draft(DRAFT)), Answer::Queued);
    assert!(matches!(app.waiting().as_slice(), [Kind::Group(_)]), "the group alone, not pull request 9 too");

    let cases: [(&str, Change); 5] = [
        ("a person", |b| b["pull_request"]["user"]["type"] = json!("User")),
        ("a fork", |b| b["pull_request"]["head"]["repo"]["full_name"] = json!("bot/repo")),
        ("a fork that is gone", |b| b["pull_request"]["head"]["repo"] = json!(null)),
        ("no author", |b| b["pull_request"]["user"] = json!(null)),
        ("another branch", |b| b["pull_request"]["head"]["ref"] = json!("feature")),
    ];
    for (name, change) in cases {
        let mut body = draft(DRAFT);
        change(&mut body);
        assert_eq!(app.send("pull_request", &body), Answer::Queued, "{name}");
        assert!(matches!(app.waiting().as_slice(), [Kind::Pull(pull)] if pull.number == 9), "{name}: looked at as any pull request");
    }
}

/// A push that deletes a branch, moves the default one or a tag, or is somebody else's, has no candidate.
#[tokio::test]
async fn only_a_queues_push_of_a_branch_to_a_commit_is_a_candidate() {
    let (app, _machines, _queue) = other_queue("await format();").await;
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    assert!(matches!(app.waiting().as_slice(), [Kind::Mirror, Kind::Group(_)]), "the mirror is still brought up to date");

    let mut tag = push(BRANCH, &sha(0x30), BOT);
    tag["ref"] = json!(format!("refs/tags/{BRANCH}"));
    let mut default = push(BRANCH, &sha(0x30), BOT);
    default["repository"]["default_branch"] = json!(BRANCH);
    let mut unknown = push(BRANCH, &sha(0x30), BOT);
    unknown["repository"]["default_branch"] = json!(null);
    let cases = [
        ("deleted", push(BRANCH, &"0".repeat(40), BOT)),
        ("no commit", push(BRANCH, "x", BOT)),
        ("a person's", push(BRANCH, &sha(0x30), "octocat")),
        ("another branch", push("feature", &sha(0x30), BOT)),
        ("a tag", tag),
        ("the default branch", default),
        ("no default branch", unknown),
    ];
    for (name, body) in cases {
        assert_eq!(app.send("push", &body), Answer::Queued, "{name}");
        assert!(!app.waiting().iter().any(|kind| matches!(kind, Kind::Group(_))), "{name}");
    }
}

/// With GitHub's queue alone, as mek is started, these deliveries mean what they did.
#[tokio::test]
async fn githubs_queue_takes_no_push_and_no_pull_request() {
    let (app, _machines) = queued_app("await format();").await;
    assert_eq!(app.send("push", &push(BRANCH, &sha(0x30), BOT)), Answer::Queued);
    assert_eq!(app.send("pull_request", &draft(DRAFT)), Answer::Queued);
    assert!(matches!(app.waiting().as_slice(), [Kind::Mirror, Kind::Pull(_)]));
}

/// A queue takes a pull request out when told to; GitHub's can't be told yet (mek#427), and is asked nothing.
#[tokio::test]
async fn a_queue_ejects_a_pull_request_where_it_can() {
    let (app, _machines, queue) = other_queue("await format();").await;
    let repository = crate::fake::repository();
    let github = app.worker.github.installation(crate::fake::INSTALLATION, &repository).await.expect("a token");
    let asked = app.github.requests();
    let known = queues();
    assert_eq!(known.len(), 1, "GitHub's alone");
    assert_eq!(known[0].eject(&github, 5, "lint failed").await.expect("an answer"), Ejected::Unsupported);
    assert_eq!(app.github.requests(), asked);
    let other = app.receiver.queues.last().expect("the fake");
    assert_eq!(other.eject(&github, 5, "lint failed").await.expect("an answer"), Ejected::Out);
    assert_eq!(*lock(&queue.out), [(5, "lint failed".to_owned())]);
}
