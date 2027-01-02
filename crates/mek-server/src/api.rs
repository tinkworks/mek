use crate::account_pages;
use crate::accounts;
use crate::bodies::Unread;
use crate::checks;
use crate::daemon;
use crate::error::ApiError;
use crate::grants;
use crate::limits;
use crate::people;
use crate::provenance;
use crate::requests;
use crate::sessions;
use crate::settings;
use crate::state::AppState;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use mek_github::{Answer, Signature};
use serde::Serialize;
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::request_id::{MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// The trust ladder and vouches (`people`), only with `MEK_API_TOKENS`.
fn people_routes(app: Router<AppState>) -> Router<AppState> {
    use people::{
        accept_transfer, hide, lift, limit, list, log, queue, report_on, retract, set, set_agent, show, start_transfer, statement_log,
        statements, transfer, undo, view, vouch_for, withdraw_transfer,
    };
    app.route("/api/owners/{owner}/people", get(list))
        .route("/api/owners/{owner}/people/{who}", get(view).put(set))
        .route("/api/owners/{owner}/people/{who}/agents/{agent}", put(set_agent))
        .route("/api/owners/{owner}/people/{who}/limit", get(limit).delete(lift))
        .route("/api/owners/{owner}/people/{who}/log", get(log))
        .route("/api/owners/{owner}/actions/{id}/undo", post(undo))
        .route("/api/owners/{owner}/transfer", get(transfer).put(start_transfer).delete(withdraw_transfer))
        .route("/api/owners/{owner}/transfer/accept", post(accept_transfer))
        .route("/api/repos/{owner}/{repo}/vouches", post(vouch_for))
        .route("/api/repos/{owner}/{repo}/reports", post(report_on))
        .route("/api/repos/{owner}/{repo}/people/{who}/statements", get(statements))
        .route("/api/repos/{owner}/{repo}/queue", get(queue))
        .route("/api/repos/{owner}/{repo}/statements/{id}/retract", post(retract))
        .route("/api/repos/{owner}/{repo}/statements/{id}/hide", post(hide))
        .route("/api/repos/{owner}/{repo}/statements/{id}/unhide", post(show))
        .route("/api/repos/{owner}/{repo}/statements/{id}/log", get(statement_log))
}

/// The stored settings (`settings`), only with `MEK_API_TOKENS`.
fn settings_routes(app: Router<AppState>) -> Router<AppState> {
    use settings::{owner_delete, owner_get, owner_list, owner_log, owner_put, repo_delete, repo_get, repo_list, repo_log, repo_put};
    app.route("/api/owners/{owner}/settings", get(owner_list))
        .route("/api/owners/{owner}/settings/log", get(owner_log))
        .route("/api/owners/{owner}/settings/{key}", get(owner_get).put(owner_put).delete(owner_delete))
        .route("/api/repos/{owner}/{repo}/settings", get(repo_list))
        .route("/api/repos/{owner}/{repo}/settings/log", get(repo_log))
        .route("/api/repos/{owner}/{repo}/settings/{key}", get(repo_get).put(repo_put).delete(repo_delete))
}

/// The roles accounts have in a tenant (`grants`), only with `MEK_API_TOKENS` and `MEK_ACCOUNTS=open`.
fn access_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/owners/{owner}/access", get(grants::list))
        .route("/api/owners/{owner}/access/{account}", put(grants::give).delete(grants::take))
}

/// The monthly spending limits (`limits`), only with `MEK_API_TOKENS`.
fn limit_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/owners/{owner}/limits", get(limits::list))
        .route("/api/owners/{owner}/limits/{of}", put(limits::put))
        .route("/api/owners/{owner}/limits/{of}/log", get(limits::log))
}

/// mek's runs, as the page and as the app's JSON (`read_api`): only with a run store, and behind the pages' gate.
fn run_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/runs/", get(crate::runs::page))
        .route("/api/app/repositories", get(crate::read_api::repositories))
        .route("/api/app/runs", get(crate::read_api::runs))
        .route("/api/app/runs/{id}", get(crate::read_api::run))
        .route("/api/app/runs/{id}/jobs/{job}/log", get(crate::read_api::log))
}

/// The configured repositories' code for the app, from mek's git mirrors (`code_api`): only with mirrors, and
/// behind the pages' gate.
fn code_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/app/mirrors", get(crate::read_api::mirrors))
        .route("/api/app/repositories/{owner}/{repo}/refs", get(crate::code_api::refs))
        .route("/api/app/repositories/{owner}/{repo}/tree", get(crate::code_api::tree))
        .route("/api/app/repositories/{owner}/{repo}/file", get(crate::code_api::file))
        .route("/api/app/repositories/{owner}/{repo}/commits", get(crate::code_api::commits))
}

/// `git clone` and `git fetch` (`git_http`), where `{repo}` is `name.git` or `name`, and what `mek repo view` shows
/// (`repo_api`): only with mirrors and `MEK_API_TOKENS`.
fn git_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/repos/{owner}/{repo}", get(crate::repo_api::view))
        .route("/{owner}/{repo}/info/refs", get(crate::git_http::info_refs))
        .route("/{owner}/{repo}/git-upload-pack", post(crate::git_http::upload_pack))
}

/// The configured repositories' pull requests and milestones (`milestones_api`) for the app, read from GitHub (`pulls_api`): only with the GitHub
/// App, and behind the pages' gate.
fn pull_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/app/repositories/{owner}/{repo}/pulls", get(crate::pulls_api::pulls))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}", get(crate::pulls_api::pull))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/checks", get(crate::pulls_api::checks))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/conversation", get(crate::pulls_api::conversation))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/files", get(crate::pulls_api::files))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/patch", get(crate::pulls_api::patch))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/stack", get(crate::pulls_api::stack))
        .route("/api/app/repositories/{owner}/{repo}/milestones", get(crate::milestones_api::milestones))
        .route("/api/app/repositories/{owner}/{repo}/milestones/{number}", get(crate::milestones_api::milestone))
}

/// The configured repositories' issues for the app, from mek's store (`issues_api`): only with the GitHub App, and
/// behind the pages' gate.
fn issue_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/app/repositories/{owner}/{repo}/issues", get(crate::issues_api::issues))
        .route("/api/app/repositories/{owner}/{repo}/issues/{number}", get(crate::issues_api::issue))
}

/// GitHub's shapes, only with `MEK_API_TOKENS` and a run store: a commit's checks (`checks`) and, with the GitHub App,
/// a repository, its pull requests and its code (`github_api`). Another method on the latter's paths is a 501, as every GitHub API shape mek doesn't serve.
fn github_routes(app: Router<AppState>, with_app: bool) -> Router<AppState> {
    use crate::github_api::{branch, commit, commit_pulls, compare, contents, pull, pull_list, pulls, repository, top, tree};
    let app = app
        .route("/repos/{owner}/{repo}/commits/{ref}/check-runs", get(checks::check_runs))
        .route("/repos/{owner}/{repo}/commits/{ref}/status", get(checks::status));
    if !with_app {
        return app;
    }
    app.route("/repos/{owner}/{repo}", get(repository).fallback(fallback))
        .route("/repos/{owner}/{repo}/branches/{*branch}", get(branch).fallback(fallback))
        .route("/repos/{owner}/{repo}/commits/{ref}", get(commit).fallback(fallback))
        .route("/repos/{owner}/{repo}/commits/{ref}/pulls", get(commit_pulls).fallback(fallback))
        .route("/repos/{owner}/{repo}/compare/{*range}", get(compare).fallback(fallback))
        .route("/repos/{owner}/{repo}/contents", get(top).fallback(fallback))
        .route("/repos/{owner}/{repo}/contents/", get(top).fallback(fallback))
        .route("/repos/{owner}/{repo}/contents/{*path}", get(contents).fallback(fallback))
        .route("/repos/{owner}/{repo}/git/trees/{*ref}", get(tree).fallback(fallback))
        .route("/repos/{owner}/{repo}/pulls", get(pulls).fallback(fallback))
        .route("/repos/{owner}/{repo}/pulls/{number}", get(pull).fallback(fallback))
        .route("/repos/{owner}/{repo}/pulls/{number}/{list}", get(pull_list).fallback(fallback))
}

/// The app's routes that depend on what is set up: [`code_routes`] only with mirrors, [`pull_routes`] only with the
/// GitHub App, [`act_routes`] only with the second one.
fn repository_routes(mut app: Router<AppState>, state: &AppState) -> Router<AppState> {
    if state.0.code.is_some() {
        app = code_routes(app);
    }
    if state.0.github.is_some() {
        app = pull_routes(app);
        if state.0.issues.is_some() {
            app = issue_routes(app);
        }
    }
    if state.0.act.is_some() {
        app = act_routes(app);
        if state.0.github.is_some() {
            app = write_routes(app);
        }
    }
    app
}

/// Signing in to GitHub, to act there as oneself (`act`): only with the second GitHub App, and behind the pages' gate.
fn act_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/auth/github/start", get(crate::act::start))
        .route("/auth/github/callback", get(crate::act::callback))
        .route("/api/app/github", get(crate::act::session))
        .route("/api/app/github/signout", post(crate::act::sign_out))
}

/// What a signed-in person does to a pull request (`act::write`): only with the second GitHub App and the first, which
/// names the repositories, and behind the pages' gate.
fn write_routes(app: Router<AppState>) -> Router<AppState> {
    use crate::act::write::{comment, land, line_comment, merge, reply, review, set_state};
    app.route("/api/app/repositories/{owner}/{repo}/pulls/{number}/comments", post(comment))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/reviews", post(review))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/threads/{comment}/replies", post(reply))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/line-comments", post(line_comment))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/merge", post(merge))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/land", post(land))
        .route("/api/app/repositories/{owner}/{repo}/pulls/{number}/state", post(set_state))
        .route("/api/app/repositories/{owner}/{repo}/issues/{number}/own", post(crate::issues_api::write::set))
        .route("/api/app/repositories/{owner}/{repo}/issues/{number}/own/{entry}/undo", post(crate::issues_api::write::undo))
        .route("/api/app/repositories/{owner}/{repo}/issues/{number}/accept", post(crate::issues_api::write::accept))
        .route("/api/app/repositories/{owner}/{repo}/issues/{number}/accept/{entry}/undo", post(crate::issues_api::write::undo_accept))
}

/// The same issues for `mek issue list` and `view`, and for agents (`issues_api::by_token`): only with
/// `MEK_API_TOKENS` and the GitHub App.
fn issue_token_routes(app: Router<AppState>, state: &AppState) -> Router<AppState> {
    if state.0.github.is_none() || state.0.issues.is_none() {
        return app;
    }
    app.route("/api/repos/{owner}/{repo}/issues", get(crate::issues_api::by_token::issues))
        .route("/api/repos/{owner}/{repo}/issues/{number}", get(crate::issues_api::by_token::issue))
}

/// Adds the account pages and routes: behind Access, and not at all without it, unless they are open.
fn with_accounts(app: Router<AppState>, state: &AppState) -> Router<AppState> {
    let Some(accounts) = &state.0.accounts else { return app };
    let routes = account_routes(Router::new());
    if accounts.is_open() {
        app.merge(routes)
    } else if state.0.access.is_some() {
        app.merge(routes.route_layer(middleware::from_fn_with_state(state.clone(), crate::access::gate)))
    } else {
        app
    }
}

/// People's accounts (`accounts`), only with `MEK_ACCOUNTS` set; `with_accounts` puts Access in front of them.
fn account_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/account", get(account_pages::page))
        .route("/account/", get(account_pages::page))
        .route("/account/account.css", get(account_pages::style))
        .route("/account/account.js", get(account_pages::script))
        .route("/account/{*page}", get(account_pages::page))
        .route("/api/account", get(accounts::current))
        .route("/api/account/2fa/off", post(accounts::two_factor_off))
        .route("/api/account/2fa/recovery", post(accounts::recovery_codes))
        .route("/api/account/2fa/totp", post(accounts::totp_start))
        .route("/api/account/2fa/totp/confirm", post(accounts::totp_confirm))
        .route("/api/account/app-sessions", get(accounts::app_sessions))
        .route("/api/account/app-sessions/{id}", post(accounts::keep_app_session))
        .route("/api/account/delete", post(accounts::delete))
        .route("/api/account/device/code", post(accounts::device_code))
        .route("/api/account/device/decide", post(accounts::device_decide))
        .route("/api/account/device/lookup", post(accounts::device_lookup))
        .route("/api/account/device/signout", post(accounts::device_sign_out))
        .route("/api/account/device/token", post(accounts::device_token))
        .route("/api/account/events", get(accounts::events))
        .route("/api/account/passkey/challenge", post(accounts::passkey_challenge))
        .route("/api/account/passkey/signin", post(accounts::passkey_sign_in))
        .route("/api/account/passkeys", get(accounts::passkeys))
        .route("/api/account/passkeys/add", post(accounts::passkey_add))
        .route("/api/account/passkeys/options", post(accounts::passkey_options))
        .route("/api/account/passkeys/remove", post(accounts::passkey_remove))
        .route("/api/account/reset", post(accounts::reset))
        .route("/api/account/reset/start", post(accounts::reset_start))
        .route("/api/account/sessions", get(accounts::sessions))
        .route("/api/account/sessions/end", post(accounts::end_session))
        .route("/api/account/sessions/end-others", post(accounts::end_other_sessions))
        .route("/api/account/signin", post(accounts::sign_in))
        .route("/api/account/signin/code", post(accounts::sign_in_code))
        .route("/api/account/signout", post(accounts::sign_out))
        .route("/api/account/signup", post(accounts::sign_up))
        .route("/api/account/sudo", post(accounts::sudo))
        .route("/api/account/term", post(accounts::set_term))
        .route("/api/account/verify", post(accounts::verify))
        .route("/api/account/verify/resend", post(accounts::verify_resend))
}

/// Zips answers, but not git's: a pack is compressed already.
fn compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().gzip(true).compress_when(DefaultPredicate::new().and(NotForContentType::new("application/x-git")))
}

/// The public router: everything in it answers anyone on the internet, with no secret.
///
/// - `GET /` leads to the app at `/app/`; without `--app-dir` it is a static page that says what mek is
/// - `GET /healthz` says the process is up, and nothing else
/// - `POST /github/webhook` takes what GitHub signed, only when the App's secrets are set
/// - `POST /daemon/blobs/missing`, `POST /daemon/blobs/{hash}` and `POST /daemon/changes` take what a
///   local `mek daemon` sends, only when `MEK_DAEMON_TOKEN` is set
/// - `POST /daemon/provenance/records`, `GET /daemon/provenance/checkpoint` and
///   `GET /daemon/provenance/receipts/{index}` take a hook's signed edit records and answer with
///   receipts, only when `MEK_DAEMON_TOKEN` and `MEK_PROVENANCE_KEY` are set
/// - `POST /api/v1/box/runs` starts a box run over the daemon's change and `GET /api/v1/box/runs/{id}/log` follows
///   it, only when `MEK_DAEMON_TOKEN` and `MEK_BOXES` are set and mek has machines (`boxes`)
/// - `POST /daemon/local/{owner}/{repo}/pulls/{number}` takes a job's answer from the owner's machine as a
///   signed check receipt, and `GET /daemon/local/{owner}/{repo}/keys/{key}` says whether one would count, only when `MEK_DAEMON_TOKEN` and `MEK_LOCAL_SIGNERS` are set and there is a run store
/// - `/api/owners/{owner}/settings...` and `/api/repos/{owner}/{repo}/settings...` read and change
///   the settings stored for a tenant and a repository, only when `MEK_API_TOKENS` is set
/// - `/api/owners/{owner}/limits...` read and change a tenant's monthly spending limits, for a person who maintains
///   it, only when `MEK_API_TOKENS` is set (`limits`)
/// - `/api/owners/{owner}/people...`, `/api/owners/{owner}/actions/{id}/undo`, `/api/owners/{owner}/transfer...` and
///   `/api/repos/{owner}/{repo}/vouches`, `reports`, `queue`, `people/{who}/statements`, `statements/{id}/...` are
///   the trust ladder and vouches, only when `MEK_API_TOKENS` is set (`people`)
/// - `POST /api/repos/{owner}/{repo}/requests` takes a stranger's request with no token, for a tenant
///   `MEK_API_TOKENS` names; `GET` lists them to its maintainers, never to an agent (`requests`)
/// - `POST .../requests/delete` hides them, `GET .../requests/deleted` lists those to who may restore them, and
///   `POST .../requests/deletions/{id}/undo` and `.../skip` do that and end the wait (`requests::delete`)
/// - `POST .../requests/{id}/removal` and `.../requests/removals/{id}/{step}` remove a request's text, for an admin
///   (`requests::remove`)
/// - `/api/repos/{owner}/{repo}/agents/...` takes and reads what agents say of a repository, only when
///   `MEK_API_TOKENS` is set (`agent_api`)
/// - `GET /api/sessions`, `GET` and `PUT /api/sessions/{id}`: the app's sessions of the person holding
///   the token, never an agent's, only when `MEK_API_TOKENS` is set (`sessions`)
/// - `POST /api/account/signup`, `/signin`, `/signin/code`, `/signout` and `/sudo`, the two-factor
///   routes under `/api/account/2fa/`, the mailed links' `/verify`, `/verify/resend`, `/reset/start`
///   and `/reset`, `/term`, `/delete`, `/events`, the sessions under `/api/account/sessions`, the
///   app's windows under `/api/account/app-sessions`, the
///   passkey routes under `/api/account/passkey/` and `/api/account/passkeys`, and `GET /api/account`:
///   people's accounts and their session cookie, only with `MEK_ACCOUNTS` set (`accounts`)
/// - `GET /account/` and the pages under it: sign-up, sign-in and the security settings, over those
///   routes, only with `MEK_ACCOUNTS` set (`account_pages`)
/// - `GET /repos/{owner}/{repo}/commits/{ref}/check-runs` and `.../status` answer a commit's checks in
///   GitHub's shapes, from mek's runs, only when `MEK_API_TOKENS` is set and there is a run store
/// - `GET /{owner}/{repo}.git/info/refs` and `POST /{owner}/{repo}.git/git-upload-pack` serve `git clone` and `git
///   fetch` of a configured repository to a person with a role in its tenant, only when `MEK_API_TOKENS` is set and
///   there are mirrors (`git_http`)
/// - `GET /api/repos/{owner}/{repo}` says whether a configured repository's mirror is there and current, to the same
///   person (`repo_api`)
/// - `GET /repos/{owner}/{repo}` and, under it, `/pulls`, `/commits/{ref}`, `/branches/{branch}`, `/compare/{range}`,
///   `/git/trees/{ref}` and `/contents/{path}` answer a configured repository in GitHub's shapes to a person of its
///   tenant, with the same and the GitHub App (`github_api`)
/// - `GET /app/` and `GET /app/{*path}` serve the app's web build, only with `mek serve --app-dir`
/// - `GET /admin/` says which admin is signed in, only when Cloudflare Access is configured
/// - `GET /limits/` lists every tenant's spending limit and month, only with Access
/// - `GET /runs/` lists mek's newest runs with their jobs and times, only with Access and a run store
/// - `GET /api/app/repositories`, `/api/app/runs`, `/api/app/runs/{id}` and `.../jobs/{job}/log` answer the same as
///   JSON for the app, with each job's check summary and log, only with Access and a run store (`read_api`)
/// - `GET /api/app/repositories/{owner}/{repo}/refs`, `.../tree`, `.../file` and `.../commits` read a configured
///   repository's git mirror for the app, only with Access and mirrors (`code_api`)
/// - `GET /api/app/mirrors` says of each configured repository whether its mirror is there and current, behind the same
/// - `GET /api/app/repositories/{owner}/{repo}/pulls`, `.../pulls/{number}` and `.../pulls/{number}/checks` read a
///   configured repository's pull requests from GitHub for the app, only with Access and the GitHub App
///   (`pulls_api`)
/// - `GET .../pulls/{number}/files`, `.../patch` and `.../conversation` answer its diff (from the git mirror where
///   it has the commits, else from GitHub) and what was said on it, and `.../stack` the stack it is in, behind the same
/// - `GET /api/app/repositories/{owner}/{repo}/issues` and `.../issues/{number}` answer mek's copy of its issues, brought
///   up to date with GitHub as they are read, behind the same (`issues_api`)
/// - `GET /api/app/repositories/{owner}/{repo}/milestones` and `.../milestones/{number}` answer its milestones and one's
///   issues from GitHub, behind the same (`milestones_api`)
///
/// - `GET /auth/github/start` and `/auth/github/callback` sign the admin in to GitHub, `GET /api/app/github` says who
///   is, and `POST /api/app/github/signout` ends it, only with Access and `MEK_GITHUB_ACTIONS_CLIENT_ID` and
///   `..._SECRET` (`act`)
/// - `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/comments`, `/reviews`, `/threads/{comment}/replies`,
///   `/line-comments`, `/merge`, `/land` and `/state` do that on GitHub with the person's own token, only for a configured
///   repository and only from mek's own page (`act::write`)
/// - `POST /api/app/repositories/{owner}/{repo}/issues/{number}/own` and `.../own/{entry}/undo` change mek's own
///   fields of an issue and undo that, in the action log, for the same and never for an agent (`issues_api::write`)
/// - `POST .../issues/{number}/accept` and `.../accept/{entry}/undo` accept the text of an issue from outside, so that
///   agents may read it, and undo that, for the same
/// - `GET /api/repos/{owner}/{repo}/issues` and `.../issues/{number}` answer a person of the tenant, or an agent whose
///   grant names `issues:read`, without the words of an issue from outside that nobody accepted, only when
///   `MEK_API_TOKENS` is set and with the GitHub App (`issues_api::by_token`)
///
/// With Cloudflare Access configured (`MEK_ACCESS_*`), `/`, `/app/`, `/admin/`, `/limits/`, `/runs/` and `/api/app/` answer only a request
/// carrying an admin's valid Access token, and 403 any other, the Fly address included (`access`). So do the
/// account pages and `/api/account`, which aren't served at all without Access, unless `MEK_ACCOUNTS=open`.
///
/// A route that needs a secret checks it before anything else, and refuses when the secret isn't
/// configured. Metrics and probes go on [`internal_router`]. Unserved GitHub API shapes answer
/// 501 (docs/github-api.md); anything else is a JSON 404.
pub fn router(state: AppState) -> Router {
    let ids = Ids(state.clone());
    let timeout = state.0.request_timeout;
    // The pages a person reads, behind Cloudflare Access when it is configured.
    let mut pages = Router::new().route("/", get(index));
    if state.0.app.is_some() {
        pages = pages.route("/app/", get(crate::app::index)).route("/app/{*path}", get(crate::app::file));
    }
    if state.0.access.is_some() {
        pages = pages.route("/admin/", get(admin));
        if state.0.bookings.is_some() {
            pages = pages.route("/limits/", get(limits::page));
        }
        if state.0.runs.is_some() {
            pages = run_routes(pages);
        }
        pages = repository_routes(pages, &state);
    }
    let pages = pages.route_layer(middleware::from_fn_with_state(state.clone(), crate::access::gate));
    let mut app = Router::new().merge(pages).route("/healthz", get(healthz)).fallback(fallback);
    if state.0.github.is_some() {
        app = app.route("/github/webhook", post(github_webhook));
    }
    if state.0.daemon.is_some() {
        app = app
            .route("/daemon/blobs/missing", post(daemon::missing))
            .route("/daemon/blobs/{hash}", post(daemon::put_blob))
            .route("/daemon/changes", post(daemon::change));
        if state.0.local.is_some() {
            app = app
                .route("/daemon/local/{owner}/{repo}/keys/{key}", get(crate::local::terms))
                .route("/daemon/local/{owner}/{repo}/pulls/{number}", post(crate::local::report));
        }
        if state.0.provenance.is_some() {
            app = app
                .route("/daemon/provenance/records", post(provenance::record))
                .route("/daemon/provenance/checkpoint", get(provenance::checkpoint))
                .route("/daemon/provenance/receipts/{index}", get(provenance::receipt));
        }
    }
    if state.0.machine_jobs.is_some() {
        app = app
            .route("/machine/jobs/{id}", get(crate::machine_jobs::spec))
            .route("/machine/seats/{machine}", get(crate::machine_jobs::seat))
            .route("/machine/jobs/{id}/log", post(crate::machine_jobs::log))
            .route("/machine/jobs/{id}/report", post(crate::machine_jobs::report));
        if state.0.daemon.is_some() {
            app = app.route("/machine/jobs/{id}/blobs/{hash}", get(crate::machine_jobs::blob));
        }
    }
    if state.0.boxes.is_some() && state.0.daemon.is_some() {
        app = app
            .route("/api/v1/box/login", get(crate::boxes::login))
            .route("/api/v1/box/runs", post(crate::boxes::start))
            .route("/api/v1/box/runs/{id}/log", get(crate::boxes::log))
            .route("/api/v1/box/token", post(crate::boxes::token));
    }
    if state.0.runners.is_some() {
        app = app.route("/runner/claim", post(crate::runners::claim));
    }
    if state.0.checks.is_some() {
        app = github_routes(app, state.0.github.is_some());
    }
    if state.0.git.is_some() {
        app = git_routes(app);
    }
    if state.0.settings.is_some() {
        app = issue_token_routes(settings_routes(app), &state);
        if state.0.accounts.as_ref().is_some_and(accounts::AccountsApi::is_open) {
            app = access_routes(app);
        }
    }
    if state.0.limits.is_some() {
        app = limit_routes(app);
    }
    if state.0.people.is_some() {
        app = people_routes(app);
    }
    if state.0.requests.is_some() {
        app = request_routes(app);
    }
    if state.0.sessions.is_some() {
        app = app.route("/api/sessions", get(sessions::list)).route("/api/sessions/{id}", get(sessions::get).put(sessions::put));
    }
    app = crate::agent_api::agent_routes(app, &state);
    app = with_accounts(app, &state);
    app.layer(
        ServiceBuilder::new()
            .layer(SetRequestIdLayer::new(REQUEST_ID, ids))
            .layer(TraceLayer::new_for_http().make_span_with(make_span))
            .layer(PropagateRequestIdLayer::new(REQUEST_ID))
            .layer(middleware::from_fn_with_state(state.clone(), observe))
            .layer(CatchPanicLayer::custom(|_| ApiError::internal("handler panicked").into_response()))
            // Before the deadline starts, for the writes that must answer within it (`act::write`).
            .layer(middleware::map_request(arrived))
            .layer(TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, timeout))
            .layer(compression())
            .layer(SetResponseHeaderLayer::if_not_present(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")))
            .layer(SetResponseHeaderLayer::if_not_present(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")))
            .layer(SetResponseHeaderLayer::if_not_present(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"))),
    )
    .with_state(state)
}

/// Strangers' requests (`requests`): sending one, and a maintainer's reading, deleting and restoring.
fn request_routes(app: Router<AppState>) -> Router<AppState> {
    app.route("/api/repos/{owner}/{repo}/requests", get(requests::list).post(requests::submit))
        .route("/api/repos/{owner}/{repo}/requests/delete", post(requests::delete::delete))
        .route("/api/repos/{owner}/{repo}/requests/deleted", get(requests::delete::deleted))
        .route("/api/repos/{owner}/{repo}/requests/deletions/{id}/skip", post(requests::delete::skip))
        .route("/api/repos/{owner}/{repo}/requests/deletions/{id}/undo", post(requests::delete::undo))
        .route("/api/repos/{owner}/{repo}/requests/{id}/removal", post(requests::remove::ask))
        .route("/api/repos/{owner}/{repo}/requests/removals/{id}/{step}", post(requests::remove::step))
}

/// The operator's router, for a listener the internet can't reach (`mek serve --internal-addr`).
/// Nothing in it asks for a secret: what keeps strangers out is the network.
///
/// - `GET /readyz` runs every probe, the database included; 503 while shutting down
/// - `GET /metrics` Prometheus/OpenMetrics exposition
/// - `GET /mirrors` says of each configured repository whether its git mirror is there and current, only with mirrors
/// - `POST /jobs/ping` adds a `ping` job and wakes the runner in memory, only with `--jobs`
pub fn internal_router(state: AppState) -> Router {
    let mut app = Router::new().route("/readyz", get(readyz)).route("/metrics", get(metrics));
    if state.0.code.is_some() {
        app = app.route("/mirrors", get(crate::read_api::all_mirrors));
    }
    if state.0.jobs.is_some() {
        app = app.route("/jobs/ping", post(jobs_ping));
    }
    app.fallback(|| async { ApiError::not_found() }).with_state(state)
}

/// The GitHub API shape a path has, if any: `/repos/...` and the three bare endpoints. The name is
/// a fixed shape, never the raw path, which a stranger controls.
fn github_api_shape(path: &str) -> Option<&'static str> {
    if path.starts_with("/repos/") {
        Some("/repos/...")
    } else {
        match path {
            "/graphql" => Some("/graphql"),
            "/user" => Some("/user"),
            "/rate_limit" => Some("/rate_limit"),
            _ => None,
        }
    }
}

/// The public fallback: an unserved GitHub API shape answers 501, because mek plans to serve that
/// API (docs/github-api.md); every other unknown path is a 404.
pub(crate) async fn fallback(uri: axum::http::Uri) -> Response {
    match github_api_shape(uri.path()) {
        Some(shape) => ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            format!("the GitHub API shape {shape} is not served yet; see docs/github-api.md"),
        )
        .into_response(),
        None => ApiError::not_found().into_response(),
    }
}

/// The app where there is one, else a page about mek. The page has no script, style or form, so its policy allows
/// nothing.
async fn index(State(state): State<AppState>) -> Response {
    if state.0.app.is_some() {
        // Temporary: a browser that kept it would skip the page of a mek without the app.
        return (StatusCode::FOUND, [(header::LOCATION, "/app/"), (header::CACHE_CONTROL, "no-cache")]).into_response();
    }
    let headers = [
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    (headers, Html(include_str!("index.html"))).into_response()
}

/// `/admin/`: who is signed in. The gate has checked the token, so the admin is always there.
async fn admin(admin: Option<axum::Extension<crate::access::Admin>>) -> Response {
    let Some(axum::Extension(admin)) = admin else {
        return ApiError::new(StatusCode::FORBIDDEN, "forbidden", "sign in through mek's Cloudflare Access").into_response();
    };
    let headers = [
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    let page = include_str!("admin.html").replace("{email}", &escape(&admin.email));
    (headers, Html(page)).into_response()
}

/// Text in HTML: what an email may hold can't open a tag.
fn escape(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' => "&amp;".to_owned(),
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '"' => "&quot;".to_owned(),
            '\'' => "&#39;".to_owned(),
            c => c.to_string(),
        })
        .collect()
}

#[derive(Clone)]
struct Ids(AppState);

impl MakeRequestId for Ids {
    fn make_request_id<B>(&mut self, _req: &http::Request<B>) -> Option<RequestId> {
        HeaderValue::from_str(&self.0.0.ids.next_id()).ok().map(RequestId::new)
    }
}

/// One span per request, carrying the request id and continuing the caller's trace (`traceparent`)
/// when built with `otel`.
fn make_span(req: &http::Request<axum::body::Body>) -> tracing::Span {
    let request_id = req.headers().get(&REQUEST_ID).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let span = tracing::info_span!("request", method = %req.method(), uri = %logged(req.uri()), version = ?req.version(), request_id);
    mek_telemetry::propagation::extract(&span, req.headers());
    span
}

async fn arrived(mut req: Request) -> Request {
    req.extensions_mut().insert(crate::act::write::Arrived::now());
    req
}

/// The address a request is logged with. Under `/auth/` without its query: GitHub sends a sign-in's code there. Of
/// the agents' routes only which one: a claim's subject is text someone wrote, and it isn't scanned for secrets yet.
fn logged(uri: &axum::http::Uri) -> String {
    if let Some((repository, route)) = uri.path().split_once("/agents/").filter(|(before, _)| before.starts_with("/api/repos/")) {
        return format!("{repository}/agents/{}", route.split('/').next().unwrap_or_default());
    }
    if uri.path().starts_with("/auth/") { uri.path().to_owned() } else { uri.to_string() }
}

/// The method as a metrics label. Anyone can send any method name, and each new label is memory
/// kept for good, so the unusual ones share one.
fn method_label(method: &Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        _ => "other",
    }
}

/// Counts and times each request, by matched route, never by raw path.
async fn observe(State(s): State<AppState>, matched: Option<MatchedPath>, req: Request, next: Next) -> Response {
    let method = method_label(req.method());
    let route = matched.map_or_else(|| "(unmatched)".to_string(), |m| m.as_str().to_string());
    let start = s.0.clock.now();
    s.0.metrics.http_in_flight.inc();
    let resp = next.run(req).await;
    s.0.metrics.http_in_flight.dec();
    let elapsed = s.0.clock.now().saturating_duration_since(start);
    s.0.metrics.observe_http(method, &route, resp.status().as_u16(), elapsed);
    resp
}

/// Body of `/healthz`.
#[derive(Serialize)]
struct HealthStatus {
    /// `ok`, or `warming` while the mek before still acts and this one isn't ready to follow it.
    status: &'static str,
}

/// The process is up and answering. It asks nothing else, on purpose: Fly calls this every few
/// seconds, and a query would keep Neon's compute from ever suspending.
async fn healthz(State(s): State<AppState>) -> Response {
    let (code, status) = if s.is_warming() { (StatusCode::SERVICE_UNAVAILABLE, "warming") } else { (StatusCode::OK, "ok") };
    (code, [(header::CACHE_CONTROL, "no-store")], Json(HealthStatus { status })).into_response()
}

/// Body of `/github/webhook`'s good answers.
#[derive(Serialize)]
struct DeliveryStatus {
    /// `queued` or `ignored`.
    status: &'static str,
}

/// Whether the headers are what GitHub sends with each delivery. Anyone can send the same: this only
/// refuses what can't be a delivery before its body takes any room.
fn looks_like_a_delivery(headers: &HeaderMap) -> bool {
    let header = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    let id = header("x-github-delivery").is_some_and(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
    let event = header("x-github-event").is_some_and(|e| !e.is_empty() && e.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
    let json = header("content-type").is_some_and(|t| t.split(';').next() == Some("application/json"));
    id && event && json
}

/// A delivery from GitHub, or from someone who says so. The body is read only if the headers are a
/// delivery's, and parsed only if its signature is right. The work is done later, as GitHub waits ten seconds
/// for an answer, except for an `installation`: its first owner is recorded before the answer, within a
/// limit of a few seconds, and a store that is slower answers 503.
async fn github_webhook(State(s): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let refuse = |status, code, message: &str| ApiError::new(status, code, message).into_response();
    let unsigned = || refuse(StatusCode::UNAUTHORIZED, "unsigned", "the signature is missing or wrong");
    let busy = || refuse(StatusCode::SERVICE_UNAVAILABLE, "busy", "try again later");
    let header = |name| headers.get(name).map(HeaderValue::as_bytes);
    let Some(receiver) = &s.0.github else { return ApiError::not_found().into_response() };
    let Some(signature) = header("x-hub-signature-256").and_then(Signature::parse) else { return unsigned() };
    if !looks_like_a_delivery(&headers) {
        return refuse(StatusCode::BAD_REQUEST, "malformed", "a header of a GitHub delivery is missing or wrong");
    }
    let too_large = || refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "the body is over 1 MiB, or was cut short");
    let length = header("content-length").and_then(|v| std::str::from_utf8(v).ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| usize::try_from(length).map_or(true, |length| length > mek_github::MAX_DELIVERY)) {
        return too_large();
    }
    let body = match s.0.webhook_bodies.read(body).await {
        Ok(body) => body,
        Err(Unread::TooLarge) => return too_large(),
        Err(Unread::TooSlow) => return refuse(StatusCode::REQUEST_TIMEOUT, "too_slow", "the body took too long"),
        Err(Unread::GaveWay) => return busy(),
    };
    match receiver.deliver(&signature, header("x-github-event"), header("x-github-delivery"), &body).await {
        Answer::Queued => (StatusCode::ACCEPTED, Json(DeliveryStatus { status: "queued" })).into_response(),
        Answer::Ignored => Json(DeliveryStatus { status: "ignored" }).into_response(),
        Answer::Unsigned => unsigned(),
        Answer::Malformed => refuse(StatusCode::BAD_REQUEST, "malformed", "not the event it says it is"),
        Answer::Busy => busy(),
    }
}

/// Body of `/readyz`.
#[derive(Serialize)]
struct ReadyStatus {
    /// `ok`, `unhealthy` or `shutting_down`.
    status: &'static str,
    probes: Vec<crate::ProbeResult>,
}

async fn readyz(State(s): State<AppState>) -> Response {
    if s.is_shutting_down() {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(ReadyStatus { status: "shutting_down", probes: Vec::new() })).into_response();
    }
    let probes = s.probe_all().await;
    if probes.iter().all(|p| p.healthy) {
        Json(ReadyStatus { status: "ok", probes }).into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(ReadyStatus { status: "unhealthy", probes })).into_response()
    }
}

/// Body of `POST /jobs/ping`.
#[derive(serde::Deserialize)]
struct PingRequest {
    message: String,
}

/// Answer of `POST /jobs/ping`.
#[derive(Serialize)]
struct PingAnswer {
    /// `enqueued`, or `duplicate` when the same message was queued this minute.
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
}

/// The longest `ping` message: it is a test of the queue, not a place to store things.
const MAX_PING: usize = 1024;

/// `mek jobs ping`: adds the job in this process, which wakes the runner without a query or a
/// `LISTEN` (docs/hosting.md).
async fn jobs_ping(State(s): State<AppState>, Json(req): Json<PingRequest>) -> Response {
    let Some(jobs) = &s.0.jobs else { return ApiError::not_found().into_response() };
    if req.message.len() > MAX_PING {
        return ApiError::new(StatusCode::BAD_REQUEST, "too_large", format!("the message is over {MAX_PING} bytes")).into_response();
    }
    match jobs.insert(&mek_jobs::PingArgs { message: req.message }).await {
        Ok(Some(id)) => Json(PingAnswer { status: "enqueued", id: Some(id) }).into_response(),
        Ok(None) => Json(PingAnswer { status: "duplicate", id: None }).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "jobs: adding a ping failed");
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "job_store", "the job store failed; see the log").into_response()
        }
    }
}

async fn metrics(State(s): State<AppState>) -> Response {
    if let Some(code) = &s.0.code {
        let (behind, failing, failed) = code.behind();
        s.metrics().set_mirrors(behind, failing, failed);
    }
    ([(header::CONTENT_TYPE, mek_telemetry::metrics::CONTENT_TYPE)], s.metrics().render()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Probe, ProbeFuture};
    use axum::body::Body;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt as _;

    /// A dependency that is down, counting how often it is asked.
    #[derive(Default)]
    struct Down(AtomicUsize);

    impl Probe for Down {
        fn name(&self) -> &'static str {
            "database"
        }
        fn check(&self) -> ProbeFuture<'_> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Err("down".to_string())))
        }
    }

    async fn status(app: Router, method: &str, path: &str) -> StatusCode {
        let req = Request::builder().method(method).uri(path).body(Body::empty()).expect("request");
        app.oneshot(req).await.expect("response").status()
    }

    async fn answer(app: Router, method: &str, path: &str) -> (StatusCode, String) {
        let req = Request::builder().method(method).uri(path).body(Body::empty()).expect("request");
        let resp = app.oneshot(req).await.expect("response");
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// With Cloudflare Access configured, the pages answer only an admin's token; the machines' routes
    /// keep their own secrets and are never behind it.
    #[tokio::test]
    async fn with_access_the_pages_answer_only_an_admin() {
        use crate::access::tests::{access, token};
        let send = |app: Router, path: &'static str, token: Option<String>| async move {
            let mut req = Request::builder().uri(path);
            if let Some(token) = token {
                req = req.header(crate::access::HEADER, token);
            }
            let resp = app.oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&body).into_owned())
        };
        let open = router(AppState::new(Config::default()));
        assert_eq!(send(open.clone(), "/", None).await.0, StatusCode::OK, "without Access, / is as public as it was");
        assert_eq!(send(open, "/admin/", None).await.0, StatusCode::NOT_FOUND, "without Access, there is no /admin/");

        let (gate, _) = access(mek_core::clock::Fake::at_unix(crate::access::tests::NOW));
        let app = router(AppState::new(Config { access: Some(Arc::new(gate)), ..Config::default() }));
        for path in ["/", "/admin/"] {
            let (code, body) = send(app.clone(), path, None).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "{path} without a token");
            assert!(body.contains("forbidden") && !body.contains("mek admin"), "{path}: {body}");
            assert_eq!(
                send(app.clone(), path, Some(token("stranger@example.com"))).await.0,
                StatusCode::FORBIDDEN,
                "{path} for a non-admin"
            );
            assert_eq!(send(app.clone(), path, Some(token("owner@example.com"))).await.0, StatusCode::OK, "{path} for the admin");
        }
        let (_, page) = send(app.clone(), "/admin/", Some(token("owner@example.com"))).await;
        assert!(page.contains("Signed in as owner@example.com"), "{page}");
        assert_eq!(send(app.clone(), "/healthz", None).await.0, StatusCode::OK, "Fly's health check needs no sign-in");
        assert_eq!(send(app, "/nowhere", None).await.0, StatusCode::NOT_FOUND, "an unknown path is still a 404, not a 403");
    }

    /// Every account page and account route answers only an admin's token: none is left out, the ones a
    /// command line uses included. Without Access they aren't served, and `open` serves them to anyone.
    #[tokio::test]
    async fn accounts_answer_only_an_admin_unless_open() {
        use crate::access::tests::{access, token};
        use crate::accounts::AccountsApi;
        use mek_accounts::{Accounts, MemStore, Policy};
        let accounts = || {
            let clock = Arc::new(mek_core::clock::Fake::at_unix(crate::access::tests::NOW));
            AccountsApi::new(Arc::new(Accounts::new(Arc::new(MemStore::new()), clock, Policy::default()).expect("accounts")))
        };
        let gate = || Some(Arc::new(access(mek_core::clock::Fake::at_unix(crate::access::tests::NOW)).0));
        let send = |app: Router, method: String, path: String, headers: Vec<(&'static str, String)>| async move {
            // From mek's own origin: without the gate, every `POST` would reach its own handler.
            let own = [("content-type", "application/json"), ("host", "mek.example"), ("origin", "https://mek.example")];
            let mut req = Request::builder().method(method.as_str()).uri(path);
            for (name, value) in own {
                req = req.header(name, value);
            }
            for (name, value) in headers {
                req = req.header(name, value);
            }
            let resp = app.oneshot(req.body(Body::from("{}")).expect("request")).await.expect("response");
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            let gated = status == StatusCode::FORBIDDEN && String::from_utf8_lossy(&body).contains("Cloudflare Access");
            (status, gated)
        };
        // The routes as `account_routes` lists them, so a new one is checked too.
        let source = include_str!("api.rs");
        let body = source.split("fn account_routes(").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("account_routes");
        let routes: Vec<(String, String)> = body
            .split(".route(")
            .skip(1)
            .map(|r| {
                let (path, handler) = r.trim_start().trim_start_matches('"').split_once('"').expect("a path and its handler");
                let handler = handler.trim_start_matches([',', ' ', '\n']);
                assert!(!handler.contains(").post(") && !handler.contains(").get("), "one method a route, so each is checked: {handler}");
                let method = handler.split('(').next().expect("a method").to_uppercase();
                (method, path.replace("{*page}", "signin"))
            })
            .collect();
        assert!(routes.len() > 30 && routes.iter().all(|(m, _)| m == "GET" || m == "POST"), "{routes:?}");

        let private = router(AppState::new(Config { accounts: Some(accounts()), access: gate(), ..Config::default() }));
        let without_access = router(AppState::new(Config { accounts: Some(accounts()), ..Config::default() }));
        let open = router(AppState::new(Config { accounts: Some(accounts().open()), access: gate(), ..Config::default() }));
        for (method, path) in routes {
            let ask = |app: &Router, headers| send(app.clone(), method.clone(), path.clone(), headers);
            let stranger = (crate::access::HEADER, token("stranger@example.com"));
            let owner = (crate::access::HEADER, token("owner@example.com"));
            let session = ("cookie", format!("{}=x", crate::accounts::COOKIE));
            let bearer = ("authorization", "Bearer x".to_owned());
            assert!(ask(&private, vec![]).await.1, "{method} {path} with nothing");
            assert!(ask(&private, vec![session, bearer]).await.1, "{method} {path} with a session only");
            assert!(ask(&private, vec![stranger]).await.1, "{method} {path} for a non-admin");
            assert_eq!(ask(&without_access, vec![]).await.0, StatusCode::NOT_FOUND, "{method} {path} without Access");
            // Past the gate each route answers as it does with `open`: the pages, or its own refusal.
            let admin = ask(&private, vec![owner]).await;
            assert!(!admin.1, "{method} {path} for the admin");
            assert_eq!(admin, ask(&open, vec![]).await, "{method} {path} for the admin, as when open");
        }
        let page = send(private, "GET".to_owned(), "/account/".to_owned(), vec![(crate::access::HEADER, token("owner@example.com"))]);
        assert_eq!(page.await.0, StatusCode::OK, "the admin sees the page");
        assert_eq!(send(open, "GET".to_owned(), "/account/".to_owned(), vec![]).await.0, StatusCode::OK, "`open` shows it to anyone");
    }

    /// `/runs/` is there only with Access and a run store, and only for an admin.
    #[tokio::test]
    async fn the_runs_are_listed_only_for_an_admin() {
        use crate::access::tests::{access, token};
        let send = |app: Router, path: &'static str, token: Option<String>| async move {
            let mut req = Request::builder().uri(path);
            if let Some(token) = token {
                req = req.header(crate::access::HEADER, token);
            }
            let resp = app.oneshot(req.body(Body::empty()).expect("request")).await.expect("response");
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&body).into_owned())
        };
        let store = || -> Option<Arc<dyn mek_runs::Store>> { Some(Arc::new(mek_runs::MemStore::default())) };
        let without_access = router(AppState::new(Config { runs: store(), ..Config::default() }));
        assert_eq!(send(without_access, "/runs/", None).await.0, StatusCode::NOT_FOUND, "never without Access");
        let clock = mek_core::clock::Fake::at_unix(crate::access::tests::NOW);
        let (gate, _) = access(clock.clone());
        let without_store = router(AppState::new(Config { access: Some(Arc::new(gate)), ..Config::default() }));
        let admin = Some(token("owner@example.com"));
        assert_eq!(send(without_store, "/runs/", admin.clone()).await.0, StatusCode::NOT_FOUND, "nothing to list");

        let (gate, _) = access(clock);
        let app = router(AppState::new(Config { access: Some(Arc::new(gate)), runs: store(), ..Config::default() }));
        assert_eq!(send(app.clone(), "/runs/", None).await.0, StatusCode::FORBIDDEN);
        assert_eq!(send(app.clone(), "/runs/", Some(token("stranger@example.com"))).await.0, StatusCode::FORBIDDEN);
        let (code, page) = send(app, "/runs/?repo=tinkworks%2Fmek", admin).await;
        assert_eq!(code, StatusCode::OK, "{page}");
        assert!(page.contains("No runs yet.") && page.contains("tinkworks/mek"), "{page}");
    }

    #[test]
    fn an_email_cant_open_a_tag() {
        assert_eq!(escape(r#"a<b>&"c'"#), "a&lt;b&gt;&amp;&quot;c&#39;");
    }

    /// The app is served only when its folder is named, and nothing outside that folder ever is.
    #[tokio::test]
    async fn the_app_is_served_from_its_folder_only() {
        let off = router(AppState::new(Config::default()));
        assert_eq!(status(off.clone(), "GET", "/app/").await, StatusCode::NOT_FOUND);
        assert_eq!(status(off, "GET", "/").await, StatusCode::OK, "a page about mek");

        let scratch = mek_testkit::Scratch::new("app");
        let build = scratch.path().join("web");
        std::fs::create_dir_all(&build).expect("folder");
        std::fs::write(build.join("index.html"), "<canvas data-rune-canvas></canvas>").expect("page");
        std::fs::write(build.join("review.0123456789ab.wasm"), b"\0asm").expect("chunk");
        std::fs::write(scratch.path().join("secret.html"), "outside").expect("outside");
        let app = router(AppState::new(Config { app: Some(build.clone()), ..Config::default() }));

        let resp = app.clone().oneshot(Request::builder().uri("/").body(Body::empty()).expect("request")).await.expect("response");
        assert_eq!((resp.status(), resp.headers()[header::LOCATION].as_bytes()), (StatusCode::FOUND, &b"/app/"[..]), "the front door");
        let (code, page) = answer(app.clone(), "GET", "/app/").await;
        assert_eq!((code, page.as_str()), (StatusCode::OK, "<canvas data-rune-canvas></canvas>"));
        let (code, page) = answer(app.clone(), "GET", "/app/northwind/ledger/changes/42/review").await;
        assert_eq!((code, page.contains("canvas")), (StatusCode::OK, true), "a route of the app is its page");
        let req = Request::builder().uri("/app/review.0123456789ab.wasm").body(Body::empty()).expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/wasm");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");
        assert!(resp.headers()[header::CONTENT_SECURITY_POLICY].to_str().is_ok_and(|p| p.contains("'wasm-unsafe-eval'")));
        assert_eq!(resp.headers()[header::VARY], "accept-encoding");
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none(), "no copy, no encoding");

        // The build's Brotli copy goes to a browser that takes it, the file itself to one that doesn't;
        // the copy is never an address of its own.
        std::fs::write(build.join("app_bg.wasm"), b"\0asm plain").expect("main");
        std::fs::write(build.join("app_bg.wasm.br"), b"brotli bytes").expect("copy");
        let get = |uri: &str, encoding: Option<&str>| {
            let mut req = Request::builder().uri(uri);
            if let Some(encoding) = encoding {
                req = req.header(header::ACCEPT_ENCODING, encoding);
            }
            app.clone().oneshot(req.body(Body::empty()).expect("request"))
        };
        let resp = get("/app/app_bg.wasm?v=63d2ea0c51ff98fd", Some("gzip, deflate, br")).await.expect("response");
        assert_eq!(
            (resp.headers()[header::CONTENT_ENCODING].to_str().ok(), resp.headers()[header::CONTENT_TYPE].to_str().ok()),
            (Some("br"), Some("application/wasm"))
        );
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable", "its address names its hash");
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
        assert_eq!(&body[..], b"brotli bytes");
        let resp = get("/app/app_bg.wasm?v=0123456789abcdef", Some("br")).await.expect("response");
        assert_eq!(
            (resp.status(), &resp.headers()[header::CACHE_CONTROL]),
            (StatusCode::OK, &HeaderValue::from_static("no-cache")),
            "another build's"
        );
        let resp = get("/app/app_bg.wasm", Some("gzip")).await.expect("response");
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache", "a bare address may change");
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.expect("body");
        assert_eq!(&body[..], b"\0asm plain");
        let resp = get("/app/index.html?v=af98dc541b643a39", None).await.expect("response");
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-cache", "the page is rewritten, so its hash isn't what is served");
        let resp = get("/app/", Some("br")).await.expect("response");
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none(), "the page is rewritten, never a copy");
        assert_eq!(status(app.clone(), "GET", "/app/app_bg.wasm.br").await, StatusCode::NOT_FOUND);
        for outside in ["/app/../secret.html", "/app/%2e%2e/secret.html", "/app/.hidden.html", "/app/missing.wasm", "/app/key.pem"] {
            assert_eq!(status(app.clone(), "GET", outside).await, StatusCode::NOT_FOUND, "{outside}");
        }

        // A watch build's stamp, which its reload script polls, is the one hidden file served.
        assert_eq!(status(app.clone(), "GET", "/app/.stamp").await, StatusCode::NOT_FOUND, "no stamp outside watch builds");
        std::fs::write(scratch.path().join("web").join(".stamp"), "1734420000-17").expect("stamp");
        let (code, stamp) = answer(app.clone(), "GET", "/app/.stamp").await;
        assert_eq!((code, stamp.as_str()), (StatusCode::OK, "1734420000-17"));
        assert_eq!(status(app, "GET", "/app/x/.stamp").await, StatusCode::NOT_FOUND, "only at the build's root");
    }

    /// Unserved GitHub API shapes answer 501 with the error envelope, naming the shape and the doc,
    /// never echoing the stranger's path; everything else keeps its old answer.
    #[tokio::test]
    async fn github_api_shapes_answer_501_and_other_paths_stay_404() {
        let state = AppState::new(Config::default());
        for (path, shape) in [
            ("/repos/o/r/pulls", "/repos/..."),
            ("/repos/o/r", "/repos/..."),
            ("/repos/o/r/actions/runs", "/repos/..."),
            ("/graphql", "/graphql"),
            ("/user", "/user"),
            ("/rate_limit", "/rate_limit"),
        ] {
            for method in ["GET", "POST"] {
                let (code, body) = answer(router(state.clone()), method, path).await;
                assert_eq!(code, StatusCode::NOT_IMPLEMENTED, "{method} {path}");
                let want = format!(
                    r#"{{"error":{{"code":"not_implemented","message":"the GitHub API shape {shape} is not served yet; see docs/github-api.md"}}}}"#
                );
                assert_eq!(body, want, "{method} {path}");
                assert!(!body.contains("o/r"), "{method} {path}: echoed the raw path");
            }
        }
        for path in ["/api/users", "/ws", "/metrics", "/repositories", "/repos", "/nope"] {
            for method in ["GET", "POST"] {
                let (code, body) = answer(router(state.clone()), method, path).await;
                assert_eq!(code, StatusCode::NOT_FOUND, "{method} {path}");
                assert_eq!(body, r#"{"error":{"code":"not_found","message":"no route"}}"#, "{method} {path}");
            }
        }
        // The two static public routes keep their answers, never 501.
        for path in ["/", "/healthz"] {
            assert_eq!(status(router(state.clone()), "GET", path).await, StatusCode::OK, "GET {path}");
            assert_eq!(status(router(state.clone()), "POST", path).await, StatusCode::METHOD_NOT_ALLOWED, "POST {path}");
        }
    }

    /// `mek jobs ping` posts to the internal listener: the server adds the job in its own process
    /// and the idle runner starts it within a second, with no query or `LISTEN` while it waited
    /// (mek-jobs' runner tests count those). Without `--jobs`, and on the public listener, the
    /// route isn't there.
    #[tokio::test(start_paused = true)]
    async fn a_ping_through_the_internal_route_starts_within_a_second() {
        use mek_jobs::{PingArgs, Runner, RunnerConfig, Worker};
        // A fixed clock: the duplicate check is per minute of the job's clock, so two pings
        // can't straddle a minute boundary. Tokio's paused time drives the runner's waits.
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let store: Arc<dyn mek_jobs::Store> = Arc::new(mek_jobs::MemStore::new(clock.clone()));
        let (tx, mut ran) = tokio::sync::mpsc::unbounded_channel();
        let runner = Runner::new(store.clone(), clock.clone(), RunnerConfig::default()).worker(Worker::new(move |a: PingArgs| {
            let _ = tx.send((a.message, tokio::time::Instant::now()));
            async { Ok(()) }
        }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let run = tokio::spawn(runner.run(async {
            let _ = stopped.await;
        }));
        let state = AppState::new(Config { jobs: Some(mek_jobs::Client::new(store, clock)), ..Config::default() });
        let ping = |app: Router| async move {
            let req = Request::builder()
                .method("POST")
                .uri("/jobs/ping")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"message":"hello"}"#))
                .expect("request");
            let resp = app.oneshot(req).await.expect("response");
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&body).into_owned())
        };

        tokio::time::sleep(std::time::Duration::from_hours(1)).await;
        let sent = tokio::time::Instant::now();
        assert_eq!(ping(internal_router(state.clone())).await, (StatusCode::OK, r#"{"status":"enqueued","id":1}"#.to_owned()));
        let (message, at) =
            tokio::time::timeout(std::time::Duration::from_secs(1), ran.recv()).await.expect("ran within a second").expect("ran");
        assert_eq!(message, "hello");
        assert!(at.duration_since(sent) < std::time::Duration::from_secs(1));
        assert_eq!(
            ping(internal_router(state.clone())).await,
            (StatusCode::OK, r#"{"status":"duplicate"}"#.to_owned()),
            "deduped per minute"
        );

        assert_eq!(ping(router(state)).await.0, StatusCode::NOT_FOUND, "never on the public listener");
        assert_eq!(ping(internal_router(AppState::new(Config::default()))).await.0, StatusCode::NOT_FOUND, "no runner, no route");
        let _ = stop.send(());
        tokio::time::timeout(std::time::Duration::from_secs(5), run).await.expect("stops").expect("joins");
    }

    /// Fly stops the mek before once this one is healthy, so it isn't while it can't act yet. It answers all the same.
    #[tokio::test]
    async fn healthz_fails_while_warming() {
        let state = AppState::new(Config::default());
        state.set_warming(true);
        assert_eq!(status(router(state.clone()), "GET", "/healthz").await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status(router(state.clone()), "GET", "/").await, StatusCode::OK);
        state.set_warming(false);
        assert_eq!(status(router(state), "GET", "/healthz").await, StatusCode::OK);
    }

    /// The health check leaves the database alone; only `/readyz`, on the internal listener, asks.
    #[tokio::test]
    async fn healthz_never_asks_a_dependency() {
        let down = Arc::new(Down::default());
        let state = AppState::new(Config { probes: vec![down.clone()], ..Config::default() });
        for _ in 0..3 {
            assert_eq!(status(router(state.clone()), "GET", "/healthz").await, StatusCode::OK);
        }
        assert_eq!(down.0.load(Ordering::SeqCst), 0);
        assert_eq!(status(internal_router(state), "GET", "/readyz").await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(down.0.load(Ordering::SeqCst), 1);
    }

    /// Strangers with made-up signatures and bodies that never end, more than mek reads at once, and all
    /// before GitHub: its delivery is taken all the same.
    #[tokio::test]
    async fn stalled_bodies_dont_keep_a_signed_delivery_out() {
        use futures_util::stream;
        use mek_github::fake::{FakeGithub, delivery, sign};
        let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::Fake::default());
        let pem = mek_testkit::rsa_key();
        let http = Arc::new(FakeGithub::new(&pem, clock.clone()));
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _worker) = mek_github::start(settings, http, clock, mek_core::retry::Instant::default());
        let state =
            AppState::new(Config { github: Some(receiver), request_timeout: std::time::Duration::from_secs(600), ..Config::default() });
        let app = router(state.clone());
        let post = |signature: String, body: Body| {
            let request = Request::post("/github/webhook")
                .header("content-type", "application/json")
                .header("x-github-delivery", "72d3162e-cc78-11e3-81ab-4c9367dc0958")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", signature);
            app.clone().oneshot(request.body(body).expect("request"))
        };
        let mut strangers = tokio::task::JoinSet::new();
        for _ in 0..300 {
            strangers.spawn(post(sign(b"made up"), Body::from_stream(stream::pending::<Result<&str, std::io::Error>>())));
        }
        // The first one to end was pushed out, so every place was taken.
        let refused = strangers.join_next().await.expect("one ends").expect("join").expect("an answer");
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = delivery("opened", 5);
        assert_eq!(post(sign(&body), Body::from(body)).await.expect("an answer").status(), StatusCode::ACCEPTED);
        assert_eq!(state.github_waiting(), 1);
    }

    /// A request that can't be a delivery is refused without waiting for its body.
    #[test]
    fn a_delivery_has_githubs_headers() {
        let good = [
            ("content-type", "application/json"),
            ("x-github-delivery", "72d3162e-cc78-11e3-81ab-4c9367dc0958"),
            ("x-github-event", "pull_request"),
        ];
        let headers = |pairs: &[(&'static str, &'static str)]| -> HeaderMap {
            pairs.iter().map(|(n, v)| (HeaderName::from_static(n), HeaderValue::from_static(v))).collect()
        };
        assert!(looks_like_a_delivery(&headers(&good)));
        for (i, (name, _)) in good.iter().enumerate() {
            let mut bad = good.to_vec();
            bad[i] = (name, "not this");
            assert!(!looks_like_a_delivery(&headers(&bad)), "{name}");
            bad.remove(i);
            assert!(!looks_like_a_delivery(&headers(&bad)), "{name}");
        }
    }

    /// A stranger can't grow the metrics: made-up methods and paths share one label each.
    #[tokio::test]
    async fn unknown_methods_and_paths_share_a_metrics_label() {
        let state = AppState::new(Config::default());
        for (method, path) in [("AAA", "/healthz"), ("BBB", "/healthz"), ("GET", "/x1"), ("GET", "/x2")] {
            status(router(state.clone()), method, path).await;
        }
        let text = state.metrics().render();
        assert!(text.contains(r#"mek_http_requests_total{method="other",route="/healthz",status="405"} 2"#), "{text}");
        assert!(text.contains(r#"mek_http_requests_total{method="GET",route="(unmatched)",status="404"} 2"#), "{text}");
        for made_up in ["AAA", "BBB", "/x1", "/x2"] {
            assert!(!text.contains(made_up), "{made_up}: {text}");
        }
    }

    /// A claim's subject and an event's filter are text someone wrote: the log has neither.
    #[test]
    fn an_agents_route_is_logged_without_what_it_names() {
        let logged = |uri: &str| super::logged(&uri.parse().expect("a uri"));
        assert_eq!(logged("/api/repos/acme/widgets/agents/claims/some-text?claim=1"), "/api/repos/acme/widgets/agents/claims");
        assert_eq!(logged("/api/repos/acme/widgets/agents/events?about=some-text"), "/api/repos/acme/widgets/agents/events");
        assert_eq!(logged("/auth/github/callback?code=x"), "/auth/github/callback");
        assert_eq!(logged("/api/app/runs?limit=5"), "/api/app/runs?limit=5");
    }
}
