//! The routes a machine's `mek job` talks to (`mek_machines::job`): its spec, its log in pieces and its
//! report. On the public router, because a machine is anywhere: a Fly app of a tenant's, or a runner on
//! someone's own computer (#231). Off unless `MEK_MACHINE_SECRET` is set.
//!
//! Each route checks the job's token (an HMAC of its id) in constant time before it reads a byte of
//! the body, and refuses an unknown job the same way as a wrong token, so a stranger learns nothing.
//! The jobs themselves are on a [`Board`].

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
pub use mek_machines::board::Board;
use mek_machines::job::{MAX_PIECE, Report};
use serde_json::json;

use crate::state::AppState;

/// The largest report body.
const MAX_REPORT: usize = 16 << 10;

fn known(board: &Board, id: &str, headers: &HeaderMap) -> bool {
    let presented = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    presented.is_some_and(|presented| board.known(id, presented))
}

fn refused() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response()
}

fn board(state: &AppState) -> Option<&Arc<Board>> {
    state.0.machine_jobs.as_ref()
}

/// `GET /machine/jobs/{id}`: the spec.
pub(crate) async fn spec(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let Some(board) = board(&state) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    match board.ask(&id) {
        Some(spec) => Json(spec).into_response(),
        None => refused(),
    }
}

/// `POST /machine/jobs/{id}/crates-token`: what the job's crates are fetched with through muztazh
/// ([`Board::crates_answer`]), once; a 410 after that, and for a job that has none.
pub(crate) async fn crates_token(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let Some(board) = board(&state) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    match board.crates_answer(&id).await {
        Some(answer) => ([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response(),
        None => StatusCode::GONE.into_response(),
    }
}

/// `DELETE /machine/jobs/{id}/crates-token`: the job needs none, so there is none for it any more ([`Board::no_crates_answer`]).
pub(crate) async fn no_crates_token(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let Some(board) = board(&state) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    board.no_crates_answer(&id);
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /machine/seats/{machine}`: which job reused machine `machine` was started for, with that job's token and
/// spec, for the machine's own token ([`Board::seated`]). A machine this mek started for no job is told so with a
/// 410. Anything else is refused as an unknown job is: a machine then asks again, as this mek may not know its job
/// yet (`mek_runs::handover`).
pub(crate) async fn seat(State(state): State<AppState>, Path(machine): Path<String>, headers: HeaderMap) -> Response {
    let Some(board) = board(&state) else { return refused() };
    let presented = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    match presented.and_then(|presented| board.seated(&machine, presented)) {
        Some(seat) => Json(seat).into_response(),
        None if presented.is_some_and(|presented| board.is_spare(&machine, presented)) => StatusCode::GONE.into_response(),
        None => refused(),
    }
}

/// `POST /machine/jobs/{id}/log`: the next piece of the log, at most [`MAX_PIECE`] bytes.
pub(crate) async fn log(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Response {
    let Some(board) = board(&state) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_PIECE).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "too_large"}))).into_response();
    };
    if !board.append(&id, &bytes) {
        return refused();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /machine/jobs/{id}/blobs/{hash}`: a file of the job's overlay (a box run, #278), from the daemon's store. Only
/// a hash the job's own overlay names: a job's token reads no other blob.
pub(crate) async fn blob(State(state): State<AppState>, Path((id, hash)): Path<(String, String)>, headers: HeaderMap) -> Response {
    let (Some(board), Some(daemon)) = (board(&state), state.0.daemon.as_ref()) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    let named = board.spec(&id).is_some_and(|spec| spec.overlay.iter().any(|f| f.sha256.as_deref() == Some(hash.as_str())));
    if !named {
        return refused();
    }
    match daemon.store.blob(&hash).await {
        Ok(Some(bytes)) => ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(),
        Ok(None) => refused(),
        Err(error) => {
            tracing::warn!(%error, "a box run's blob couldn't be read");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "store"}))).into_response()
        }
    }
}

/// `POST /machine/jobs/{id}/report`: the job's end. A second report changes nothing.
pub(crate) async fn report(State(state): State<AppState>, Path(id): Path<String>, headers: HeaderMap, body: Body) -> Response {
    let Some(board) = board(&state) else { return refused() };
    if !known(board, &id, &headers) {
        return refused();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REPORT).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "too_large"}))).into_response();
    };
    let Ok(report) = serde_json::from_slice::<Report>(&bytes) else {
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error": "malformed"}))).into_response();
    };
    if let Some(boxes) = &state.0.boxes {
        boxes.reported(&id, &report).await;
    }
    if !board.finish(&id, report) {
        return refused();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::Request;
    use std::time::Duration;

    use mek_machines::job::{self, Ending, MAX_LOG, Phases, Source, Spec};
    use tower::ServiceExt;

    use super::*;
    use crate::state::Config;

    fn spec(id: &str) -> Spec {
        Spec {
            id: id.to_owned(),
            function: "test".to_owned(),
            source: Source::Tarball { url: "https://example.invalid/t".to_owned(), token: "t".to_owned(), commit: "abc".to_owned() },
            workspace: String::new(),
            prepare: vec![],
            fetch: mek_machines::fetch::Fetch::default(),
            argv: vec!["true".to_owned()],
            env: BTreeMap::new(),
            time_limit_secs: 60,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: mek_machines::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        }
    }

    fn app(board: Arc<Board>) -> axum::Router {
        crate::api::router(AppState::new(Config { machine_jobs: Some(board), ..Config::default() }))
    }

    fn req(method: &str, uri: &str, token: Option<&str>, body: impl Into<Body>) -> Request<Body> {
        let mut r = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            r = r.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        r.body(body.into()).expect("request")
    }

    #[tokio::test]
    async fn a_machine_reads_its_spec_sends_its_log_and_reports_once() {
        let board = Arc::new(Board::new(b"secret".to_vec()));
        let posted = board.post(spec("aaaaaaa1"));
        let token = posted.token.clone();
        let app = app(board.clone());

        let r = app.clone().oneshot(req("GET", "/machine/jobs/aaaaaaa1", Some(&token), Body::empty())).await.expect("spec");
        assert_eq!(r.status(), StatusCode::OK);
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.expect("body");
        assert_eq!(serde_json::from_slice::<Spec>(&body).expect("spec"), spec("aaaaaaa1"));

        for piece in ["compiling\n", "ok\n"] {
            let r = app.clone().oneshot(req("POST", "/machine/jobs/aaaaaaa1/log", Some(&token), piece)).await.expect("log");
            assert_eq!(r.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(board.log("aaaaaaa1"), Some((b"compiling\nok\n".to_vec(), 0)));

        let report = Report {
            ending: Ending::Passed,
            exit: Some(0),
            summary: "12 tests".to_owned(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        let later = Report { ending: Ending::Failed, ..report.clone() };
        for r in [&report, &later] {
            let body = serde_json::to_vec(r).expect("json");
            let r = app.clone().oneshot(req("POST", "/machine/jobs/aaaaaaa1/report", Some(&token), body)).await.expect("report");
            assert_eq!(r.status(), StatusCode::NO_CONTENT);
        }
        assert_eq!(posted.report(Duration::from_secs(1)).await, Some(report));
    }

    #[tokio::test]
    async fn a_reused_machine_asks_for_its_seat_with_its_own_token() {
        let board = Arc::new(Board::new(b"secret".to_vec()));
        let posted = board.post(spec("aaaaaaa1"));
        board.seat("148e21ea7e5089", "aaaaaaa1");
        let app = app(board.clone());
        let mine = board.machine_token("148e21ea7e5089");
        let r = app.clone().oneshot(req("GET", "/machine/seats/148e21ea7e5089", Some(&mine), Body::empty())).await.expect("seat");
        assert_eq!(r.status(), StatusCode::OK);
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.expect("body");
        let seat: job::Seat = serde_json::from_slice(&body).expect("seat");
        assert_eq!((seat.job.as_str(), seat.token.as_str(), seat.spec), ("aaaaaaa1", posted.token.as_str(), spec("aaaaaaa1")));

        let other = board.machine_token("2c8f9a1b7d3e46");
        for token in [None, Some("nope"), Some(other.as_str()), Some(posted.token.as_str())] {
            let r = app.clone().oneshot(req("GET", "/machine/seats/148e21ea7e5089", token, Body::empty())).await.expect("call");
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{token:?}");
        }
        board.forget("aaaaaaa1");
        let r = app.clone().oneshot(req("GET", "/machine/seats/148e21ea7e5089", Some(&mine), Body::empty())).await.expect("call");
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "the job is over");

        // A spare started to pull an image is told there is nothing to wait for; a stranger learns nothing.
        board.spare("148e21ea7e5089");
        for (token, status) in [(mine.as_str(), StatusCode::GONE), (other.as_str(), StatusCode::NOT_FOUND)] {
            let r = app.clone().oneshot(req("GET", "/machine/seats/148e21ea7e5089", Some(token), Body::empty())).await.expect("call");
            assert_eq!(r.status(), status);
        }
        board.seat("148e21ea7e5089", "aaaaaaa2");
        let r = app.oneshot(req("GET", "/machine/seats/148e21ea7e5089", Some(&mine), Body::empty())).await.expect("call");
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "a spare that was given a job is no spare");
    }

    #[tokio::test]
    async fn a_wrong_token_another_jobs_token_and_an_unknown_job_are_refused_alike() {
        let board = Arc::new(Board::new(b"secret".to_vec()));
        let a = board.post(spec("aaaaaaa1"));
        let b = board.post(spec("aaaaaaa2"));
        let app = app(board.clone());
        let stranger = job::token(b"secret", "aaaaaaa3");
        for (uri, token) in [
            ("/machine/jobs/aaaaaaa1", None),
            ("/machine/jobs/aaaaaaa1", Some("nope")),
            ("/machine/jobs/aaaaaaa1", Some(b.token.as_str())),
            ("/machine/jobs/aaaaaaa3", Some(stranger.as_str())),
        ] {
            let r = app.clone().oneshot(req("GET", uri, token, Body::empty())).await.expect("call");
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{uri} {token:?}");
        }
        board.forget("aaaaaaa1");
        let r = app.clone().oneshot(req("GET", "/machine/jobs/aaaaaaa1", Some(&a.token), Body::empty())).await.expect("call");
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(a.report(Duration::from_millis(10)).await, None);
    }

    #[tokio::test]
    async fn a_long_log_keeps_its_first_bytes_and_counts_the_rest() {
        let board = Arc::new(Board::new(b"secret".to_vec()));
        let posted = board.post(spec("aaaaaaa1"));
        let app = app(board.clone());
        let piece = vec![b'x'; MAX_PIECE];
        let pieces = MAX_LOG / MAX_PIECE + 1;
        for _ in 0..pieces {
            let r = app.clone().oneshot(req("POST", "/machine/jobs/aaaaaaa1/log", Some(&posted.token), piece.clone())).await.expect("log");
            assert_eq!(r.status(), StatusCode::NO_CONTENT);
        }
        let (log, dropped) = board.log("aaaaaaa1").expect("log");
        assert_eq!((log.len(), dropped), (MAX_LOG, MAX_PIECE));
        let too_big = vec![b'x'; MAX_PIECE + 1];
        let r = app.oneshot(req("POST", "/machine/jobs/aaaaaaa1/log", Some(&posted.token), too_big)).await.expect("log");
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn without_a_secret_the_routes_are_not_there() {
        let app = crate::api::router(AppState::new(Config::default()));
        let r = app.oneshot(req("GET", "/machine/jobs/aaaaaaa1", Some("x"), Body::empty())).await.expect("call");
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// Without muztazh there is none for any job, and a stranger learns no more than of the other routes.
    #[tokio::test]
    async fn a_jobs_crates_token_is_for_its_own_token_only() {
        let board = Arc::new(Board::new(b"secret".to_vec()));
        let posted = board.post(spec("aaaaaaa1"));
        let app = app(board);
        for (token, status) in [(None, 404), (Some("nope"), 404), (Some(posted.token.as_str()), 410)] {
            let r = app.clone().oneshot(req("POST", "/machine/jobs/aaaaaaa1/crates-token", token, Body::empty())).await.expect("call");
            assert_eq!(r.status().as_u16(), status, "{token:?}");
            let status = if status == 410 { 204 } else { status };
            let r = app.clone().oneshot(req("DELETE", "/machine/jobs/aaaaaaa1/crates-token", token, Body::empty())).await.expect("call");
            assert_eq!(r.status().as_u16(), status, "{token:?}");
        }
    }
}
