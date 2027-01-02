use crate::Error;
use crate::dial::{Dials, Lead};
use crate::stream::{Conn, Stream, target};
use bytes::Bytes;
use http::uri::Scheme;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::capture_connection;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use mek_tls::rustls::ClientConfig;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

#[derive(Clone)]
pub struct ClientOptions {
    pub tls: mek_tls::ClientOptions,
    /// Plaintext HTTP/2 with prior knowledge (h2c). Over TLS, HTTP/2 is negotiated by ALPN.
    pub h2c: bool,
    /// Only offer `h2` in ALPN (fail rather than fall back to HTTP/1.1).
    pub http2_only: bool,
    /// Only offer `http/1.1` in ALPN.
    pub http1_only: bool,
    pub timeout: Duration,
    /// The longest response body read, in bytes; a longer one is [`Error::TooLarge`]. `None`: no limit.
    pub max_body: Option<usize>,
    pub pool_max_idle_per_host: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            tls: mek_tls::ClientOptions::default(),
            h2c: false,
            http2_only: false,
            http1_only: false,
            timeout: Duration::from_secs(30),
            max_body: None,
            pool_max_idle_per_host: 64,
        }
    }
}

#[derive(Clone)]
struct Connector {
    tls: Arc<ClientConfig>,
    h2c: bool,
    dials: Dials,
}

impl tower::Service<Uri> for Connector {
    type Response = Conn;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Conn, Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let Connector { tls, h2c, dials } = self.clone();
        Box::pin(async move {
            let (secure, host, port) = target(&uri, &["https"], &["http"])?;
            let origin = uri.scheme().cloned().zip(uri.authority().cloned());
            if let Some(origin) = &origin {
                dials.dialing(origin);
            }
            let stream = Stream::connect(&host, port, secure.then_some(tls)).await?;
            let open = origin.map(|origin| dials.connected(origin, stream.is_h2() || (h2c && !secure)));
            Ok(Conn { io: TokioIo::new(stream), _open: open })
        })
    }
}

/// A fully-read response.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: StatusCode,
    pub version: Version,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T, Error> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    /// Errors on non-2xx statuses, keeping the body for the message.
    pub fn error_for_status(self) -> Result<Self, Error> {
        if self.status.is_success() { Ok(self) } else { Err(Error::Status { status: self.status.as_u16(), body: self.text() }) }
    }
}

/// Pooled HTTP/1.1 + HTTP/2 client. Cheap to clone; clones share the pool. Requests that start together
/// share one HTTP/2 connection, and the error if it can't be made ([`Error::Dial`]).
#[derive(Clone)]
pub struct HttpClient {
    inner: Client<Connector, Full<Bytes>>,
    timeout: Duration,
    max_body: usize,
    dials: Dials,
    /// Whether HTTPS origins may speak HTTP/2, and plaintext ones.
    http2: (bool, bool),
}

impl HttpClient {
    pub fn new(mut opts: ClientOptions) -> Result<Self, Error> {
        opts.tls.alpn = match (opts.http2_only, opts.http1_only) {
            (true, _) => vec![mek_tls::ALPN_H2.to_vec()],
            (_, true) => vec![mek_tls::ALPN_HTTP11.to_vec()],
            _ => vec![mek_tls::ALPN_H2.to_vec(), mek_tls::ALPN_HTTP11.to_vec()],
        };
        let tls = mek_tls::client_config(opts.tls)?;
        let dials = Dials::default();
        let inner = Client::builder(TokioExecutor::new())
            .timer(TokioTimer::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(opts.pool_max_idle_per_host)
            .http2_only(opts.h2c)
            .build(Connector { tls, h2c: opts.h2c, dials: dials.clone() });
        let http2 = (opts.http2_only || !opts.http1_only, opts.h2c);
        Ok(HttpClient { inner, timeout: opts.timeout, max_body: opts.max_body.unwrap_or(usize::MAX), dials, http2 })
    }

    /// Sends `req` once it has a connection or is the one that dials: one at a time to an origin that may
    /// speak HTTP/2.
    async fn request(&self, req: Request<Full<Bytes>>) -> Result<http::Response<Incoming>, Error> {
        let origin = req.uri().scheme().cloned().zip(req.uri().authority().cloned());
        let origin = origin.filter(|(scheme, _)| if *scheme == Scheme::HTTPS { self.http2.0 } else { self.http2.1 });
        let lead = match &origin {
            Some(origin) => self.dials.turn(origin).await?,
            None => None,
        };
        match lead {
            None => Ok(self.inner.request(req).await?),
            Some(lead) => {
                // In a task of its own: the others wait for this dial, also while nobody polls this request.
                let dial = tracing::Instrument::in_current_span(dial(self.inner.clone(), req, lead));
                let task = tokio::spawn(dial);
                let _given_up = AbortOnDrop(task.abort_handle());
                match task.await {
                    Ok(answer) => answer,
                    Err(ended) => match ended.try_into_panic() {
                        Ok(panic) => std::panic::resume_unwind(panic),
                        // The runtime is shutting down.
                        Err(ended) => Err(Error::Io(ended.into())),
                    },
                }
            }
        }
    }

    pub async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(HeaderName, HeaderValue)],
        body: Option<Bytes>,
    ) -> Result<Response, Error> {
        let uri: Uri = url.parse().map_err(|e: http::uri::InvalidUri| Error::Url(url.to_string(), e.to_string()))?;
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let mut req = req.body(Full::new(body.unwrap_or_default()))?;
        // Without its query: in a signed URL that is the password.
        let url = req.uri().to_string();
        let span = tracing::info_span!("http_client", method = %req.method(), url = %url.split('?').next().unwrap_or_default());
        span.in_scope(|| mek_telemetry::propagation::inject(req.headers_mut()));
        let fut = async {
            // Boxed: every caller's future would hold it, and one that sends several times gets too large.
            let resp = Box::pin(self.request(req)).await?;
            let (parts, body) = resp.into_parts();
            let body = Limited::new(body, self.max_body).collect().await.map_err(|e| match e.downcast::<hyper::Error>() {
                Ok(e) => Error::Body(*e),
                Err(_) => Error::TooLarge(self.max_body),
            });
            let body = body?.to_bytes();
            Ok::<_, Error>(Response { status: parts.status, version: parts.version, headers: parts.headers, body })
        };
        tokio::time::timeout(self.timeout, tracing::Instrument::instrument(fut, span)).await.map_err(|_| Error::Timeout(self.timeout))?
    }

    pub async fn get(&self, url: &str) -> Result<Response, Error> {
        self.send(Method::GET, url, &[], None).await
    }

    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T, Error> {
        self.get(url).await?.error_for_status()?.json()
    }

    pub async fn post_json<B: Serialize, T: DeserializeOwned>(&self, url: &str, body: &B) -> Result<T, Error> {
        let json = Bytes::from(serde_json::to_vec(body)?);
        let ct = [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        self.send(Method::POST, url, &ct, Some(json)).await?.error_for_status()?.json()
    }
}

/// Ends a task when the future that waits for it is dropped.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends the request that dials, and tells those that wait how the dial ended.
async fn dial(
    client: Client<Connector, Full<Bytes>>,
    mut req: Request<Full<Bytes>>,
    lead: Lead,
) -> Result<http::Response<Incoming>, Error> {
    let mut captured = capture_connection(&mut req);
    let mut answer = client.request(req);
    let early = tokio::select! {
        biased;
        answer = &mut answer => Some(answer),
        _ = captured.wait_for_connection_metadata() => None,
    };
    // The pool tells of the connection once it can give it to others too. Told of none: the dial failed.
    if let Some(Err(error)) = early {
        let error = Error::Request(error);
        if captured.connection_metadata().is_some() {
            lead.end(Ok(()));
            return Err(error);
        }
        let error = Arc::new(error);
        lead.end(Err(error.clone()));
        return Err(Error::Dial(error));
    }
    lead.end(Ok(()));
    match early {
        Some(Ok(answer)) => Ok(answer),
        _ => Ok(answer.await?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dial::Origin;
    use futures_util::future::join_all;
    use std::convert::Infallible;
    use tokio::net::TcpListener;
    use tokio::sync::{Barrier, watch};
    use tokio::task::JoinSet;

    const SENDERS: usize = 16;

    /// What the server does with a connection, before anything is read from it.
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        Serve,
        HangUp,
        NeverAnswer,
    }

    struct Server {
        origin: Origin,
        accepted: watch::Receiver<usize>,
        /// Requests sent. The server leaves a connection alone until there are `hold` of them, so that all of
        /// them start before the first connection is ready, on any host.
        started: watch::Sender<usize>,
        client: HttpClient,
        /// Dropped, it ends the server's tasks.
        _tasks: JoinSet<()>,
    }

    impl Server {
        /// A server with `alpn` over TLS, or HTTP/2 in plaintext without one. An HTTP/1.1 answer waits until
        /// `together` requests are there. `then` says what the nth connection gets, and the last entry the rest.
        async fn start(alpn: Option<&[u8]>, hold: usize, together: usize, then: &'static [Then]) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
            let port = listener.local_addr().expect("an address").port();
            let pair = mek_tls::self_signed(&["127.0.0.1".into()]).expect("a certificate");
            let tls = alpn.map(|alpn| mek_tls::server_config(pair.identity.clone(), &[alpn]).expect("a config"));
            let http2 = alpn != Some(mek_tls::ALPN_HTTP11);
            let (count, accepted) = watch::channel(0);
            let (started, starts) = watch::channel(0);
            let barrier = Arc::new(Barrier::new(together));
            let mut tasks = JoinSet::new();
            let secure = tls.is_some();
            tasks.spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    let (tcp, _) = listener.accept().await.expect("a connection");
                    let nth: usize = *count.borrow();
                    count.send_replace(nth + 1);
                    let then = then[nth.min(then.len() - 1)];
                    let (tls, barrier, mut starts) = (tls.clone(), barrier.clone(), starts.clone());
                    connections.spawn(async move {
                        starts.wait_for(|n| *n >= hold).await.expect("the test runs");
                        match then {
                            Then::HangUp => drop(tcp),
                            Then::NeverAnswer => std::future::pending().await,
                            Then::Serve => match tls {
                                None => answer(Stream::Plain(tcp), http2, barrier).await,
                                Some(tls) => {
                                    if let Ok(tls) = tokio_rustls::TlsAcceptor::from(tls).accept(tcp).await {
                                        answer(tls, http2, barrier).await;
                                    }
                                }
                            },
                        }
                    });
                }
            });
            let scheme = if secure { http::uri::Scheme::HTTPS } else { http::uri::Scheme::HTTP };
            let origin = (scheme, format!("127.0.0.1:{port}").parse().expect("an authority"));
            let trust = mek_tls::Trust::Custom(pair.identity.certs);
            let tls = mek_tls::ClientOptions { trust, ..Default::default() };
            let client = HttpClient::new(ClientOptions { h2c: !secure, tls, ..ClientOptions::default() }).expect("a client");
            Server { origin, accepted, started, client, _tasks: tasks }
        }

        async fn get(&self) -> Result<Response, Error> {
            self.started.send_modify(|n| *n += 1);
            self.client.get(&format!("{}://{}/", self.origin.0, self.origin.1)).await
        }

        fn accepted(&self) -> usize {
            *self.accepted.borrow()
        }
    }

    async fn answer<S>(stream: S, http2: bool, barrier: Arc<Barrier>)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let service = hyper::service::service_fn(move |_: Request<hyper::body::Incoming>| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                Ok::<_, Infallible>(http::Response::new(Full::new(Bytes::from_static(b"ok"))))
            }
        });
        let io = TokioIo::new(stream);
        // An error: the client closed the connection.
        if http2 {
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(io, service).await;
        } else {
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, service).await;
        }
    }

    /// hyper's pool alone dials 16 times here over TLS: it has no connection to share until ALPN has said
    /// that one does for all.
    #[tokio::test]
    async fn requests_that_start_together_share_one_http2_connection() {
        for alpn in [Some(mek_tls::ALPN_H2), None] {
            let server = Server::start(alpn, SENDERS, 1, &[Then::Serve]).await;
            for answer in join_all((0..SENDERS).map(|_| server.get())).await {
                assert_eq!(answer.expect("an answer").version, Version::HTTP_2);
            }
            assert_eq!(server.accepted(), 1, "connections, ALPN {alpn:?}");
        }
    }

    #[tokio::test]
    async fn a_dial_that_fails_fails_all_that_wait_for_it_and_the_next_request_dials_again() {
        let server = Server::start(Some(mek_tls::ALPN_H2), SENDERS, 1, &[Then::HangUp, Then::Serve]).await;
        for answer in join_all((0..SENDERS).map(|_| server.get())).await {
            let error = answer.expect_err("the server hung up");
            assert!(matches!(&error, Error::Dial(why) if matches!(**why, Error::Request(_))), "{error:?}");
        }
        assert_eq!(server.accepted(), 1, "one dial for all");
        server.get().await.expect("an answer");
        assert_eq!(server.accepted(), 2);
    }

    #[tokio::test]
    async fn when_the_request_that_dials_is_given_up_one_of_the_others_dials() {
        let server = Server::start(Some(mek_tls::ALPN_H2), SENDERS, 1, &[Then::NeverAnswer, Then::Serve]).await;
        let mut first = Box::pin(server.get());
        assert!(std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending())).await);
        let mut accepted = server.accepted.clone();
        let others = join_all((1..SENDERS).map(|_| server.get()));
        let given_up = async {
            accepted.wait_for(|n| *n > 0).await.expect("the first dial");
            drop(first);
        };
        let (answers, ()) = tokio::join!(others, given_up);
        assert!(answers.iter().all(Result::is_ok), "{answers:?}");
        assert_eq!(server.accepted(), 2);
    }

    /// A caller can keep a request and not poll it, as `select!` does while one of its arms runs.
    #[tokio::test]
    async fn the_others_get_their_answer_while_nobody_polls_the_request_that_dials() {
        for alpn in [Some(mek_tls::ALPN_H2), None] {
            let server = Server::start(alpn, SENDERS, 1, &[Then::Serve]).await;
            let mut first = Box::pin(server.get());
            assert!(std::future::poll_fn(|cx| Poll::Ready(first.as_mut().poll(cx).is_pending())).await);
            for answer in join_all((1..SENDERS).map(|_| server.get())).await {
                answer.expect("an answer, with the first request unpolled");
            }
            first.await.expect("an answer");
            assert_eq!(server.accepted(), 1, "connections, ALPN {alpn:?}");
        }
    }

    /// HTTP/1.1 gives no answer here until both requests are there, each on its own connection.
    #[tokio::test]
    async fn http1_requests_at_once_dont_wait_for_each_other() {
        let server = Server::start(Some(mek_tls::ALPN_HTTP11), 2, 2, &[Then::Serve]).await;
        for answer in join_all([server.get(), server.get()]).await {
            assert_eq!(answer.expect("an answer").version, Version::HTTP_11);
        }
        assert_eq!(server.accepted(), 2);
    }

    /// Only what the pool can still give out counts as a connection: when it has to dial, or the connection
    /// has ended, the next request leads again. An old connection's end doesn't take a newer one's place.
    #[tokio::test]
    async fn a_connection_that_ended_is_dialed_once_again() {
        let dials = Dials::default();
        let origin: Origin = (http::uri::Scheme::HTTPS, "example.com".parse().expect("an authority"));
        let leads = async || dials.turn(&origin).await.expect("no dial failed").is_some();
        assert!(leads().await, "nothing is open");
        let old = dials.connected(origin.clone(), true);
        assert!(!leads().await);
        dials.dialing(&origin);
        assert!(leads().await, "the pool had none to give out");
        let new = dials.connected(origin.clone(), true);
        drop(old);
        assert!(!leads().await, "the new one is open");
        drop(new);
        assert!(leads().await);
    }
}
