//! mek's account pages (docs/accounts.md, step 6): sign-up, sign-in, two-factor, the mailed links'
//! pages and the security settings, under `/account/`. One HTML page draws them all from its path, with
//! a script and a style sheet of its own, over `/api/account`.
//!
//! They are mek's own pages, not the app's: they work before anyone is signed in, need the browser's
//! passkeys (`navigator.credentials`), and are for whoever the account API is for: with `MEK_ACCOUNTS=on`
//! an admin signed in through Cloudflare Access, with `open` anyone (`accounts`).
//!
//! The policy lets the page run only its own script and style, talk only to its own origin, and be framed
//! by nobody. The page sends no `Referer`, so a mailed link's token, after `#`, never reaches a log.

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

const PAGE: &str = include_str!("account_pages/page.html");
const SCRIPT: &str = include_str!("account_pages/account.js");
const STYLE: &str = include_str!("account_pages/account.css");

/// The pages' Content Security Policy.
pub const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
     img-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn answer(kind: &'static str, cache: &'static str, body: &'static str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
        (header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(POLICY)),
        (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
        (header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
    ];
    (headers, body).into_response()
}

/// `GET /account/` and every page under it: the one page, which draws the one its path names.
pub(crate) async fn page() -> Response {
    answer("text/html; charset=utf-8", "no-store", PAGE)
}

/// `GET /account/account.js`.
pub(crate) async fn script() -> Response {
    answer("text/javascript; charset=utf-8", "no-cache", SCRIPT)
}

/// `GET /account/account.css`.
pub(crate) async fn style() -> Response {
    answer("text/css; charset=utf-8", "no-cache", STYLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_loads_only_its_own_script_and_style() {
        assert!(PAGE.contains(r#"<script src="/account/account.js" defer></script>"#));
        assert!(PAGE.contains(r#"<link rel="stylesheet" href="/account/account.css">"#));
        assert_eq!(PAGE.matches("<script").count(), 1, "no inline script: the policy would refuse it");
        assert!(!PAGE.contains("style="), "no inline style");
        assert!(!SCRIPT.contains("innerHTML"), "text from the server goes in as text");
        assert!(!SCRIPT.contains("eval("));
    }

    #[test]
    fn a_next_address_is_parsed_before_it_is_followed() {
        assert!(SCRIPT.contains("to.origin === location.origin"));
        assert!(!SCRIPT.contains("location.assign(next)"), "a raw `next` may be another site");
    }

    #[tokio::test]
    async fn the_router_serves_the_page_its_script_and_its_style() {
        use crate::accounts::AccountsApi;
        use crate::state::{AppState, Config};
        use axum::body::Body;
        use mek_accounts::{Accounts, MemStore, Policy};
        use std::sync::Arc;
        use tower::ServiceExt as _;
        let accounts =
            Accounts::new(Arc::new(MemStore::new()), Arc::new(mek_core::clock::Fake::default()), Policy::default()).expect("accounts");
        let state = AppState::new(Config { accounts: Some(AccountsApi::new(Arc::new(accounts)).open()), ..Config::default() });
        let app = crate::router(state);
        for (path, kind) in [
            ("/account", "text/html; charset=utf-8"),
            ("/account/", "text/html; charset=utf-8"),
            ("/account/signin", "text/html; charset=utf-8"),
            ("/account/account.js", "text/javascript; charset=utf-8"),
            ("/account/account.css", "text/css; charset=utf-8"),
        ] {
            let req = axum::http::Request::get(path).body(Body::empty()).expect("request");
            let resp = app.clone().oneshot(req).await.expect("response");
            assert_eq!(resp.status(), axum::http::StatusCode::OK, "{path}");
            assert_eq!(resp.headers()[header::CONTENT_TYPE], kind, "{path}");
            assert_eq!(resp.headers()[header::CONTENT_SECURITY_POLICY], POLICY, "{path}");
        }
        let off = crate::router(AppState::new(Config::default()));
        let req = axum::http::Request::get("/account/").body(Body::empty()).expect("request");
        assert_eq!(off.oneshot(req).await.expect("response").status(), axum::http::StatusCode::NOT_FOUND, "off without MEK_ACCOUNTS");
    }

    #[test]
    fn the_script_calls_only_routes_that_exist() {
        let api = include_str!("api.rs");
        for call in SCRIPT.split("\"/api/account").skip(1) {
            let path = format!("/api/account{}", call.split('"').next().unwrap_or_default());
            assert!(api.contains(&format!(".route(\"{path}\"")), "{path} is not a route");
        }
    }
}
