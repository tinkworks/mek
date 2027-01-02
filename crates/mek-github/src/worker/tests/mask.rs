//! What a machine's job prints and reports is masked in the stored answer and in every check (#550).

use super::*;
use crate::scrub::MASK;
use mek_core::clock::lock;
use mek_machines::job::{Ending, Phases, Report};

/// Machines whose every job fails with this log and summary, or gets no machine for this reason.
struct Printing(std::sync::Mutex<Result<(Vec<u8>, String), String>>);

impl crate::Machines for Printing {
    fn run(
        &self,
        _tenant: String,
        _pool: Option<mek_machines::provider::Pool>,
        _job: String,
        _size: mek_machines::Size,
        _spec: mek_machines::job::Spec,
    ) -> crate::Running {
        let done = lock(&self.0).clone().map(|(log, summary)| mek_machines::dispatch::Done {
            id: "job00001".to_owned(),
            machine: mek_machines::MachineId("m1".to_owned()),
            report: Some(Report {
                ending: Ending::Failed,
                exit: Some(1),
                summary,
                phases: Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            }),
            log,
            dropped: 0,
            cost: mek_machines::Cents(3),
            over: None,
            timing: mek_machines::dispatch::Timing::default(),
        });
        Box::pin(async move { done })
    }
}

#[tokio::test]
async fn a_secret_a_job_prints_is_in_no_answer_and_no_check() {
    let token = format!("ghs_{}", "a1B2c3D4e5F6g7H8i9J0".repeat(2));
    let ways = [
        Ok((format!("step one\npushing with {token}\nerror: refused\n").into_bytes(), "the tests ran".to_owned())),
        Ok((b"error: refused\n".to_vec(), format!("the tests ran with {token}"))),
        Err(format!("the provider said {token}")),
    ];
    for way in ways {
        let mut app = pipeline_app("await test({ report: \"tests\" });", &lockfile("three"));
        app.worker.machines = Some(Arc::new(Printing(std::sync::Mutex::new(way.clone()))));
        app.deliver("opened");
        app.work().await;
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        let stored = job_of(&jobs, "test").answer.clone().expect("an answer");
        let kept = format!("{}\n{:?}", stored.summary, stored.log);
        assert!(kept.contains(MASK) && !kept.contains(&token), "{way:?}: {kept}");
        assert!(!stored.value.to_string().contains(&token), "{way:?}: {}", stored.value);
        let checks = app.github.checks();
        let said = |name: &str| checks.iter().rev().find(|c| c["name"] == name).expect("the check")["output"].to_string();
        for name in ["mek", "mek / tests"] {
            assert!(said(name).contains(MASK), "{way:?}: {name}: {}", said(name));
        }
        assert!(checks.iter().all(|c| !c.to_string().contains(&token)), "{way:?}: {checks:?}");
        if way.is_ok() {
            assert!(said("mek").contains("error: refused"), "the rest of the log is there: {}", said("mek"));
        }
    }
}
