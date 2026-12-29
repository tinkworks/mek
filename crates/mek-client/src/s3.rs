//! Signed URLs for an S3-compatible object store, Cloudflare R2 first: the fetch phase's cache (#230,
//! mek-machines) and the git mirrors' packs (mek-git).
//!
//! mek signs short-lived URLs (AWS Signature Version 4, query string form) for one object each: a machine
//! given one talks to the bucket itself, and mek sends its own with [`crate::HttpClient`]. A URL opens one
//! object for one method until it expires. A URL is a password while it lives: never log one.
#![deny(clippy::arithmetic_side_effects)]

use std::fmt::Write as _;
use std::time::Duration;

use ring::{digest, hmac};

/// The longest a signed URL lives: S3's own limit is 7 days, a job's is far less.
pub const MAX_EXPIRY: Duration = Duration::from_hours(6);

/// A bucket and the key that signs for it.
#[derive(Clone)]
pub struct Bucket {
    /// `https://` and the host, with no path: `https://<account>.r2.cloudflarestorage.com`.
    pub endpoint: String,
    /// The bucket's name, the first part of the path (path-style addressing, which R2 and S3 both take).
    pub bucket: String,
    /// The region the signature names: `auto` for R2.
    pub region: String,
    /// The access key's id.
    pub key_id: String,
    /// The secret. Never logged: `Debug` leaves it out.
    pub secret: String,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bucket")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// The variables [`Bucket::from_env`] reads, all needed.
pub const ENV: [&str; 4] = ["MEK_CACHE_ENDPOINT", "MEK_CACHE_BUCKET", "MEK_CACHE_KEY_ID", "MEK_CACHE_SECRET"];

impl Bucket {
    /// The bucket from `MEK_CACHE_ENDPOINT`, `MEK_CACHE_BUCKET`, `MEK_CACHE_KEY_ID`, `MEK_CACHE_SECRET`
    /// and, optionally, `MEK_CACHE_REGION` (default `auto`). `Err` names the first missing or malformed
    /// variable, for the boot log; then jobs fetch everything every time.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Bucket, &'static str> {
        let mut values = ENV.iter().map(|name| get(name).filter(|v| !v.is_empty()).ok_or(*name));
        let mut next = || values.next().unwrap_or(Err("MEK_CACHE_ENDPOINT"));
        let (endpoint, bucket, key_id, secret) = (next()?, next()?, next()?, next()?);
        if !Bucket::endpoint_reads(&endpoint) {
            return Err("MEK_CACHE_ENDPOINT");
        }
        if !Bucket::name_reads(&bucket) {
            return Err("MEK_CACHE_BUCKET");
        }
        let region = get("MEK_CACHE_REGION").filter(|r| !r.is_empty()).unwrap_or_else(|| "auto".to_owned());
        Ok(Bucket { endpoint, bucket, region, key_id, secret })
    }

    /// Whether `endpoint` is `https://` and a host, with no path, query or user.
    #[must_use]
    pub fn endpoint_reads(endpoint: &str) -> bool {
        endpoint.strip_prefix("https://").is_some_and(|host| !host.is_empty() && !host.contains(['/', '?', '#', '@', ' ']))
    }

    /// Whether `bucket` is a bucket's name: lower-case letters, digits, `-` and `.`.
    #[must_use]
    pub fn name_reads(bucket: &str) -> bool {
        !bucket.is_empty() && bucket.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    }

    /// A URL that lets its holder `method` (`GET`, `PUT` or `HEAD`) the object `key` until `expires` after
    /// `now` (seconds since the Unix epoch). Nothing else: the URL signs the host header only, so any
    /// body may be sent with a `PUT`.
    pub fn presign(&self, method: &str, key: &str, now: Duration, expires: Duration) -> String {
        let host = self.endpoint.trim_start_matches("https://");
        let path = format!("/{}/{}", self.bucket, encode(key, false));
        let r = Request { method, host, path: &path, region: &self.region, key_id: &self.key_id, secret: &self.secret };
        presign(r, now, expires.min(MAX_EXPIRY))
    }
}

/// What a signature covers.
struct Request<'a> {
    method: &'a str,
    host: &'a str,
    /// Already encoded.
    path: &'a str,
    region: &'a str,
    key_id: &'a str,
    secret: &'a str,
}

/// AWS Signature Version 4 in the query string, with an unsigned payload, as in
/// <https://docs.aws.amazon.com/AmazonS3/latest/API/sigv4-query-string-auth.html>.
fn presign(r: Request<'_>, now: Duration, expires: Duration) -> String {
    let stamp = timestamp(now.as_secs());
    let date = &stamp[..8];
    let scope = format!("{date}/{}/s3/aws4_request", r.region);
    let credential = format!("{}/{scope}", r.key_id);
    let expires = expires.as_secs().max(1);
    // Sorted by name, as the canonical request needs.
    let query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={stamp}&X-Amz-Expires={expires}&X-Amz-SignedHeaders=host",
        encode(&credential, true)
    );
    let canonical = format!("{}\n{}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD", r.method, r.path, r.host);
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref()));
    let mut key = format!("AWS4{}", r.secret).into_bytes();
    for part in [date, r.region, "s3", "aws4_request"] {
        key = sign(&key, part.as_bytes());
    }
    let signature = hex(&sign(&key, to_sign.as_bytes()));
    format!("https://{}{}?{query}&X-Amz-Signature={signature}", r.host, r.path)
}

fn sign(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len().saturating_mul(2)), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// URI-encodes `s` as Signature Version 4 asks: every byte but `A-Z a-z 0-9 - . _ ~` as `%XX`, and `/` too
/// when `slash` (a query value), but not in a path.
fn encode(s: &str, slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || (b == b'/' && !slash) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `YYYYMMDDTHHMMSSZ` for `secs` since the Unix epoch, by Howard Hinnant's `civil_from_days`
/// (<https://howardhinnant.github.io/date_algorithms.html>).
#[expect(clippy::arithmetic_side_effects, reason = "secs / 86,400 ≤ 2.2e14: every step fits in u64")]
fn timestamp(secs: u64) -> String {
    let (days, rest) = (secs / 86_400, secs % 86_400);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

#[cfg(test)]
#[expect(clippy::duration_suboptimal_units, reason = "Unix times in seconds, as a signature counts them")]
mod tests {
    use super::*;

    /// AWS's own example for a presigned GET (the page `presign` links to): its keys, its time, its signature.
    #[test]
    fn signs_as_aws_documents() {
        let r = Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            region: "us-east-1",
            key_id: "AKIAIOSFODNN7EXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        };
        // 2013-05-24T00:00:00Z
        let url = presign(r, Duration::from_secs(1_369_353_600), Duration::from_secs(86_400));
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20130524T000000Z\
             &X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn timestamps_of_known_moments() {
        assert_eq!(timestamp(0), "19700101T000000Z");
        assert_eq!(timestamp(951_782_400), "20000229T000000Z");
        assert_eq!(timestamp(1_797_642_000), "20261219T010000Z");
        assert_eq!(timestamp(1_797_642_000 + 86_399), "20261220T005959Z");
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    #[test]
    fn a_bucket_reads_its_variables_and_names_the_first_one_wrong() {
        let full = [
            ("MEK_CACHE_ENDPOINT", "https://acct.r2.cloudflarestorage.com"),
            ("MEK_CACHE_BUCKET", "mek-cache"),
            ("MEK_CACHE_KEY_ID", "id"),
            ("MEK_CACHE_SECRET", "s3cret"),
        ];
        let b = Bucket::from_env(env(&full)).expect("bucket");
        assert_eq!(b.region, "auto");
        assert!(!format!("{b:?}").contains("s3cret"), "Debug leaves the secret out");
        assert_eq!(Bucket::from_env(env(&full[..3])).err(), Some("MEK_CACHE_SECRET"));
        assert_eq!(Bucket::from_env(env(&full[1..])).err(), Some("MEK_CACHE_ENDPOINT"));
        let mut http = full;
        http[0].1 = "http://acct.r2.cloudflarestorage.com";
        assert_eq!(Bucket::from_env(env(&http)).err(), Some("MEK_CACHE_ENDPOINT"));
        let mut pathy = full;
        pathy[0].1 = "https://host/path";
        assert_eq!(Bucket::from_env(env(&pathy)).err(), Some("MEK_CACHE_ENDPOINT"));
        let mut upper = full;
        upper[1].1 = "Mek";
        assert_eq!(Bucket::from_env(env(&upper)).err(), Some("MEK_CACHE_BUCKET"));
    }

    #[test]
    fn a_url_names_one_object_path_style_and_caps_its_life() {
        let b = Bucket {
            endpoint: "https://acct.r2.cloudflarestorage.com".to_owned(),
            bucket: "mek-cache".to_owned(),
            region: "auto".to_owned(),
            key_id: "id".to_owned(),
            secret: "s".to_owned(),
        };
        let url = b.presign("PUT", "fetch/o/r/main/ab cd.tar.zst", Duration::from_secs(1_797_642_000), Duration::from_secs(86_400 * 30));
        assert!(url.starts_with("https://acct.r2.cloudflarestorage.com/mek-cache/fetch/o/r/main/ab%20cd.tar.zst?"), "{url}");
        assert!(url.contains("X-Amz-Expires=21600&"), "capped at six hours: {url}");
        assert!(url.contains("%2Fauto%2Fs3%2Faws4_request"), "{url}");
        let get = b.presign("GET", "fetch/o/r/main/ab cd.tar.zst", Duration::from_secs(1_797_642_000), Duration::from_secs(60));
        assert_ne!(url.rsplit('=').next(), get.rsplit('=').next(), "the method is signed");
    }
}
