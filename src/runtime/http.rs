//! Sending HTTP requests.

use std::time::{Duration, Instant};
use ureq::RequestExt;

/// Methods servers commonly implement, as defined by RFC 9110 and RFC 5789.
pub const STANDARD_METHODS: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "CONNECT",
];

#[derive(Debug, Clone)]
pub struct Prepared {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct Received {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub duration: Duration,
}

#[derive(Debug, Clone)]
pub struct HttpError {
    pub message: String,
    /// Connection problems and timeouts may succeed when retried.
    pub transient: bool,
    /// The request may have reached the server: its outcome is unknown.
    pub timed_out: bool,
}

pub fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent(concat!("klausur/", env!("CARGO_PKG_VERSION")))
        .build();
    // Every connection gets the early-response check (see `early`).
    use ureq::unversioned::transport::Connector;
    let connector = ureq::unversioned::transport::DefaultConnector::new()
        .chain(super::early::EarlyResponseConnector);
    ureq::Agent::with_parts(
        config,
        connector,
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

pub fn send(agent: &ureq::Agent, req: &Prepared, timeout: Duration) -> Result<Received, HttpError> {
    let started = Instant::now();
    let mut response = run(agent, req, timeout, false)?;
    let (status, headers) = head(&response);
    let body = response
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| HttpError {
            message: format!("failed to read the response body: {}", describe(&e)),
            transient: true,
            timed_out: true,
        })?;
    Ok(Received {
        status,
        headers,
        body,
        duration: started.elapsed(),
    })
}

/// A streamed response: the status and headers, and the body to read as it arrives.
pub struct Opened {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ureq::Body,
}

/// Send a request and return once the headers are in. `timeout` covers sending and the
/// headers, not the body: a stream may never end.
pub fn open(agent: &ureq::Agent, req: &Prepared, timeout: Duration) -> Result<Opened, HttpError> {
    let response = run(agent, req, timeout, true)?;
    let (status, headers) = head(&response);
    Ok(Opened {
        status,
        headers,
        body: response.into_body(),
    })
}

fn head(response: &ureq::http::Response<ureq::Body>) -> (u16, Vec<(String, String)>) {
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    (response.status().as_u16(), headers)
}

fn run(
    agent: &ureq::Agent,
    req: &Prepared,
    timeout: Duration,
    streamed: bool,
) -> Result<ureq::http::Response<ureq::Body>, HttpError> {
    let mut builder = ureq::http::Request::builder()
        .method(req.method.as_str())
        .uri(req.url.as_str());
    for (name, value) in &req.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(req.body.clone().unwrap_or_default())
        .map_err(|e| HttpError {
            message: format!("invalid request: {e}"),
            transient: false,
            timed_out: false,
        })?;
    let config = request.with_agent(agent).configure();
    let config = if streamed {
        // Each step up to the headers has the deadline; the body has none. (A per-call
        // timeout would cover the body too.)
        config
            .timeout_global(None)
            .timeout_resolve(Some(timeout))
            .timeout_connect(Some(timeout))
            .timeout_send_request(Some(timeout))
            .timeout_send_body(Some(timeout))
            .timeout_recv_response(Some(timeout))
            .timeout_recv_body(None)
    } else {
        config.timeout_global(Some(timeout))
    };
    let result = config.allow_non_standard_methods(true).build().run();
    result.map_err(|e| {
        let transient = matches!(
            e,
            ureq::Error::Io(_)
                | ureq::Error::Timeout(_)
                | ureq::Error::ConnectionFailed
                | ureq::Error::HostNotFound
        );
        HttpError {
            timed_out: matches!(e, ureq::Error::Timeout(_)),
            message: describe(&e),
            transient,
        }
    })
}

fn describe(e: &ureq::Error) -> String {
    match e {
        ureq::Error::ConnectionFailed => "connection failed".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        ureq::Error::Timeout(_) => "timed out".into(),
        other => other.to_string(),
    }
}

pub fn is_transient_status(status: u16) -> bool {
    status == 429 || (500..600).contains(&status)
}
