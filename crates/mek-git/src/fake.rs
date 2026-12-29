//! A bucket in memory, which takes only the URL mek would sign for that request at that moment.

use crate::remote::Transport;
use bytes::Bytes;
use mek_client::s3::Bucket;
use mek_core::cache::BoxFut;
use mek_core::clock::{SharedClock, lock};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

/// What goes wrong with the next request of a method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No answer, and nothing stored.
    Cut,
    /// The first half of an upload is stored, and no answer.
    Torn,
    /// This status, and nothing stored.
    Status(u16),
}

/// The bucket.
pub struct FakeS3 {
    bucket: Bucket,
    clock: SharedClock,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Bytes>,
    faults: Vec<(&'static str, Fault)>,
    requests: Vec<(&'static str, String)>,
}

impl FakeS3 {
    /// An empty one, checking signatures of `bucket` against `clock`'s time.
    #[must_use]
    pub fn new(clock: SharedClock) -> FakeS3 {
        let bucket = Bucket {
            endpoint: "https://acct.r2.cloudflarestorage.com".to_owned(),
            bucket: "mek-git-test".to_owned(),
            region: "auto".to_owned(),
            key_id: "id".to_owned(),
            secret: "not-a-secret".to_owned(),
        };
        FakeS3 { bucket, clock, state: Mutex::default() }
    }

    /// The bucket to sign for.
    #[must_use]
    pub fn bucket(&self) -> Bucket {
        self.bucket.clone()
    }

    /// Every object's key, sorted.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        lock(&self.state).objects.keys().cloned().collect()
    }

    /// The requests so far, as method and key.
    #[must_use]
    pub fn requests(&self) -> Vec<(&'static str, String)> {
        lock(&self.state).requests.clone()
    }

    /// Makes the next `times` requests of `method` go wrong.
    pub fn fail(&self, method: &'static str, fault: Fault, times: usize) {
        lock(&self.state).faults.extend(std::iter::repeat_n((method, fault), times));
    }

    /// Replaces the object at `key`, or removes it.
    pub fn set(&self, key: &str, body: Option<Bytes>) {
        let mut state = lock(&self.state);
        match body {
            Some(body) => state.objects.insert(key.to_owned(), body),
            None => state.objects.remove(key),
        };
    }

    /// The object at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Bytes> {
        lock(&self.state).objects.get(key).cloned()
    }

    fn answer(&self, method: &'static str, url: &str, body: Option<Bytes>) -> Result<(u16, Bytes), String> {
        let path = url.split('?').next().unwrap_or_default();
        let prefix = format!("{}/{}/", self.bucket.endpoint, self.bucket.bucket);
        let Some(key) = path.strip_prefix(&prefix) else { return Ok((404, Bytes::new())) };
        if url != self.bucket.presign(method, key, self.clock.unix(), Duration::from_mins(15)) {
            return Ok((403, Bytes::new()));
        }
        let mut state = lock(&self.state);
        state.requests.push((method, key.to_owned()));
        let fault = state.faults.iter().position(|(m, _)| *m == method).map(|at| state.faults.remove(at).1);
        match fault {
            Some(Fault::Cut) => return Err("the connection was cut".to_owned()),
            Some(Fault::Torn) => {
                if let Some(body) = body {
                    state.objects.insert(key.to_owned(), body.slice(..body.len() / 2));
                }
                return Err("the connection was cut".to_owned());
            }
            Some(Fault::Status(status)) => return Ok((status, Bytes::new())),
            None => {}
        }
        Ok(match method {
            "PUT" => {
                state.objects.insert(key.to_owned(), body.unwrap_or_default());
                (200, Bytes::new())
            }
            _ => state.objects.get(key).map_or_else(|| (404, Bytes::new()), |body| (200, body.clone())),
        })
    }
}

impl Transport for FakeS3 {
    fn send<'a>(&'a self, method: &'static str, url: &'a str, body: Option<Bytes>) -> BoxFut<'a, Result<(u16, Bytes), String>> {
        Box::pin(std::future::ready(self.answer(method, url, body)))
    }
}
