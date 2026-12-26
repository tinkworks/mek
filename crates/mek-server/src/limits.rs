//! Each tenant's monthly spending limits, kept in mek's database (`mek_machines::Bookings`) and nowhere else: read
//! and changed through the API, and shown at `/limits/` to an admin (docs/design.md, "The monthly limit").
//!
//! An amount is only for someone signed in who may see that tenant's. The API takes a person's token of
//! `MEK_API_TOKENS`: `maintain` or `admin` reads, only `admin` changes. An agent does neither, with its own token or
//! its person's: spending more is a person's decision. A refusal names no amount.
//!
//! - `GET /api/owners/{owner}/limits`: this month of the tenant's two limits, `machines` and `boxes`.
//! - `PUT /api/owners/{owner}/limits/{of}` (`{"limit_cents": 4200, "warns": false}`): sets one. The next job is held
//!   to it: a booking reads the limit in its own transaction.
//! - `GET /api/owners/{owner}/limits/{of}/log`: the newest changes, with who made each.
//! - `GET /limits/`: every tenant's, behind Cloudflare Access.
#![deny(clippy::arithmetic_side_effects)]

use crate::error::ApiError;
use crate::runs::escape;
use crate::settings::{ACTING_AS, ApiTokens, Grant, Principal, Role, presented};
use crate::state::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use mek_machines::bookings::MAX_LIMIT_LOG;
use mek_machines::{BookingError, Bookings, Cents, LimitEntry, Month, SetLimit, Spent};
use mek_settings::store::Scope;
use serde_json::{Value as JsonValue, json};
use std::fmt::Write as _;
use std::sync::Arc;

/// The largest `PUT` body read.
const MAX_BODY: usize = 1024;

/// The highest limit taken, a million dollars: past it a figure is a typing mistake.
const MAX_LIMIT: Cents = Cents(100_000_000);

/// The bookings' tenant of an owner's boxes is `box:<owner>` (`mek_github::boxes::tenant`).
const BOX: &str = "box:";

/// What a limit is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Of {
    /// Machines for jobs, and the warm slots' volumes.
    Machines,
    /// Box runs and the boxes' volumes.
    Boxes,
}

impl Of {
    const ALL: &'static [Of] = &[Of::Machines, Of::Boxes];

    fn name(self) -> &'static str {
        match self {
            Of::Machines => "machines",
            Of::Boxes => "boxes",
        }
    }

    fn named(name: &str) -> Option<Of> {
        Of::ALL.iter().copied().find(|of| of.name() == name)
    }

    /// The bookings' tenant for `owner`.
    fn tenant(self, owner: &str) -> String {
        match self {
            Of::Machines => owner.to_owned(),
            Of::Boxes => format!("{BOX}{owner}"),
        }
    }

    /// The owner and what the limit of the bookings' `tenant` is for.
    fn paid_by(tenant: &str) -> (&str, Of) {
        tenant.strip_prefix(BOX).map_or((tenant, Of::Machines), |owner| (owner, Of::Boxes))
    }
}

/// The limit routes' state: the tokens and the bookings the dispatcher writes.
pub struct LimitsApi {
    tokens: Arc<ApiTokens>,
    bookings: Arc<dyn Bookings>,
}

impl LimitsApi {
    pub fn new(tokens: Arc<ApiTokens>, bookings: Arc<dyn Bookings>) -> Self {
        LimitsApi { tokens, bookings }
    }
}

fn refuse(status: StatusCode, code: &'static str, message: impl Into<String>) -> Response {
    ApiError::new(status, code, message).into_response()
}

/// An answer with amounts in it: no cache keeps one.
fn answer(body: JsonValue) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn store_failed(error: &BookingError) -> Response {
    tracing::error!(%error, "the store of limits failed");
    refuse(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "the store of limits failed; try again")
}

/// Who asks, for which owner.
struct Asked<'a> {
    bookings: &'a dyn Bookings,
    actor: String,
    owner: String,
}

/// Checks, in order: the token (401), the owner's name (400), that a person with the role `least` in it asks (403).
fn ask<'a>(state: &'a AppState, headers: &HeaderMap, owner: &str, least: Role) -> Result<Asked<'a>, Response> {
    let Some(api) = &state.0.limits else { return Err(ApiError::not_found().into_response()) };
    let Some((principal, tenant, grant)) = presented(headers, false).and_then(|token| api.tokens.holder(token)) else {
        return Err(refuse(StatusCode::UNAUTHORIZED, "unauthorized", "the bearer token is missing or wrong"));
    };
    let scope = Scope::tenant(owner).map_err(|e| refuse(StatusCode::BAD_REQUEST, "bad_name", e.to_string()))?;
    let person = matches!(principal, Principal::User(_)) && !headers.contains_key(ACTING_AS);
    if !person || *tenant != scope || !matches!(grant, Grant::Role(role) if role >= least) {
        let what =
            if least == Role::Admin { "only a person with `admin` changes" } else { "only a person with `maintain` or `admin` reads" };
        return Err(refuse(StatusCode::FORBIDDEN, "forbidden", format!("{what} the limits of {scope}")));
    }
    Ok(Asked { bookings: &*api.bookings, actor: principal.to_string(), owner: scope.to_string() })
}

fn of_named(name: &str) -> Result<Of, Response> {
    Of::named(name).ok_or_else(|| refuse(StatusCode::NOT_FOUND, "unknown_limit", "a limit is of `machines` or `boxes`"))
}

/// The month now, and the milliseconds since the Unix epoch.
fn now(state: &AppState) -> (Month, u64) {
    let unix = state.0.clock.unix();
    (Month::of(unix), u64::try_from(unix.as_millis()).unwrap_or(u64::MAX))
}

/// This month's sums of one limit; `None` when the tenant has none.
async fn month(bookings: &dyn Bookings, tenant: &str, month: Month) -> Result<Option<Spent>, BookingError> {
    match bookings.month(tenant, month).await {
        Ok(spent) => Ok(Some(spent)),
        Err(BookingError::NoTenant(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn shown(of: Of, spent: Option<&Spent>) -> JsonValue {
    let Some(s) = spent else { return json!({ "of": of.name(), "limit_cents": null }) };
    json!({
        "of": of.name(),
        "limit_cents": s.limit.0,
        "warns": s.warns,
        "volumes_cents": s.server.0,
        "spent_cents": s.settled.0,
        "booked_cents": s.booked.0,
        "committed_cents": s.committed().0,
    })
}

fn entry(e: &LimitEntry) -> JsonValue {
    let side = |(limit, warns): (Cents, bool)| json!({ "limit_cents": limit.0, "warns": warns });
    json!({ "id": e.id, "at_ms": e.at_ms, "actor": e.actor, "old": e.old.map(side), "new": side(e.new) })
}

pub(crate) async fn list(State(s): State<AppState>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let asked = match ask(&s, &headers, &owner, Role::Maintain) {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let (this, _) = now(&s);
    let mut limits = Vec::new();
    for of in Of::ALL {
        match month(asked.bookings, &of.tenant(&asked.owner), this).await {
            Ok(spent) => limits.push(shown(*of, spent.as_ref())),
            Err(e) => return store_failed(&e),
        }
    }
    answer(json!({ "owner": asked.owner, "month": this.to_string(), "limits": limits }))
}

/// The body of a `PUT`. Both are always said: a limit never turns from a warning into a cap, or back, unasked.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Put {
    limit_cents: u64,
    warns: bool,
}

/// The token is checked before a byte of the body is read.
pub(crate) async fn put(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    body: Body,
) -> Response {
    let (asked, of) = match ask(&s, &headers, &owner, Role::Admin).and_then(|asked| Ok((asked, of_named(&name)?))) {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too_large", format!("the body is over {MAX_BODY} bytes"));
    };
    let Ok(put) = serde_json::from_slice::<Put>(&bytes) else {
        return refuse(StatusCode::BAD_REQUEST, "malformed", "the body is `{\"limit_cents\": N, \"warns\": true or false}`");
    };
    let limit = Cents(put.limit_cents);
    if limit > MAX_LIMIT {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "bad_value", format!("`limit_cents` is at most {}", MAX_LIMIT.0));
    }
    let (this, at_ms) = now(&s);
    let tenant = of.tenant(&asked.owner);
    let change = SetLimit { tenant: tenant.clone(), limit, warns: put.warns, actor: asked.actor.clone(), at_ms };
    let logged = match asked.bookings.set_limit(&change).await {
        Ok(logged) => logged,
        Err(e) => return store_failed(&e),
    };
    if let Some(e) = &logged {
        tracing::info!(id = e.id, actor = %e.actor, tenant = %e.tenant, "monthly limit changed");
    }
    match month(asked.bookings, &tenant, this).await {
        Ok(spent) => answer(json!({ "limit": shown(of, spent.as_ref()), "entry": logged.as_ref().map(entry) })),
        Err(e) => store_failed(&e),
    }
}

pub(crate) async fn log(State(s): State<AppState>, headers: HeaderMap, Path((owner, name)): Path<(String, String)>) -> Response {
    let (asked, of) = match ask(&s, &headers, &owner, Role::Maintain).and_then(|asked| Ok((asked, of_named(&name)?))) {
        Ok(asked) => asked,
        Err(r) => return r,
    };
    match asked.bookings.limit_log(&of.tenant(&asked.owner), MAX_LIMIT_LOG).await {
        Ok(entries) => answer(json!({ "owner": asked.owner, "of": of.name(), "entries": entries.iter().map(entry).collect::<Vec<_>>() })),
        Err(e) => store_failed(&e),
    }
}

/// One line of the page.
struct Line {
    tenant: String,
    spent: Spent,
    changed: Option<LimitEntry>,
}

/// `GET /limits/`. The gate (`access`) has let only an admin through.
pub(crate) async fn page(State(state): State<AppState>) -> Response {
    let Some(bookings) = state.0.bookings.as_deref() else { return ApiError::not_found().into_response() };
    let (this, _) = now(&state);
    match lines(bookings, this).await {
        Ok(lines) => {
            let headers = [
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
                ),
                (header::CACHE_CONTROL, "no-store"),
            ];
            (headers, Html(render(this, &lines))).into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "could not read the limits");
            (StatusCode::SERVICE_UNAVAILABLE, "the limits can't be read now").into_response()
        }
    }
}

async fn lines(bookings: &dyn Bookings, this: Month) -> Result<Vec<Line>, BookingError> {
    let mut lines = Vec::new();
    for (tenant, _) in bookings.budgets().await? {
        let spent = bookings.month(&tenant, this).await?;
        let changed = bookings.limit_log(&tenant, 1).await?.pop();
        lines.push(Line { tenant, spent, changed });
    }
    Ok(lines)
}

const STYLE: &str = "body{font:14px/1.4 system-ui,sans-serif;margin:1.5rem;max-width:72rem}h1{font-size:1.3rem}\
    table{border-collapse:collapse;width:100%}td,th{text-align:left;padding:.3rem .5rem;border-top:1px solid #ccc;vertical-align:top}\
    .num{text-align:right;font-variant-numeric:tabular-nums}.over{color:#cf222e;font-weight:600}";

fn render(this: Month, lines: &[Line]) -> String {
    let mut out = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>mek: limits</title><style>{STYLE}</style></head><body><h1>mek: spending in {this}</h1>"
    );
    if lines.is_empty() {
        out.push_str("<p>No tenant has a limit, so no machine starts.</p></body></html>");
        return out;
    }
    out.push_str(
        "<table><tr><th>Tenant</th><th>For</th><th class=\"num\">Limit</th><th>At the limit</th><th class=\"num\">Volumes</th>\
         <th class=\"num\">Spent</th><th class=\"num\">Booked</th><th class=\"num\">In all</th><th>Last change</th></tr>",
    );
    for Line { tenant, spent, changed } in lines {
        let (owner, of) = Of::paid_by(tenant);
        let changed = changed.as_ref().map_or_else(String::new, |e| {
            let at = i64::try_from(e.at_ms).ok().and_then(crate::checks::utc).unwrap_or_default();
            format!("{} by {}", escape(&at), escape(&e.actor))
        });
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td class=\"num\">{}</td><td>{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td>\
             <td class=\"num\">{}</td><td class=\"num{}\">{}</td><td>{changed}</td></tr>",
            escape(owner),
            of.name(),
            spent.limit,
            if spent.warns { "warns" } else { "stops" },
            spent.server,
            spent.settled,
            spent.booked,
            if spent.committed() >= spent.limit { " over" } else { "" },
            spent.committed(),
        );
    }
    out.push_str("</table></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Config;
    use axum::Router;
    use axum::http::Request;
    use mek_machines::{Ask, Budget, MemBookings, Size};
    use std::time::Duration;
    use tower::ServiceExt as _;

    const ADMIN: &str = "admin-token-aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MAINTAINER: &str = "maintainer-token-bbbbbbbbbbbbbbbbbbbbbbb";
    const WRITER: &str = "writer-token-cccccccccccccccccccccccccccc";
    const BOT: &str = "bot-token-ddddddddddddddddddddddddddddddd";
    const OTHER: &str = "other-token-eeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    /// 2026-12-18 12:00 UTC.
    const NOW: Duration = Duration::from_hours(499_332);

    fn tokens() -> Arc<ApiTokens> {
        let text = format!(
            "user:ana acme admin {ADMIN}\nuser:ben acme maintain {MAINTAINER}\nuser:cy acme write {WRITER}\n\
             agent:waaagh@ana acme settings:write {BOT}\nuser:dee other admin {OTHER}"
        );
        Arc::new(ApiTokens::parse(&text).expect("tokens"))
    }

    fn app(bookings: &Arc<MemBookings>) -> Router {
        let limits = Some(LimitsApi::new(tokens(), bookings.clone()));
        let clock = Arc::new(mek_core::clock::Fake::at_unix(NOW.as_secs()));
        crate::router(AppState::new(Config { clock, limits, ..Config::default() }))
    }

    async fn call(app: &Router, method: &str, path: &str, headers: &[(&str, String)], body: &str) -> (StatusCode, JsonValue) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        let response = app.clone().oneshot(request.body(Body::from(body.to_owned())).expect("request")).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&bytes).unwrap_or(JsonValue::Null))
    }

    fn bearer(token: &str) -> Vec<(&'static str, String)> {
        vec![("authorization", format!("Bearer {token}"))]
    }

    const LIMITS: &str = "/api/owners/acme/limits";
    const MACHINES: &str = "/api/owners/acme/limits/machines";

    #[tokio::test]
    async fn an_admin_sets_a_limit_that_the_next_booking_is_held_to() {
        let bookings = Arc::new(MemBookings::new());
        let app = app(&bookings);
        let (status, before) = call(&app, "GET", LIMITS, &bearer(MAINTAINER), "").await;
        assert_eq!((status, before["month"].as_str()), (StatusCode::OK, Some("2026-12")));
        assert_eq!(before["limits"], json!([{ "of": "machines", "limit_cents": null }, { "of": "boxes", "limit_cents": null }]));

        let (status, set) = call(&app, "PUT", MACHINES, &bearer(ADMIN), r#"{"limit_cents": 40, "warns": false}"#).await;
        assert_eq!((status, set["limit"]["limit_cents"].as_u64()), (StatusCode::OK, Some(40)), "{set}");
        assert_eq!((set["entry"]["actor"].as_str(), &set["entry"]["old"]), (Some("user:ana"), &JsonValue::Null));
        let (_, again) = call(&app, "PUT", MACHINES, &bearer(ADMIN), r#"{"limit_cents": 40, "warns": false}"#).await;
        assert_eq!(again["entry"], JsonValue::Null, "nothing changed, nothing logged");

        let ask = |id: &str| Ask {
            id: id.to_owned(),
            tenant: "acme".to_owned(),
            job: "job".to_owned(),
            size: Size::PERFORMANCE_8X,
            time_limit: Duration::from_hours(1),
            now: NOW,
        };
        bookings.book(&ask("aaaaaaa1")).await.expect("37 cents fit under 40");
        assert!(matches!(bookings.book(&ask("aaaaaaa2")).await, Err(BookingError::Refused(_))));
        let (status, _) = call(&app, "PUT", MACHINES, &bearer(ADMIN), r#"{"limit_cents": 80, "warns": true}"#).await;
        assert_eq!(status, StatusCode::OK);
        bookings.book(&ask("aaaaaaa2")).await.expect("the new limit, with no restart");

        let (_, after) = call(&app, "GET", LIMITS, &bearer(MAINTAINER), "").await;
        let machines = &after["limits"][0];
        assert_eq!((machines["booked_cents"].as_u64(), machines["warns"].as_bool()), (Some(74), Some(true)));
        let (_, log) = call(&app, "GET", &format!("{MACHINES}/log"), &bearer(MAINTAINER), "").await;
        assert_eq!(log["entries"].as_array().map(Vec::len), Some(2));
        assert_eq!(log["entries"][0]["old"], json!({ "limit_cents": 40, "warns": false }), "newest first");
    }

    /// No one but a person with the role gets an amount, whatever they present, and nobody else changes one.
    #[tokio::test]
    async fn amounts_are_only_for_a_person_with_the_role_in_that_tenant() {
        let bookings = Arc::new(MemBookings::new());
        bookings.set_budget("acme", Budget { limit: Cents(98_765), server: Cents::ZERO, warns: false }).await.expect("budget");
        let app = app(&bookings);
        let mut acting = bearer(ADMIN);
        acting.push((ACTING_AS, "agent".to_owned()));
        let refused = [
            (Vec::new(), StatusCode::UNAUTHORIZED),
            (bearer("not-a-token"), StatusCode::UNAUTHORIZED),
            (bearer(WRITER), StatusCode::FORBIDDEN),
            (bearer(BOT), StatusCode::FORBIDDEN),
            (bearer(OTHER), StatusCode::FORBIDDEN),
            (acting, StatusCode::FORBIDDEN),
        ];
        let body = r#"{"limit_cents": 1, "warns": true}"#;
        for (headers, expected) in refused {
            for (method, path) in [("GET", LIMITS.to_owned()), ("GET", format!("{MACHINES}/log")), ("PUT", MACHINES.to_owned())] {
                let (status, answer) = call(&app, method, &path, &headers, body).await;
                assert_eq!(status, expected, "{method} {path} {headers:?}");
                assert!(!answer.to_string().contains("98765"), "{answer}");
            }
        }
        assert_eq!(call(&app, "PUT", MACHINES, &bearer(MAINTAINER), body).await.0, StatusCode::FORBIDDEN, "a maintainer only reads");
        let budgets = bookings.budgets().await.expect("budgets");
        assert_eq!(budgets.iter().map(|(_, b)| b.limit).collect::<Vec<_>>(), vec![Cents(98_765)], "unchanged");
    }

    #[tokio::test]
    async fn a_body_that_isnt_a_limit_changes_nothing() {
        let bookings = Arc::new(MemBookings::new());
        let app = app(&bookings);
        for (path, body, expected) in [
            (MACHINES, "", StatusCode::BAD_REQUEST),
            (MACHINES, r#"{"limit_cents": 40}"#, StatusCode::BAD_REQUEST),
            (MACHINES, r#"{"limit_cents": -1, "warns": false}"#, StatusCode::BAD_REQUEST),
            (MACHINES, r#"{"limit_cents": 1.5, "warns": false}"#, StatusCode::BAD_REQUEST),
            (MACHINES, r#"{"limit_cents": 40, "warns": false, "of": "boxes"}"#, StatusCode::BAD_REQUEST),
            (MACHINES, r#"{"limit_cents": 100000001, "warns": false}"#, StatusCode::UNPROCESSABLE_ENTITY),
            ("/api/owners/acme/limits/rent", r#"{"limit_cents": 40, "warns": false}"#, StatusCode::NOT_FOUND),
        ] {
            assert_eq!(call(&app, "PUT", path, &bearer(ADMIN), body).await.0, expected, "{path} {body}");
        }
        assert_eq!(bookings.budgets().await, Ok(Vec::new()));
    }

    /// `/limits/` is there only with Access, and only for an admin.
    #[tokio::test]
    async fn the_page_shows_every_limit_only_to_an_admin() {
        use crate::access::tests::{access, token};
        let bookings = Arc::new(MemBookings::new());
        for (tenant, limit) in [("acme", 98_765), ("box:acme", 4_321)] {
            let change = SetLimit { tenant: tenant.to_owned(), limit: Cents(limit), warns: false, actor: "user:<b>".to_owned(), at_ms: 0 };
            bookings.set_limit(&change).await.expect("set");
        }
        let get = |app: Router, token: Option<String>| async move {
            let mut request = Request::builder().uri("/limits/");
            if let Some(token) = token {
                request = request.header(crate::access::HEADER, token);
            }
            let response = app.oneshot(request.body(Body::empty()).expect("request")).await.expect("response");
            let status = response.status();
            if status == StatusCode::OK {
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let policy = response.headers()[header::CONTENT_SECURITY_POLICY].to_str().expect("text");
                assert!(policy.starts_with("default-src 'none'") && !policy.contains("script-src"), "{policy}");
            }
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&bytes).into_owned())
        };
        let open = crate::router(AppState::new(Config { bookings: Some(bookings.clone()), ..Config::default() }));
        assert_eq!(get(open, None).await.0, StatusCode::NOT_FOUND, "never without Access");

        let clock = mek_core::clock::Fake::at_unix(crate::access::tests::NOW);
        let (gate, _) = access(clock.clone());
        let config = Config { access: Some(Arc::new(gate)), clock: Arc::new(clock), bookings: Some(bookings), ..Config::default() };
        let app = crate::router(AppState::new(config));
        for refused in [None, Some(token("stranger@example.com"))] {
            let (status, page) = get(app.clone(), refused).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(!page.contains("987.65"), "{page}");
        }
        let (status, page) = get(app, Some(token("owner@example.com"))).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("$987.65") && page.contains("$43.21") && page.contains("boxes"), "{page}");
        assert!(page.contains("user:&lt;b&gt;") && !page.contains("<b>"), "{page}");
    }
}
