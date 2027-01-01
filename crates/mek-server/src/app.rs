//! The app: the files of a Rune web build (`app/`, `scripts/web-build.sh --split`), served under
//! `/app/` only when `mek serve --app-dir` names them. Off by default; the deployed image (ci/Dockerfile)
//! builds the app and turns it on. It shows the runs `read_api` answers; its other surfaces show sample data, and
//! say so, until their operations are served (PRODUCT.md).

use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use crate::error::ApiError;
use crate::state::AppState;

/// Rune draws on a canvas from WebAssembly: scripts and wasm from here only, and nothing framed. The
/// page's own inline scripts are allowed by their hash, so nothing else inline runs.
fn policy(page: Option<&[u8]>) -> String {
    let hashes: String = page.map_or_else(Vec::new, inline_scripts).iter().map(|h| format!(" 'sha256-{h}'")).collect();
    format!(
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'{hashes}; connect-src 'self'; img-src 'self' data: blob:; \
         style-src 'self' 'unsafe-inline'; font-src 'self'; base-uri 'self'; form-action 'none'; frame-ancestors 'none'"
    )
}

/// The page with `<base href="/app/">`, so its relative scripts and chunks load from the build at any
/// route of the app, `/app/northwind/ledger/review` as well as `/app/`.
fn based(page: Vec<u8>) -> Vec<u8> {
    let text = String::from_utf8_lossy(&page);
    if text.contains("<base ") {
        return page;
    }
    // After `<head>`, or after `<html …>` in a page that leaves `<head>` out, as Rune's does.
    let end = text.find("<head>").map(|at| at + "<head>".len()).or_else(|| {
        let at = text.find("<html")?;
        Some(at + text[at..].find('>')? + 1)
    });
    match end {
        Some(end) => format!("{}\n<base href=\"/app/\">{}", &text[..end], &text[end..]).into_bytes(),
        None => page,
    }
}

/// The base64 SHA-256 of each `<script>` in the page that has no `src`, as CSP wants it.
fn inline_scripts(page: &[u8]) -> Vec<String> {
    use base64::Engine as _;
    let text = String::from_utf8_lossy(page);
    let mut found = Vec::new();
    for opening in text.split("<script").skip(1) {
        let Some((attributes, rest)) = opening.split_once('>') else { continue };
        if attributes.contains("src=") {
            continue;
        }
        let Some((body, _)) = rest.split_once("</script>") else { continue };
        let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
        found.push(base64::engine::general_purpose::STANDARD.encode(digest.as_ref()));
    }
    found
}

/// What a file is served as, by its extension. Any other file is a 404.
fn content_type(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension {
        "css" => "text/css; charset=utf-8",
        "html" => "text/html; charset=utf-8",
        "ico" => "image/x-icon",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

/// A path inside the build, or `None` for one that could leave it or names a hidden file.
fn inside(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = path.split('/').collect();
    let fine = parts.iter().all(|p| !p.is_empty() && !p.starts_with('.') && !p.contains('\\') && !p.contains(':'));
    fine.then_some(parts)
}

/// Whether the file's name holds its content's hash, as Rune's split chunks do: `review.0123456789ab.wasm`.
fn hashed(name: &str) -> bool {
    let file = name.rsplit('/').next().unwrap_or(name);
    file.split('.').any(|part| part.len() == 12 && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The hash an address names in `?v=`, as the page's links to `app.js`, `app_bg.wasm`, the loaders
/// and the manifest do (`web-build.sh` stamps the first 16 hex digits of the file's SHA-256).
fn versioned(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|pair| pair.strip_prefix("v=")).filter(|v| v.len() == 16 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A file's stamp, with the time and length it had when it was hashed: a watch build writes files anew.
type Stamp = (SystemTime, u64, String);

/// The stamps of the files asked for, all of them files of the build.
static STAMPS: LazyLock<Mutex<HashMap<PathBuf, Stamp>>> = LazyLock::new(Mutex::default);

/// Whether `version` is this file's own stamp. Only then does the address never change what it
/// serves, and may a browser keep it without asking again. During a deploy the machine before can
/// be asked for the new build's address, and its file must not stay in a browser under that name.
fn is_stamp_of(version: &str, full: &std::path::Path) -> bool {
    let Ok((modified, len)) = std::fs::metadata(full).and_then(|m| Ok((m.modified()?, m.len()))) else { return false };
    let known = STAMPS.lock().unwrap_or_else(PoisonError::into_inner).get(full).cloned();
    if let Some((_, _, stamp)) = known.filter(|(at, size, _)| *at == modified && *size == len) {
        return stamp.eq_ignore_ascii_case(version);
    }
    let Ok(bytes) = std::fs::read(full) else { return false };
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let stamp: String = digest.as_ref().iter().take(8).map(|b| format!("{b:02x}")).collect();
    let same = stamp.eq_ignore_ascii_case(version);
    STAMPS.lock().unwrap_or_else(PoisonError::into_inner).insert(full.to_owned(), (modified, len, stamp));
    same
}

/// The encodings the build has a copy in, best first: the suffix of the copy beside the file and
/// the `Content-Encoding` it is served with. A build compresses its wasm and scripts once, at the
/// highest levels (`app/web/finish.py`), so no request spends CPU on it and the bytes are the fewest.
const ENCODINGS: [(&str, &str); 2] = [(".br", "br"), (".gz", "gzip")];

/// Whether the request's `Accept-Encoding` takes `coding` (and not with `q=0`).
fn accepts(headers: &HeaderMap, coding: &str) -> bool {
    headers.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|item| {
        let mut parts = item.split(';').map(str::trim);
        let name = parts.next().unwrap_or("");
        let refused = parts.any(|p| p.strip_prefix("q=").is_some_and(|q| q.trim().parse::<f32>().is_ok_and(|q| q <= 0.0)));
        name.eq_ignore_ascii_case(coding) && !refused
    })
}

/// The file's bytes, from its compressed copy when the request takes that encoding and the build
/// has one, with the encoding they are in.
fn read(full: &std::path::Path, headers: &HeaderMap) -> Option<(Vec<u8>, Option<&'static str>)> {
    for (suffix, coding) in ENCODINGS {
        if !accepts(headers, coding) {
            continue;
        }
        let mut copy = full.as_os_str().to_owned();
        copy.push(suffix);
        if let Ok(bytes) = std::fs::read(std::path::Path::new(&copy)) {
            return Some((bytes, Some(coding)));
        }
    }
    std::fs::read(full).ok().map(|bytes| (bytes, None))
}

/// The one hidden file served: the build stamp that a watch build (`web-build.sh --watch`) rewrites
/// after each build, and that its `reload.js` polls to reload the page. Absent outside watch builds.
const STAMP: &str = ".stamp";

async fn stamp(root: PathBuf) -> Response {
    let Ok(Ok(bytes)) = tokio::task::spawn_blocking(move || std::fs::read(root.join(STAMP))).await else {
        return ApiError::not_found().into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
    ];
    (StatusCode::OK, headers, bytes.into_iter().take(64).collect::<Vec<u8>>()).into_response()
}

pub(crate) async fn index(state: State<AppState>, query: RawQuery, headers: HeaderMap) -> Response {
    file(state, Path(String::new()), query, headers).await
}

/// A file of the build. A path without an extension is a route of the app, which `index.html` draws.
pub(crate) async fn file(
    State(state): State<AppState>,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let Some(root) = state.0.app.clone() else { return ApiError::not_found().into_response() };
    if path == STAMP {
        return stamp(root).await;
    }
    let route = path.is_empty() || !path.rsplit('/').next().is_some_and(|last| last.contains('.'));
    let name = if route { "index.html".to_owned() } else { path };
    let (Some(parts), Some(kind)) = (inside(&name), content_type(&name)) else { return ApiError::not_found().into_response() };
    let full: PathBuf = parts.iter().fold(root, |at, part| at.join(part));
    let html = kind.starts_with("text/html");
    // The page is rewritten below, so it is read as it is; the rest may come from a compressed copy.
    let wanted = if html { HeaderMap::new() } else { headers };
    let version = versioned(query.as_deref()).filter(|_| !html).map(str::to_owned);
    let found = tokio::task::spawn_blocking(move || {
        let (bytes, encoding) = read(&full, &wanted)?;
        Some((bytes, encoding, version.is_some_and(|v| is_stamp_of(&v, &full))))
    });
    let Ok(Some((bytes, encoding, stamped))) = found.await else {
        return ApiError::not_found().into_response();
    };
    // A chunk named by its hash, or an address carrying it, never changes; everything else, the
    // page and the manifests' bare addresses included, may.
    let cache = if !route && (hashed(&name) || stamped) { "public, max-age=31536000, immutable" } else { "no-cache" };
    let bytes = if html { based(bytes) } else { bytes };
    let page = html.then_some(bytes.as_slice());
    let Ok(policy) = HeaderValue::from_str(&policy(page)) else { return ApiError::not_found().into_response() };
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(kind)),
            (header::CONTENT_SECURITY_POLICY, policy),
            (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
        ],
        bytes,
    )
        .into_response();
    if !html {
        // A cache in between keeps one copy per encoding the browser takes.
        response.headers_mut().insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    if let Some(coding) = encoding {
        response.headers_mut().insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_inside_the_build_are_served() {
        assert_eq!(inside("app_bg.wasm"), Some(vec!["app_bg.wasm"]));
        assert_eq!(inside("chunks/review.0123456789ab.wasm"), Some(vec!["chunks", "review.0123456789ab.wasm"]));
        for bad in ["../secret", "a/../../b", ".env", "a//b", "a\\b", "c:x", ""] {
            assert_eq!(inside(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_page_may_run_its_own_inline_scripts_and_no_others() {
        let page = b"<script type=\"module\">go()</script><script src=\"./app.js\"></script>";
        // printf 'go()' | openssl dgst -sha256 -binary | base64
        assert_eq!(inline_scripts(page), ["5KYv+PUboo5h+0+YAtGRPbwv5d/QxzHslP4YGnUaxRw="]);
        assert!(policy(Some(page)).contains("'wasm-unsafe-eval' 'sha256-5KYv+PUboo5h+0+YAtGRPbwv5d/QxzHslP4YGnUaxRw='"));
        assert!(!policy(None).contains("sha256"));
    }

    #[test]
    fn the_page_loads_its_files_from_the_build_at_any_route() {
        let page = based(b"<html><head><script src=\"./app.js\"></script></head></html>".to_vec());
        assert!(String::from_utf8_lossy(&page).starts_with("<html><head>\n<base href=\"/app/\"><script"));
        assert_eq!(based(page.clone()), page, "once only");
        let headless = based(b"<!doctype html>\n<html lang=\"en\">\n<meta charset=\"utf-8\">".to_vec());
        assert!(String::from_utf8_lossy(&headless).contains("<html lang=\"en\">\n<base href=\"/app/\">\n<meta"));
        assert!(policy(None).contains("base-uri 'self'"));
    }

    #[test]
    fn only_hashed_files_are_cached_for_good() {
        assert!(hashed("review.0123456789ab.wasm") && hashed("x/shared.abcdef012345.wasm"));
        assert!(!hashed("app_bg.wasm") && !hashed("split-manifest.json") && !hashed("index.html"));
    }

    #[test]
    fn an_address_with_its_hash_is_cached_for_good() {
        assert_eq!(versioned(Some("v=0123456789abcdef")), Some("0123456789abcdef"));
        assert_eq!(versioned(Some("x=1&v=0123456789ABCDEF")), Some("0123456789ABCDEF"));
        for other in [None, Some(""), Some("v=0123"), Some("v=0123456789abcdeg"), Some("w=0123456789abcdef")] {
            assert_eq!(versioned(other), None, "{other:?}");
        }
    }

    #[test]
    fn only_the_files_own_stamp_is_kept_for_good() {
        let build = mek_testkit::Scratch::new("app-stamp");
        let file = build.path().join("app.js");
        std::fs::write(&file, "run()").expect("a file");
        // printf 'run()' | shasum -a 256 | cut -c1-16
        assert!(is_stamp_of("02fcae88bd120f59", &file) && is_stamp_of("02FCAE88BD120F59", &file));
        assert!(!is_stamp_of("0123456789abcdef", &file), "another build's");
        std::fs::write(&file, "run(1)").expect("a file");
        assert!(!is_stamp_of("02fcae88bd120f59", &file), "written anew");
        assert!(!is_stamp_of("02fcae88bd120f59", &build.path().join("none.js")));
    }

    #[test]
    fn a_compressed_copy_is_served_only_to_a_browser_that_takes_it() {
        let with = |value: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(value).expect("a header value"));
            h
        };
        assert!(accepts(&with("gzip, deflate, br, zstd"), "br") && accepts(&with("gzip, deflate, br, zstd"), "gzip"));
        assert!(accepts(&with("BR;q=0.5"), "br"));
        assert!(!accepts(&with("gzip"), "br") && !accepts(&with("br;q=0"), "br") && !accepts(&HeaderMap::new(), "gzip"));
        assert!(!accepts(&with("brotli"), "br"), "a name, not a prefix");
    }

    #[test]
    fn only_known_kinds_are_served() {
        assert_eq!(content_type("app_bg.wasm"), Some("application/wasm"));
        assert_eq!(content_type("index.html"), Some("text/html; charset=utf-8"));
        assert_eq!(content_type("key.pem"), None);
        assert_eq!(content_type("README"), None);
    }
}
