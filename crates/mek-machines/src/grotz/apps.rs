//! Tenants' grotz apps on Fly, in mek's own organization: making one, and seeing that one is gone. Nothing here
//! destroys or changes an app: that, and the rest of making a grotz, is #270.
//!
//! No error carries an app's name or Fly's words, which may repeat it: an app's name may be a secret.

use bytes::Bytes;
use http::{HeaderValue, Method, header};
use serde::Deserialize;
use serde_json::json;

use crate::fly::{API, Answer, Http};

/// Why Fly didn't do, or didn't say, what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AppsError {
    #[error("not the name of a tenant's grotz app")]
    Name,
    /// Nothing was made: the name is in use, by anyone on Fly, or the token may not.
    #[error("Fly refused ({0})")]
    Refused(u16),
    /// No answer, or one that doesn't say: what was asked may have taken effect.
    #[error("Fly's answer doesn't tell: {0}")]
    Unknown(&'static str),
}

/// Fly's API for apps, with a token of mek's organization.
pub struct FlyApps<H> {
    http: H,
    api: String,
    organization: String,
    auth: HeaderValue,
}

impl<H> std::fmt::Debug for FlyApps<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlyApps").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Listing {
    total_apps: usize,
    apps: Vec<Listed>,
}

#[derive(Deserialize)]
struct Listed {
    name: String,
}

impl<H: Http> FlyApps<H> {
    /// Apps in the organization with the slug `organization`. `None` if it isn't a slug, or `token` can't be sent.
    pub fn new(http: H, organization: &str, token: &str) -> Option<Self> {
        let slug = !organization.is_empty() && organization.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !slug || token.is_empty() {
            return None;
        }
        let mut auth = HeaderValue::from_str(&if token.contains(' ') { token.to_owned() } else { format!("Bearer {token}") }).ok()?;
        auth.set_sensitive(true);
        Some(FlyApps { http, api: API.to_owned(), organization: organization.to_owned(), auth })
    }

    /// Makes the app. `Ok` only when Fly says that this request made it, which it says once for a name.
    pub async fn create(&self, app: &str) -> Result<(), AppsError> {
        check(app)?;
        let body = json!({ "app_name": app, "org_slug": self.organization });
        match self.send(Method::POST, "", Some(body)).await?.status {
            201 => Ok(()),
            status @ 400..=499 => Err(AppsError::Refused(status)),
            _ => Err(AppsError::Unknown("making the app")),
        }
    }

    /// Whether the app and every volume of it are gone: `Ok(true)` only when Fly says both. The organization's whole
    /// list has to lack the app: a 404 for the app alone is also what a token without access gets.
    pub async fn gone(&self, app: &str) -> Result<bool, AppsError> {
        check(app)?;
        let listed = self.send(Method::GET, &format!("?org_slug={}", self.organization), None).await?;
        let unread = AppsError::Unknown("the list of apps");
        if listed.status != 200 {
            return Err(unread);
        }
        let listing: Listing = serde_json::from_slice(&listed.body).map_err(|_| unread)?;
        if listing.apps.iter().any(|a| a.name == app) {
            return Ok(false);
        }
        if listing.total_apps != listing.apps.len() {
            return Err(unread);
        }
        let volumes = self.send(Method::GET, &format!("/{app}/volumes"), None).await?;
        let unread = AppsError::Unknown("the app's volumes");
        match volumes.status {
            404 => Ok(true),
            200 => serde_json::from_slice::<Vec<serde_json::Value>>(&volumes.body).map(|v| v.is_empty()).map_err(|_| unread),
            _ => Err(unread),
        }
    }

    async fn send(&self, method: Method, path: &str, body: Option<serde_json::Value>) -> Result<Answer, AppsError> {
        let mut headers = vec![(header::AUTHORIZATION, self.auth.clone())];
        if body.is_some() {
            headers.push((header::CONTENT_TYPE, HeaderValue::from_static("application/json")));
        }
        let url = format!("{}/v1/apps{path}", self.api);
        let body = body.map(|b| Bytes::from(b.to_string()));
        self.http.send(method, &url, &headers, body).await.map_err(|_| AppsError::Unknown("no answer came"))
    }
}

fn check(app: &str) -> Result<(), AppsError> {
    if mek_core::grotz::valid_app(app) { Ok(()) } else { Err(AppsError::Name) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderName;
    use mek_core::clock::lock;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    /// Answers from a queue (`None`: no answer comes), and keeps each request's method, path and body.
    #[derive(Default)]
    struct Fly {
        answers: Mutex<Vec<Option<(u16, &'static str)>>>,
        sent: Mutex<Vec<(Method, String, String)>>,
    }

    impl Http for Arc<Fly> {
        fn send(
            &self,
            method: Method,
            url: &str,
            headers: &[(HeaderName, HeaderValue)],
            body: Option<Bytes>,
        ) -> impl Future<Output = Result<Answer, String>> + Send {
            assert!(headers.iter().any(|(k, v)| k == header::AUTHORIZATION && v == "Bearer sekrit"));
            let path = url.strip_prefix(API).expect("Fly's API").to_owned();
            lock(&self.sent).push((method, path, String::from_utf8_lossy(&body.unwrap_or_default()).into_owned()));
            let answer = lock(&self.answers).remove(0);
            std::future::ready(
                answer.map(|(status, body)| Answer { status, body: Bytes::from_static(body.as_bytes()) }).ok_or_else(|| url.to_owned()),
            )
        }
    }

    fn fly(answers: &[Option<(u16, &'static str)>]) -> (Arc<Fly>, FlyApps<Arc<Fly>>) {
        let fly = Arc::new(Fly { answers: Mutex::new(answers.to_vec()), ..Fly::default() });
        (fly.clone(), FlyApps::new(fly, "acme-org", "sekrit").expect("apps"))
    }

    #[tokio::test]
    async fn only_a_201_says_the_app_was_made() {
        let (sent, apps) = fly(&[Some((201, "{}"))]);
        assert_eq!(apps.create("grotz-acme").await, Ok(()));
        let sent = lock(&sent.sent).clone();
        assert_eq!((&sent[0].0, sent[0].1.as_str()), (&Method::POST, "/v1/apps"));
        let body: serde_json::Value = serde_json::from_str(&sent[0].2).expect("json");
        assert_eq!(body, json!({ "app_name": "grotz-acme", "org_slug": "acme-org" }));
        for (answer, error) in [
            (Some((422, r#"{"error":"grotz-acme is taken"}"#)), AppsError::Refused(422)),
            (Some((500, "")), AppsError::Unknown("making the app")),
            (Some((200, "{}")), AppsError::Unknown("making the app")),
            (None, AppsError::Unknown("no answer came")),
        ] {
            let got = fly(&[answer]).1.create("grotz-acme").await.expect_err("not made");
            assert_eq!(got, error);
            assert!(!format!("{got} {got:?}").contains("grotz-acme"));
        }
        let (sent, apps) = fly(&[]);
        assert_eq!(apps.create("mek").await, Err(AppsError::Name));
        assert_eq!(apps.gone("grotz-a/../mek").await, Err(AppsError::Name));
        assert!(lock(&sent.sent).is_empty(), "nothing was asked");
    }

    #[tokio::test]
    async fn an_app_is_gone_only_when_the_whole_list_and_its_volumes_say_so() {
        const WITHOUT: Option<(u16, &str)> = Some((200, r#"{"total_apps":1,"apps":[{"name":"grotz-acme-2"}]}"#));
        const WITH: Option<(u16, &str)> = Some((200, r#"{"total_apps":1,"apps":[{"name":"grotz-acme"}]}"#));
        const PART: Option<(u16, &str)> = Some((200, r#"{"total_apps":2,"apps":[{"name":"grotz-acme-2"}]}"#));
        let list = Err(AppsError::Unknown("the list of apps"));
        let volumes = Err(AppsError::Unknown("the app's volumes"));
        for (answers, gone) in [
            (&[WITHOUT, Some((404, ""))][..], Ok(true)),
            (&[WITHOUT, Some((200, "[]"))], Ok(true)),
            (&[WITHOUT, Some((200, r#"[{"id":"vol_1","state":"pending_destroy"}]"#))], Ok(false)),
            (&[WITHOUT, Some((403, ""))], volumes),
            (&[WITHOUT, Some((200, "{}"))], volumes),
            (&[WITHOUT, None], Err(AppsError::Unknown("no answer came"))),
            (&[WITH], Ok(false)),
            (&[PART], list),
            (&[Some((404, ""))], list),
            (&[Some((200, "{}"))], list),
            (&[None], Err(AppsError::Unknown("no answer came"))),
        ] {
            let (sent, apps) = fly(answers);
            assert_eq!(apps.gone("grotz-acme").await, gone, "{answers:?}");
            let sent = lock(&sent.sent).clone();
            assert!(sent.iter().all(|s| s.0 == Method::GET), "it only reads");
            assert_eq!(sent[0].1, "/v1/apps?org_slug=acme-org");
            assert!(sent.get(1).is_none_or(|s| s.1 == "/v1/apps/grotz-acme/volumes"));
        }
    }

    #[test]
    fn a_bad_organization_or_token_is_refused_and_the_token_never_shown() {
        for (org, token) in [("", "t"), ("a&b", "t"), ("acme", ""), ("acme", "a\nb")] {
            assert!(FlyApps::new(Arc::new(Fly::default()), org, token).is_none(), "{org:?}");
        }
        assert!(!format!("{:?}", fly(&[]).1).contains("sekrit"));
    }
}
