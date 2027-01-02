#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid url {0:?}: {1}")]
    Url(String, String),
    #[error("connect: {0}")]
    Io(#[from] std::io::Error),
    #[error("tls: {0}")]
    Tls(#[from] mek_tls::Error),
    #[error("request: {0}")]
    Request(#[from] hyper_util::client::legacy::Error),
    /// No connection, for the request that dialed and for those that waited for it.
    #[error(transparent)]
    Dial(std::sync::Arc<Error>),
    #[error("reading body: {0}")]
    Body(#[from] hyper::Error),
    #[error("the response is longer than {0} bytes")]
    TooLarge(usize),
    #[error("building request: {0}")]
    Http(#[from] http::Error),
    #[error("timed out after {0:?}")]
    Timeout(std::time::Duration),
    #[error("unexpected status {status}: {body}")]
    Status { status: u16, body: String },
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}
