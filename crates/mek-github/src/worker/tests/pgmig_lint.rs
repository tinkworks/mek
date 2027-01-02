//! `pgmigLint()` (#570) from the webhook to the check: what of the base a machine is told, and what is no pass.

use super::{App, main_app, passing};
use crate::fake::{Trouble, sha};
use crate::pgmig_lint::{Base, Said};
use mek_machines::job::{Ending, Phases, Report, Spec};
use mek_machines::provider::Pool;
use std::sync::{Arc, Mutex};

const PROGRAM: &str = "await pgmigLint({ dir: \"db\" });";

/// A machine whose jobs all end with this exit code and log.
struct Lints {
    exit: i32,
    log: String,
    started: Mutex<Vec<(Spec, Option<Pool>)>>,
}

impl Lints {
    fn new(exit: i32, title: &str, warning: Option<&str>) -> Arc<Lints> {
        Lints::said(exit, &Said { title: title.to_owned(), warning: warning.map(str::to_owned), nolint: 0 })
    }

    fn said(exit: i32, said: &Said) -> Arc<Lints> {
        Arc::new(Lints { exit, log: format!("  db/2_b.sql:1:1: found\n{}\n", said.line()), started: Mutex::default() })
    }

    fn started(&self) -> Vec<(Spec, Option<Pool>)> {
        mek_core::clock::lock(&self.started).clone()
    }

    /// What the last machine was told of the base.
    fn base(&self) -> Base {
        let started = self.started();
        let (spec, pool) = started.last().expect("a machine");
        assert!(pool.is_none() && !spec.git && spec.prepare.is_empty(), "a clean machine, and no step with the network");
        assert!(spec.tree.is_some(), "the machine compares its files with the merge's tree");
        let [command @ .., base] = &spec.argv[..] else { panic!("no argv") };
        assert_eq!(command.join(" "), "mek tool pgmig-lint --dir db --limit-secs 600 --base");
        let mut base: Base = serde_json::from_str(base).expect("the base");
        // By the fake's own ids.
        assert!(base.files.contains_key("2_b.sql") && base.files.values().all(|id| !id.is_empty()), "{base:?}");
        base.files.clear();
        base
    }
}

impl crate::Machines for Lints {
    fn run(&self, _tenant: String, pool: Option<Pool>, _job: String, _size: mek_machines::Size, spec: Spec) -> crate::Running {
        mek_core::clock::lock(&self.started).push((spec, pool));
        let done = mek_machines::dispatch::Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: Some(Report {
                ending: if self.exit == 0 { Ending::Passed } else { Ending::Failed },
                exit: Some(self.exit),
                summary: "pgmigLint ended".to_owned(),
                phases: Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }),
            log: self.log.clone().into_bytes(),
            dropped: 0,
            cost: mek_machines::Cents(3),
            over: None,
            timing: mek_machines::dispatch::Timing::default(),
        };
        Box::pin(async move { Ok(done) })
    }
}

/// The base (3) has `db/1_a.sql`, and the merge (9) one more.
fn lint_app(lints: &Arc<Lints>) -> App {
    let (mut app, _) = main_app(&passing());
    app.worker.machines = Some(lints.clone());
    for at in [sha(3), sha(9)] {
        app.github.file_at(&at, crate::pipeline::FILE, PROGRAM);
        app.github.file_at(&at, "db/1_a.sql", "CREATE TABLE a (x int);");
    }
    app.github.file_at(&sha(9), "db/2_b.sql", "DROP TABLE a;");
    app
}

async fn pull(app: &App) -> String {
    app.deliver("opened");
    app.work().await;
    app.job("mek / pgmigLint", true).map_or_default(|(_, _, title, _)| title)
}

/// The levels are the base's: the change's `pgmig.toml` never reaches the machine's command.
#[tokio::test]
async fn a_machine_is_told_what_differs_and_the_bases_configuration() {
    let lints = Lints::new(1, "destructive/drop-table at db/2_b.sql:1:1", None);
    let app = lint_app(&lints);
    app.github.file_at(&sha(9), "pgmig.toml", "[lint.rules]\n\"destructive/drop-table\" = \"off\"\n");
    assert_eq!(pull(&app).await, "destructive/drop-table at db/2_b.sql:1:1");
    assert!(app.named().contains(&"mek failure".to_owned()), "{:?}", app.named());
    assert_eq!(lints.base(), Base { new: vec!["2_b.sql".to_owned()], ..Base::default() });

    let app = lint_app(&lints);
    app.github.file_at(&sha(3), "pgmig.toml", "# the base's");
    app.github.file_at(&sha(9), "pgmig.toml", "# the change's");
    app.github.file_at(&sha(9), "db/1_a.sql", "CREATE TABLE a (y int);");
    app.github.file_at(&sha(3), "db/0_z.sql", "SELECT 1;");
    app.github.file_at(&sha(9), "db/.3_c.sql", "SELECT 1;");
    app.github.file_at(&sha(9), "db/old/4_d.sql", "SELECT 1;");
    pull(&app).await;
    let names = |name: &str| vec![name.to_owned()];
    let base = Base {
        config: Some("# the base's".to_owned()),
        new: names("2_b.sql"),
        edited: names("1_a.sql"),
        gone: names("0_z.sql"),
        ignored: vec![".3_c.sql".to_owned(), "old/4_d.sql".to_owned()],
        ..Base::default()
    };
    assert_eq!(lints.base(), base);
}

#[tokio::test]
async fn a_warning_passes_and_is_shown() {
    let app = lint_app(&Lints::new(0, "Passed: 1 new migration", Some("naming/table at db/2_b.sql:1:1")));
    assert_eq!(pull(&app).await, "Passed with warnings: naming/table at db/2_b.sql:1:1");
    assert!(app.named().contains(&"mek success".to_owned()), "{:?}", app.named());
    let app = lint_app(&Lints::new(0, "Passed: 1 new migration", None));
    assert_eq!(pull(&app).await, "Passed: 1 new migration");
}

/// An author can cause a warning at will, here with a file that pgmig passes over: the title still says what is silenced.
#[tokio::test]
async fn a_warning_hides_no_nolint() {
    let title = "Passed: 1 new migration, 1 with pgmig:nolint".to_owned();
    for (file, warning) in [("db/.x.sql", "pgmig doesn't read .x.sql"), ("db/3_c.SQL", "pgmig doesn't read 3_c.SQL")] {
        let lints = Lints::said(0, &Said { title: title.clone(), warning: Some(warning.to_owned()), nolint: 1 });
        let app = lint_app(&lints);
        app.github.file_at(&sha(9), file, "SELECT 1;");
        assert_eq!(pull(&app).await, format!("Passed with warnings, 1 with pgmig:nolint: {warning}"));
        assert_eq!(lints.base().ignored, [file.trim_start_matches("db/")]);
    }
}

/// A call mek can't judge is refused before there is a job, and the verdict says why.
#[tokio::test]
async fn a_directory_without_migrations_and_a_mac_are_refused() {
    let lints = Lints::new(0, "Passed: no new migration", None);
    for (call, why) in [
        ("pgmigLint({ dir: \"nowhere\" })", "`nowhere` has no `.sql` migration, or isn't there"),
        ("pgmigLint({ dir: \"downs\" })", "`downs` has no `.sql` migration, or isn't there"),
        ("pgmigLint({ dir: \"odd\" })", "`1_?.sql` in `odd` is no regular file with a UTF-8 name"),
        ("pgmigLint({ dir: \"db\", on: \"mac\" })", "mek's own machines only"),
        ("pgmigLint({})", "`dir` is the path"),
    ] {
        let app = lint_app(&lints);
        app.github.file_at(&sha(9), "downs/1_a.down.sql", "SELECT 1;");
        app.github.file_at(&sha(9), "odd/1_\u{fffd}.sql", "SELECT 1;");
        app.github.file_at(&sha(9), crate::pipeline::FILE, &format!("await {call};"));
        pull(&app).await;
        assert_eq!(app.named(), ["mek failure"], "{call}");
        assert!(app.summary("mek").contains(why), "{call}: {}", app.summary("mek"));
    }
    let app = lint_app(&lints);
    app.github.file_at(&sha(9), crate::pipeline::FILE, "await pgmigLint({ dir: \"nowhere\", when: false }); await lockRules();");
    assert_eq!(pull(&app).await, "Skipped");
    assert_eq!(lints.started().len(), 0);
}

/// mek couldn't look: no refusal, and no answer about the change.
#[tokio::test]
async fn a_github_that_fails_is_no_refusal() {
    let lints = Lints::new(0, "Passed: 1 new migration", None);
    let app = lint_app(&lints);
    app.github.trouble(Trouble::Broken("/repos/octo/repo/contents/pgmig.toml"));
    pull(&app).await;
    assert_eq!(lints.started().len(), 0);
    assert!(!app.summary("mek").contains("pgmigLint: "), "{}", app.summary("mek"));
    assert!(!app.named().contains(&"mek success".to_owned()), "{:?}", app.named());
}

#[tokio::test]
async fn a_forks_migrations_have_no_machine() {
    let lints = Lints::new(0, "Passed: 1 new migration", None);
    let app = lint_app(&lints);
    app.github.fork(5);
    assert_eq!(pull(&app).await, "No machine");
    assert_eq!(lints.started().len(), 0);
}

/// Main's own run leaves the call out, and a pull request's answer counts for it again while the migrations at both ends and
/// the base's configuration are the same.
#[tokio::test]
async fn an_answer_is_reused_until_a_migration_or_the_bases_configuration_differs() {
    let lints = Lints::new(0, "Passed: 1 new migration", None);
    let app = lint_app(&lints);
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    assert_eq!(lints.started().len(), 0, "main's own run");
    pull(&app).await;
    assert_eq!(lints.started().len(), 1);
    // Each time a new merge commit of the same pull request, with one more difference; the last two are the base's, which is a
    // new commit then too.
    let mut base = vec![("db/1_a.sql", "CREATE TABLE a (x int);")];
    for (merge, at_base, path, machines) in [
        (0x91, false, "src/lib.rs", 1),
        (0x92, false, "db/2_b.down.sql", 1),
        (0x93, false, "pgmig.toml", 1),
        (0x94, false, "db/3_c.sql", 2),
        (0x95, true, "pgmig.toml", 3),
        (0x96, true, "db/2_b.sql", 4),
        // Passed over, so there is a warning to show.
        (0x97, false, "db/old/0_a.sql", 5),
    ] {
        app.github.file_at(&sha(merge), crate::pipeline::FILE, PROGRAM);
        app.github.file_at(&sha(merge), "db/1_a.sql", "CREATE TABLE a (x int);");
        app.github.file_at(&sha(merge), "db/2_b.sql", "DROP TABLE a;");
        if at_base {
            base.push((path, "-- another"));
            app.github.file_at(&sha(merge), "db/3_c.sql", "-- another");
        } else {
            app.github.file_at(&sha(merge), path, "-- another");
        }
        let onto = if base.len() == 1 { sha(3) } else { sha(merge + 0x10) };
        for (path, text) in &base {
            app.github.file_at(&onto, path, text);
        }
        app.github.pull(5, &sha(2), &onto, &sha(1));
        app.github.merge(5, &sha(merge));
        app.deliver("synchronize");
        app.work().await;
        assert_eq!(lints.started().len(), machines, "{path}, at the base: {at_base}: {:?}", app.named());
    }
}
