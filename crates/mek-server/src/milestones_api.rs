//! `GET /api/app/repositories/{owner}/{repo}/milestones` and `.../milestones/{number}`: a configured repository's
//! milestones and the issues in one, read from GitHub as they are asked (`mek_github::pulls`) and not stored. Behind
//! the same gate, turns and deadline as `pulls_api`, and as sparing of GitHub's budget; nothing runs on a timer.
//!
//! Titles and descriptions are passed on as data, and nothing here acts on them. A request that says an agent asks is
//! told no word of an issue from outside, also of an accepted one: what was accepted isn't looked up here.
#![deny(clippy::arithmetic_side_effects)]

use crate::pulls_api::{asked, bad, read, reads, refuse, why};
use crate::read_api::SignedIn;
use crate::settings::ACTING_AS;
use crate::state::AppState;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use mek_github::pulls::Refused;
use mek_ux::wire;

fn missing() -> Response {
    refuse(StatusCode::NOT_FOUND, "not_found", "no such milestone")
}

fn said(refused: &Refused) -> Response {
    match refused {
        Refused::Missing => missing(),
        // The installation hasn't accepted "Issues", or the repository has none.
        Refused::Github(mek_github::Error::Status { status, .. }) if matches!(status.as_u16(), 403 | 410 | 422) => {
            tracing::warn!(error = %refused, "GitHub refused the App a repository's milestones");
            let message = "the GitHub App may not read this repository's issues";
            refuse(StatusCode::SERVICE_UNAVAILABLE, wire::ISSUES_REFUSED, message)
        }
        _ => why(refused),
    }
}

pub(crate) async fn milestones(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (open, page) = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return bad(why),
    };
    read(&state, async {
        let page = reads(&state)?.milestones(&format!("{owner}/{repo}"), open, page).await.map_err(|refused| said(&refused))?;
        Ok(wire::Milestones::clone(&page))
    })
    .await
}

pub(crate) async fn milestone(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, milestone)): Path<(String, String, String)>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let (open, page) = match asked(query.as_deref()) {
        Ok(asked) => asked,
        Err(why) => return bad(why),
    };
    read(&state, async {
        let number = wire::github_number(&milestone).ok_or_else(missing)?;
        let detail = reads(&state)?.milestone(&format!("{owner}/{repo}"), number, open, page).await;
        let detail = wire::MilestoneDetail::clone(&*detail.map_err(|refused| said(&refused))?);
        Ok(if headers.contains_key(ACTING_AS) { detail.for_agent() } else { detail })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::tests::{NOW, access, token};
    use crate::{Config, router};
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use mek_core::clock::Fake;
    use mek_github::fake::FakeGithub;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt;

    const REPO: &str = "octo/repo";

    struct Served {
        app: Router,
        github: Arc<FakeGithub>,
    }

    /// Milestone 1 half done, 2 hardly begun and 3 closed; of 1's, issue 10 is open, 11 closed and 12 a pull request.
    fn served(with_access: bool, with_app: bool) -> Served {
        let clock = Arc::new(Fake::at_unix(NOW));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = mek_github::start(settings, github.clone(), clock.clone(), mek_client::TokioSleeper);
        for (number, state, open, closed) in [(1, "open", 2, 1), (2, "open", 9, 1), (3, "closed", 0, 4)] {
            github.milestone(json!({
                "number": number, "title": format!("M{number} <b>x</b>"), "description": null, "state": state,
                "open_issues": open, "closed_issues": closed, "due_on": "2027-01-30T00:00:00Z",
            }));
        }
        for (number, state) in [(10, "open"), (11, "closed"), (12, "open")] {
            let mut issue = json!({
                "id": number, "number": number, "title": format!("issue {number}"), "state": state,
                "milestone": {"number": 1, "title": "M1"}, "updated_at": "2026-12-01T00:00:00Z",
            });
            if number == 12 {
                issue["pull_request"] = json!({"url": "x"});
            }
            github.listed_issue(issue);
        }
        let config = Config {
            access: with_access.then(|| Arc::new(access(Fake::at_unix(NOW)).0)),
            github: with_app.then_some(receiver),
            clock,
            request_timeout: Duration::from_secs(600),
            ..Config::default()
        };
        Served { app: router(AppState::new(config)), github }
    }

    impl Served {
        async fn ask(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
            let mut req = Request::builder().uri(path);
            if let Some(token) = token {
                req = req.header(crate::access::HEADER, token);
            }
            let response = self.app.clone().oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        async fn read<T: DeserializeOwned>(&self, path: &str) -> T {
            let (status, body) = self.ask(path, Some(&token("owner@example.com"))).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            serde_json::from_value(body).expect("the wire type")
        }
    }

    #[tokio::test]
    async fn only_an_admin_reads_and_a_refusal_costs_github_nothing() {
        let here = served(true, true);
        let admin = token("owner@example.com");
        let paths = [wire::milestones(REPO, None, None), wire::milestone(REPO, 1, None, None)];
        for path in &paths {
            for refused in [None, Some("not a token".to_owned()), Some(token("stranger@example.com"))] {
                assert_eq!(here.ask(path, refused.as_deref()).await.0, StatusCode::FORBIDDEN, "{path}");
            }
            for off in [served(false, true), served(true, false)] {
                assert_eq!(off.ask(path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
            }
        }
        let base = &paths[0];
        for (path, expected) in [
            (format!("{base}?state=all"), StatusCode::BAD_REQUEST),
            (format!("{base}?after=0"), StatusCode::BAD_REQUEST),
            (format!("{base}/1?after=x"), StatusCode::BAD_REQUEST),
            (format!("{base}/0"), StatusCode::NOT_FOUND),
            (format!("{base}/1%3Fa=b"), StatusCode::NOT_FOUND),
            (wire::milestones("octo/other", None, None), StatusCode::NOT_FOUND),
            (wire::milestone("octo/..%2Frepo", 1, None, None), StatusCode::NOT_FOUND),
        ] {
            assert_eq!(here.ask(&path, Some(&admin)).await.0, expected, "{path}");
        }
        assert_eq!(here.github.requests(), 0);
    }

    #[tokio::test]
    async fn the_least_done_leads_and_a_milestone_has_its_issues_alone() {
        let here = served(true, true);
        let open: wire::Milestones = here.read(&wire::milestones(REPO, None, None)).await;
        assert_eq!(open.milestones.iter().map(|m| (m.number, m.open, m.closed)).collect::<Vec<_>>(), [(2, 9, 1), (1, 2, 1)]);
        assert_eq!((open.milestones[1].title.as_str(), open.next), ("M1 <b>x</b>", None));
        assert!(open.milestones[0].due_ms.is_some());
        let closed: wire::Milestones = here.read(&wire::milestones(REPO, Some("closed"), None)).await;
        assert_eq!(closed.milestones.iter().map(|m| m.number).collect::<Vec<_>>(), [3]);

        let one: wire::MilestoneDetail = here.read(&wire::milestone(REPO, 1, None, None)).await;
        assert_eq!((one.milestone.number, one.issues.iter().map(|i| i.number).collect::<Vec<_>>()), (1, vec![10]));
        let done: wire::MilestoneDetail = here.read(&wire::milestone(REPO, 1, Some("closed"), None)).await;
        assert_eq!(done.issues.iter().map(|i| i.number).collect::<Vec<_>>(), [11]);
        let asked = here.github.requests();
        let _: wire::MilestoneDetail = here.read(&wire::milestone(REPO, 1, None, None)).await;
        assert_eq!(here.github.requests(), asked, "handed out again");
        let (status, body) = here.ask(&wire::milestone(REPO, 77, None, None), Some(&token("owner@example.com"))).await;
        assert_eq!((status, &body["error"]["message"]), (StatusCode::NOT_FOUND, &json!("no such milestone")));
    }

    /// What was accepted isn't looked up here, so an outsider's issue is withheld from an agent in any case.
    #[tokio::test]
    async fn an_agent_is_told_no_word_of_a_milestones_issue_from_outside() {
        let here = served(true, true);
        here.github.listed_issue(json!({
            "id": 13, "number": 13, "title": "a member's", "state": "open", "milestone": {"number": 1, "title": "M1"},
            "author_association": "MEMBER", "updated_at": "2026-12-02T00:00:00Z",
        }));
        let path = wire::milestone(REPO, 1, None, None);
        // First as a person: the kept answer isn't handed to the agent.
        let seen: wire::MilestoneDetail = here.read(&path).await;
        assert!(seen.issues.iter().any(|i| i.title == "issue 10" && i.outside && !i.withheld));
        let request = Request::builder().uri(&path).header(crate::access::HEADER, token("owner@example.com")).header(ACTING_AS, "agent");
        let answer = here.app.clone().oneshot(request.body(Body::empty()).expect("request")).await.expect("response");
        let told = axum::body::to_bytes(answer.into_body(), usize::MAX).await.expect("body");
        let told: wire::MilestoneDetail = serde_json::from_slice(&told).expect("the wire type");
        let mut issues: Vec<_> = told.issues.iter().map(|i| (i.number, i.title.as_str(), i.withheld)).collect();
        issues.sort_unstable();
        assert_eq!(issues, [(10, "", true), (13, "a member's", false)]);
    }

    #[tokio::test]
    async fn a_page_of_pull_requests_alone_still_leads_on() {
        let here = served(true, true);
        for number in 100..150 {
            here.github.listed_issue(json!({
                "id": number, "number": number, "title": "p", "state": "open", "milestone": {"number": 1, "title": "M1"},
                "updated_at": "2026-12-01T00:00:00Z", "pull_request": {"url": "x"},
            }));
        }
        let first: wire::MilestoneDetail = here.read(&wire::milestone(REPO, 1, None, None)).await;
        assert_eq!((first.issues.len(), first.next.as_deref()), (0, Some("2")));
        let second: wire::MilestoneDetail = here.read(&wire::milestone(REPO, 1, None, Some("2"))).await;
        assert_eq!((second.issues.len(), second.next), (1, None));
    }

    #[tokio::test]
    async fn without_the_permission_it_says_so_and_a_low_budget_says_when() {
        let admin = token("owner@example.com");
        let here = served(true, true);
        here.github.refuse_issues_token();
        let (status, body) = here.ask(&wire::milestones(REPO, None, None), Some(&admin)).await;
        assert_eq!((status, &body["error"]["code"]), (StatusCode::SERVICE_UNAVAILABLE, &json!(wire::ISSUES_REFUSED)));

        let here = served(true, true);
        here.github.remaining(10, NOW + 600);
        let _: wire::Milestones = here.read(&wire::milestones(REPO, None, None)).await;
        let (status, body) = here.ask(&wire::milestone(REPO, 1, None, None), Some(&admin)).await;
        assert_eq!((status, &body["error"]["code"]), (StatusCode::SERVICE_UNAVAILABLE, &json!(wire::GITHUB_BUDGET_LOW)));
    }
}
