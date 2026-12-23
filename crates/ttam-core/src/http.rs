//! A small synchronous HTTPS client for a provider's own usage endpoint.
//!
//! A request is a GET, or a POST of a JSON body. It goes only to an origin on the
//! client's fixed list, by a route fixed in the code, and follows no
//! redirect. An error is a fixed message that never holds a header, a body,
//! a token or a URL.
//!
//! A call returns by its deadline, the request's total limit, or soon after
//! one of the caller's cancel flags is set. The request runs on a worker
//! thread of its own, so that the call can return before it is done. No
//! write of the request begins once a flag is set, and no write on its
//! connection begins once the call has returned; a write that had already
//! begun may finish. The worker ends by the same deadline: every phase of
//! the request (name lookup, connect, TLS, write, read) runs only for the
//! time left until it, and once the call has returned its connection is
//! closed. A name lookup the system does not let go of may outlast the
//! worker on a thread of its own, which holds only the host name.
//!
//! The token's copies: the one read from the saved sign-in, the [`Bearer`]
//! and the buffer its header is built in are zeroed when they are dropped,
//! before the request is made. The header value the HTTP library holds, and
//! the library's and the TLS layer's buffers the request is written
//! through, are freed when the worker ends, without being zeroed: at most
//! the request's total limit after the call began, also when the call
//! returned before.
//!
//! An answer's body, which can name a person, is read into a buffer of its
//! bound that is zeroed when it is dropped, on every way out: also when the
//! call returned before the worker could hand it over, and when the read
//! fails part way. The library's and the TLS layer's buffers it is read
//! through are freed as the request's are.

use crate::secret::Secret;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use ureq::http::{self, HeaderValue};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport as Wire,
};
use zeroize::{Zeroize, Zeroizing};

/// How often a waiting call looks at its cancel flags.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// The flags that stop a call: it ends soon after any one of them is set.
pub type Cancel<'a> = &'a [Arc<AtomicBool>];

pub(crate) fn cancelled(cancel: Cancel<'_>) -> bool {
    cancel.iter().any(|flag| flag.load(Ordering::Relaxed))
}

/// The scheme and host a request may go to, fixed in the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin {
    scheme: Scheme,
    /// The host, and in tests a port.
    authority: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Https,
    /// A plain-text listener on this machine, for tests of the transport.
    #[cfg(test)]
    Http,
}

impl Origin {
    /// HTTPS to `host`, a lower-case host name with no port, path or user.
    /// In a `const` a wrong host fails the build.
    pub const fn https(host: &'static str) -> Self {
        let bytes = host.as_bytes();
        assert!(!bytes.is_empty(), "an origin needs a host");
        let mut i = 0;
        while i < bytes.len() {
            assert!(
                matches!(bytes[i], b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.'),
                "an origin is a lower-case host name"
            );
            i += 1;
        }
        Self {
            scheme: Scheme::Https,
            authority: host,
        }
    }

    #[cfg(test)]
    pub(crate) fn loopback(port: u16) -> Self {
        Self {
            scheme: Scheme::Http,
            authority: Box::leak(format!("127.0.0.1:{port}").into_boxed_str()),
        }
    }

    /// HTTPS to a listener on this machine, for a handshake that stalls.
    #[cfg(test)]
    pub(crate) fn tls_loopback(port: u16) -> Self {
        Self {
            scheme: Scheme::Https,
            ..Self::loopback(port)
        }
    }
}

/// The path of a request, with its query if it has one, fixed in the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route(&'static str);

impl Route {
    /// `path` starts with `/` and holds only characters that a path or a
    /// query may hold unescaped. In a `const` a wrong route fails the build.
    pub const fn new(path: &'static str) -> Self {
        let bytes = path.as_bytes();
        assert!(
            !bytes.is_empty() && bytes[0] == b'/',
            "a route starts with /"
        );
        let mut i = 0;
        while i < bytes.len() {
            assert!(
                matches!(
                    bytes[i],
                    b'a'..=b'z'
                        | b'A'..=b'Z'
                        | b'0'..=b'9'
                        | b'-'
                        | b'.'
                        | b'_'
                        | b'~'
                        | b'!'
                        | b'$'
                        | b'&'
                        | b'\''
                        | b'('
                        | b')'
                        | b'*'
                        | b'+'
                        | b','
                        | b';'
                        | b'='
                        | b':'
                        | b'@'
                        | b'/'
                        | b'?'
                ),
                "a route holds only path and query characters"
            );
            i += 1;
        }
        Self(path)
    }
}

/// The address of `route` at `origin`, built from its scheme, authority and
/// path, so that no route can change where the request goes.
fn address(origin: Origin, route: Route) -> Result<http::Uri, HttpError> {
    let scheme = match origin.scheme {
        Scheme::Https => http::uri::Scheme::HTTPS,
        #[cfg(test)]
        Scheme::Http => http::uri::Scheme::HTTP,
    };
    http::Uri::builder()
        .scheme(scheme)
        .authority(origin.authority)
        .path_and_query(route.0)
        .build()
        .map_err(|_| HttpError::Protocol)
}

/// A bearer token for one request. It has no `Debug`, `Display`,
/// `Serialize` or `Clone`, and its buffer is zeroed when it is dropped.
pub struct Bearer(Vec<u8>);

impl Bearer {
    /// A copy of `token`. `None` unless it is visible ASCII, which every
    /// OAuth access token is and which keeps it from changing the header.
    pub fn copy_from(token: &str) -> Option<Self> {
        let token = token.as_bytes();
        (!token.is_empty() && token.iter().all(|byte| byte.is_ascii_graphic())).then(|| {
            #[cfg(test)]
            tests::copied();
            Self(token.to_vec())
        })
    }

    /// Another bearer of the same token, for a second request.
    pub fn copy(&self) -> Self {
        #[cfg(test)]
        tests::copied();
        Self(self.0.clone())
    }

    /// The token's keyed [`crate::claude_sign_in::Fingerprint`].
    pub(crate) fn fingerprint(&self) -> crate::claude_sign_in::Fingerprint {
        crate::claude_sign_in::fingerprint(&self.0)
    }

    #[cfg(test)]
    pub(crate) fn is(&self, token: &str) -> bool {
        self.0 == token.as_bytes()
    }

    /// The `Authorization` value. The HTTP library keeps its own copy of
    /// it, which is freed, not zeroed, when the request's worker ends.
    fn header(&self) -> Option<HeaderValue> {
        let mut value = Vec::with_capacity("Bearer ".len() + self.0.len());
        value.extend_from_slice(b"Bearer ");
        value.extend_from_slice(&self.0);
        let header = HeaderValue::from_bytes(&value).ok().map(|mut header| {
            header.set_sensitive(true);
            header
        });
        value.zeroize();
        header
    }
}

impl Drop for Bearer {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

pub struct Request {
    pub origin: Origin,
    pub route: Route,
    pub user_agent: &'static str,
    /// Further headers the route needs, fixed in the code.
    pub headers: &'static [(&'static str, &'static str)],
    /// Put into its header only just before the request is made.
    pub bearer: Bearer,
    pub method: Method,
    /// The headers of a 2xx answer that the caller reads, in lower case,
    /// fixed in the code. Never one that can carry a token.
    pub keep: &'static [&'static str],
}

/// A 2xx answer: its body, and the headers its request asked to keep. Its
/// `Debug` shows how long the body is and the names of the kept headers,
/// never what they hold.
pub struct Response {
    pub(crate) body: Secret,
    /// Zeroed when the answer goes: a kept value can be an ID.
    kept: Vec<(&'static str, Zeroizing<String>)>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("body", &self.body.bytes().len())
            .field(
                "kept",
                &self.kept.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Response {
    /// The value of the kept header `name`. A header the answer gave more
    /// than once, or with a value longer than [`KEPT_MAX`] or other than
    /// visible ASCII, was not kept.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.kept
            .iter()
            .find(|(kept, _)| *kept == name)
            .map(|(_, value)| value.as_str())
    }

    /// The wait the kept [`RETRY_AFTER`] asks for, read as for an error
    /// status.
    pub fn retry_after(&self) -> Option<Duration> {
        self.header(RETRY_AFTER).and_then(seconds)
    }
}

#[cfg(test)]
impl Response {
    /// A 2xx answer with `body` that kept the headers `kept`.
    pub(crate) fn with_kept(body: Vec<u8>, kept: &[(&'static str, &str)]) -> Self {
        Self {
            body: Secret::copy_of(&body),
            kept: kept
                .iter()
                .map(|(name, value)| (*name, Zeroizing::new((*value).to_owned())))
                .collect(),
        }
    }
}

#[cfg(test)]
impl From<Vec<u8>> for Response {
    fn from(body: Vec<u8>) -> Self {
        Self::with_kept(body, &[])
    }
}

/// The longest value of a kept header.
pub const KEPT_MAX: usize = 128;

/// The longest wait a `Retry-After` is read as.
pub const RETRY_AFTER_MAX: Duration = Duration::from_secs(60 * 60);

/// The name of the header that says how long to wait, for [`Request::keep`].
pub const RETRY_AFTER: &str = "retry-after";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    /// With this JSON body.
    Post(&'static [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// To resolve the host and open the connection.
    pub connect: Duration,
    /// To wait for the answer's head, and again for its body.
    pub read: Duration,
    /// The whole call, from its start until its body is read.
    pub total: Duration,
    /// The largest body read. A larger one is an error.
    pub body_max: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(5),
            read: Duration::from_secs(10),
            total: Duration::from_secs(15),
            body_max: 256 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// The origin is not on the client's list. Nothing was sent.
    OriginNotAllowed,
    /// One of the caller's cancel flags was set.
    Cancelled,
    /// The answer did not come in time, once the connection was up.
    TimedOut,
    /// The connection broke once it was up, or the request's worker could
    /// not be started.
    Connection,
    /// No secured connection to the origin came about: the host did not
    /// resolve, the connection was refused, failed or timed out, or the TLS
    /// handshake failed. Nothing of the request reached the origin.
    Unreachable,
    /// The answer was a redirect, which is never followed.
    Redirected,
    /// The answer had this status, outside 2xx and 3xx. Its body is not read.
    Status {
        status: u16,
        /// What its `Retry-After` asked, when that is a positive number of
        /// seconds, at most [`RETRY_AFTER_MAX`]. A date reads as none.
        retry_after: Option<Duration>,
    },
    /// The body was larger than the client's bound.
    TooLarge,
    /// The answer's head came, but its body broke off, did not come in
    /// time or could not be read.
    Unfinished,
    /// The answer was not valid HTTP, or the request could not be made.
    Protocol,
}

impl HttpError {
    /// Whether the origin answered: a status, or at least the head of an
    /// answer, came.
    pub fn answered(self) -> bool {
        matches!(
            self,
            Self::Status { .. } | Self::Redirected | Self::TooLarge | Self::Unfinished
        )
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OriginNotAllowed => f.write_str("the address is not one this client may call"),
            Self::Cancelled => f.write_str("the request was cancelled"),
            Self::TimedOut => f.write_str("the request timed out"),
            Self::Connection => f.write_str("the connection failed"),
            Self::Unreachable => f.write_str("the address could not be reached"),
            Self::Redirected => f.write_str("the answer was a redirect, which is not followed"),
            Self::Status { status, .. } => write!(f, "the answer had status {status}"),
            Self::TooLarge => f.write_str("the answer was larger than its bound"),
            Self::Unfinished => f.write_str("the answer broke off"),
            Self::Protocol => f.write_str("the answer was not valid HTTP"),
        }
    }
}

impl std::error::Error for HttpError {}

#[cfg(test)]
impl HttpError {
    /// An answer with `status` and no `Retry-After`.
    pub(crate) fn status(status: u16) -> Self {
        Self::Status {
            status,
            retry_after: None,
        }
    }
}

/// What carries a request to its origin, behind the client's rules.
pub trait Transport: Send + Sync {
    /// The 2xx answer.
    fn send(&self, request: Request, cancel: Cancel<'_>) -> Result<Response, HttpError>;
}

pub struct Client {
    origins: &'static [Origin],
    body_max: usize,
    transport: Box<dyn Transport>,
}

impl Client {
    /// A client that calls only `origins`, over HTTPS.
    pub fn new(origins: &'static [Origin], limits: Limits) -> Self {
        Self::with_transport(origins, limits, Box::new(Ureq::new(limits)))
    }

    pub(crate) fn with_transport(
        origins: &'static [Origin],
        limits: Limits,
        transport: Box<dyn Transport>,
    ) -> Self {
        Self {
            origins,
            body_max: limits.body_max,
            transport,
        }
    }

    /// The 2xx answer to `request`.
    pub fn send(&self, request: Request, cancel: Cancel<'_>) -> Result<Response, HttpError> {
        if !self.origins.contains(&request.origin) {
            return Err(HttpError::OriginNotAllowed);
        }
        if cancelled(cancel) {
            return Err(HttpError::Cancelled);
        }
        let response = self.transport.send(request, cancel)?;
        if response.body.bytes().len() > self.body_max {
            return Err(HttpError::TooLarge);
        }
        Ok(response)
    }
}

/// The real transport. Each call runs on a thread of its own, so that the
/// caller can return as soon as it is cancelled, through an agent of its own,
/// which the caller shuts down when it returns before the answer. That closes
/// the call's connection and refuses a new one, so a resolve or connect still
/// running then ends in an error without writing anything. The caller's
/// flags also sit on the connection itself ([`Guard`]), for the time before
/// the caller sees one and shuts down: once one is set, the connection is not
/// used for the request and no write to it begins.
struct Ureq {
    config: ureq::config::Config,
    limits: Limits,
    #[cfg(test)]
    pause: Option<(tests::Stage, Arc<dyn Fn() + Send + Sync>)>,
    /// Set when a call's worker ends.
    #[cfg(test)]
    ended: Option<Arc<std::sync::Mutex<Option<Instant>>>>,
}

impl Ureq {
    fn new(limits: Limits) -> Self {
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            // A proxy from the environment would change where the request
            // goes. The origins are fixed in the code.
            .proxy(None)
            .user_agent(ureq::config::AutoHeaderValue::None)
            .max_idle_connections(0)
            .max_idle_connections_per_host(0)
            .timeout_global(Some(limits.total))
            .timeout_resolve(Some(limits.connect))
            .timeout_connect(Some(limits.connect))
            .timeout_send_request(Some(limits.read))
            .timeout_send_body(Some(limits.read))
            .timeout_recv_response(Some(limits.read))
            .timeout_recv_body(Some(limits.read))
            .build();
        Self {
            config,
            limits,
            #[cfg(test)]
            pause: None,
            #[cfg(test)]
            ended: None,
        }
    }

    /// An agent whose connections carry `cancel`, and that moves `phase` on
    /// once a connection is up, after TLS.
    fn agent(&self, cancel: &Arc<[Arc<AtomicBool>]>, phase: &Arc<Phase>) -> ureq::Agent {
        #[cfg(not(test))]
        let connector = DefaultConnector::new();
        #[cfg(test)]
        let connector =
            ().chain(self.pause(tests::Stage::Connect))
                .chain(DefaultConnector::new())
                .chain(self.pause(tests::Stage::Write));
        ureq::Agent::with_parts(
            self.config.clone(),
            connector.chain(Guard {
                cancel: Arc::clone(cancel),
                phase: Arc::clone(phase),
            }),
            DefaultResolver::default(),
        )
    }
}

impl Transport for Ureq {
    fn send(&self, request: Request, cancel: Cancel<'_>) -> Result<Response, HttpError> {
        let deadline = Instant::now() + self.limits.total;
        let uri = address(request.origin, request.route)?;
        let flags: Arc<[Arc<AtomicBool>]> = cancel.into();
        let phase = Arc::new(Phase::default());
        let agent = self.agent(&flags, &phase);
        let worker = agent.clone();
        let up = Arc::clone(&phase);
        let body_max = self.limits.body_max;
        let (sender, receiver) = mpsc::sync_channel(1);
        #[cfg(test)]
        let ended = self.ended.clone().map(tests::Ended);
        let spawned = spawn(move || {
            #[cfg(test)]
            let _ended = ended;
            sender.send(run(&worker, uri, request, &flags, &up, body_max, deadline))
        });
        let result = if spawned.is_err() {
            Err(HttpError::Connection)
        } else {
            loop {
                if cancelled(cancel) {
                    break Err(HttpError::Cancelled);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break Err(phase.late());
                }
                match receiver.recv_timeout(left.min(CANCEL_POLL)) {
                    // A connection the guard refused fails like a broken one.
                    Ok(Err(_)) if cancelled(cancel) => break Err(HttpError::Cancelled),
                    Ok(result) => break result,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err(HttpError::Protocol),
                }
            }
        };
        agent.shutdown();
        result
    }
}

/// Puts the caller's cancel flags on the connection, after TLS: once one is
/// set, the connection is not used for the request and no write to it
/// begins. A write that passed the check before the flag was set may finish.
/// It is handed the connection only once TLS is done, so it is what tells an
/// origin that could not be reached from one that failed to answer.
#[derive(Debug)]
struct Guard {
    cancel: Arc<[Arc<AtomicBool>]>,
    phase: Arc<Phase>,
}

impl Connector<Box<dyn Wire>> for Guard {
    type Out = Guarded;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<Box<dyn Wire>>,
    ) -> Result<Option<Guarded>, ureq::Error> {
        if cancelled(&self.cancel) {
            return Err(stopped());
        }
        Ok(chained.map(|inner| {
            self.phase.reach(Phase::CONNECTED);
            Guarded {
                inner,
                cancel: Arc::clone(&self.cancel),
            }
        }))
    }
}

#[derive(Debug)]
struct Guarded {
    inner: Box<dyn Wire>,
    cancel: Arc<[Arc<AtomicBool>]>,
}

impl Wire for Guarded {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if cancelled(&self.cancel) {
            return Err(stopped());
        }
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

fn stopped() -> ureq::Error {
    ureq::Error::Io(std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "cancelled",
    ))
}

#[cfg(test)]
impl Ureq {
    fn pause(&self, stage: tests::Stage) -> tests::Pause {
        tests::Pause(
            self.pause
                .as_ref()
                .filter(|(at, _)| *at == stage)
                .map(|(_, hook)| Arc::clone(hook)),
        )
    }
}

fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("ttam-https".into())
        .spawn(work)
        .map(drop)
}

/// The request, on its worker. Each phase runs only for the time left until
/// `deadline`, the call's own, so that the worker ends by it even when the
/// call has returned before.
fn run(
    agent: &ureq::Agent,
    uri: http::Uri,
    request: Request,
    cancel: Cancel<'_>,
    phase: &Phase,
    body_max: usize,
    deadline: Instant,
) -> Result<Response, HttpError> {
    if cancelled(cancel) {
        return Err(HttpError::Cancelled);
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(HttpError::TimedOut);
    }
    let Request {
        origin: _,
        route: _,
        user_agent,
        headers,
        bearer,
        method,
        keep,
    } = request;
    let authorization = bearer.header().ok_or(HttpError::Protocol)?;
    drop(bearer);
    let mut builder = http::Request::builder()
        .uri(uri)
        .header(http::header::USER_AGENT, user_agent);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let builder = builder.header(http::header::AUTHORIZATION, authorization);
    fn send<B: ureq::AsSendBody>(
        agent: &ureq::Agent,
        request: Result<http::Request<B>, http::Error>,
        left: Duration,
        phase: &Phase,
    ) -> Result<http::Response<ureq::Body>, HttpError> {
        let request = request.map_err(|_| HttpError::Protocol)?;
        let request = agent
            .configure_request(request)
            .timeout_global(Some(left))
            .build();
        agent.run(request).map_err(|failed| phase.error(failed))
    }
    let response = match method {
        Method::Get => send(
            agent,
            builder.method(http::Method::GET).body(()),
            left,
            phase,
        ),
        Method::Post(body) => send(
            agent,
            builder
                .method(http::Method::POST)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(body),
            left,
            phase,
        ),
    }?;
    phase.reach(Phase::HEAD);
    let status = response.status().as_u16();
    match status {
        200..=299 => {}
        300..=399 => return Err(HttpError::Redirected),
        _ => {
            return Err(HttpError::Status {
                status,
                retry_after: retry_after(response.headers()),
            });
        }
    }
    let kept = kept(response.headers(), keep);
    match Secret::read(&mut response.into_body().into_reader(), body_max) {
        Ok(Some(body)) => Ok(Response { body, kept }),
        Ok(None) => Err(HttpError::TooLarge),
        Err(failed) => Err(phase.error(failed.into())),
    }
}

/// The wait of a `Retry-After` the answer gave once.
fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let mut values = headers.get_all(http::header::RETRY_AFTER).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then(|| seconds(value)).flatten()
}

/// The wait a `Retry-After` value asks in its form of a number of seconds,
/// when that is positive, at most [`RETRY_AFTER_MAX`]. An HTTP date reads as
/// none: it would need a clock shared with the server.
fn seconds(value: &str) -> Option<Duration> {
    let value = value.trim_ascii();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = value.parse::<u64>().unwrap_or(u64::MAX);
    (seconds > 0).then(|| Duration::from_secs(seconds).min(RETRY_AFTER_MAX))
}

/// The headers of `keep` that the answer gave once, each with a value of
/// visible ASCII of at most [`KEPT_MAX`] bytes.
fn kept(
    headers: &http::HeaderMap,
    keep: &[&'static str],
) -> Vec<(&'static str, Zeroizing<String>)> {
    keep.iter()
        .filter_map(|name| {
            let mut values = headers.get_all(*name).iter();
            let value = values.next()?.as_bytes();
            (values.next().is_none()
                && !value.is_empty()
                && value.len() <= KEPT_MAX
                && value.iter().all(u8::is_ascii_graphic))
            .then(|| {
                (
                    *name,
                    Zeroizing::new(String::from_utf8_lossy(value).into_owned()),
                )
            })
        })
        .collect()
}

/// How far a request came, which tells an origin that could not be reached
/// from one that did not answer in time, and that from an answer whose body
/// did not come whole.
#[derive(Debug, Default)]
struct Phase(AtomicU8);

impl Phase {
    /// A secured connection to the origin is up.
    const CONNECTED: u8 = 1;
    /// The head of the answer came.
    const HEAD: u8 = 2;

    fn reach(&self, phase: u8) {
        self.0.fetch_max(phase, Ordering::Relaxed);
    }

    fn get(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }

    /// The error of a call whose deadline came.
    fn late(&self) -> HttpError {
        match self.get() {
            0 => HttpError::Unreachable,
            Self::CONNECTED => HttpError::TimedOut,
            _ => HttpError::Unfinished,
        }
    }

    /// The fixed error for a library error met now.
    fn error(&self, failed: ureq::Error) -> HttpError {
        match self.get() {
            Self::HEAD.. => match failed {
                ureq::Error::BodyExceedsLimit(_) => HttpError::TooLarge,
                _ => HttpError::Unfinished,
            },
            phase => error(failed, phase == Self::CONNECTED),
        }
    }
}

/// The fixed error for a library error, whose own text can hold the URL,
/// met before or after the connection was up (`connected`).
fn error(error: ureq::Error, connected: bool) -> HttpError {
    match error {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Io(_)
        | ureq::Error::Timeout(_)
        | ureq::Error::Tls(_)
        | ureq::Error::Rustls(_)
        | ureq::Error::Pem(_)
            if !connected =>
        {
            HttpError::Unreachable
        }
        ureq::Error::Timeout(_) | ureq::Error::BodyStalled => HttpError::TimedOut,
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => HttpError::TimedOut,
        ureq::Error::Io(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Tls(_)
        | ureq::Error::Rustls(_)
        | ureq::Error::Pem(_) => HttpError::Connection,
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => HttpError::Redirected,
        ureq::Error::StatusCode(status) => HttpError::Status {
            status,
            retry_after: None,
        },
        ureq::Error::BodyExceedsLimit(_) | ureq::Error::LargeResponseHeader(..) => {
            HttpError::TooLarge
        }
        _ => HttpError::Protocol,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    const TOKEN: &str = "synthetic-token-7f3a9c";

    std::thread_local! {
        static COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn copied() {
        COPIES.with(|copies| copies.set(copies.get() + 1));
    }

    /// How many tokens this thread copied into a [`Bearer`].
    pub(crate) fn copies() -> usize {
        COPIES.with(std::cell::Cell::get)
    }
    const PATH: &str = "/v1/usage?format=synthetic";
    const ROUTE: Route = Route::new(PATH);
    const AGENT: &str = "ttam-test/0";

    fn limits() -> Limits {
        Limits {
            connect: Duration::from_secs(2),
            read: Duration::from_secs(2),
            total: Duration::from_secs(3),
            body_max: 1024,
        }
    }

    type Served = (Origin, std::thread::JoinHandle<String>, mpsc::Receiver<()>);

    /// One connection that answers with `answer` after `delay`, or as soon
    /// as the client hangs up, the request head it read, and word as soon as
    /// it has read it. Without a connection within five seconds it ends with
    /// an empty head, so that a test whose client gave up first never waits
    /// on it.
    fn serve(answer: Vec<u8>, delay: Duration) -> Served {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (requested, has_request) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let Some(mut stream) = accept(&listener, Duration::from_secs(5)) else {
                return String::new();
            };
            let head = read_head(&mut stream);
            let _ = requested.send(());
            drain(&mut stream, delay);
            let _ = stream.write_all(&answer);
            let _ = stream.flush();
            // Closing a socket with unread input resets the connection, which
            // can drop the answer before the client reads it.
            let _ = stream.shutdown(std::net::Shutdown::Write);
            drain(&mut stream, Duration::from_secs(5));
            head
        });
        (Origin::loopback(port), server, has_request)
    }

    /// Reads what the peer sends until it hangs up or `wait` has passed.
    fn drain(stream: &mut TcpStream, wait: Duration) {
        let until = Instant::now() + wait;
        let mut buffer = [0u8; 1024];
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
                return;
            }
            if matches!(stream.read(&mut buffer), Ok(0) | Err(_)) {
                return;
            }
        }
    }

    /// The first connection to `listener` within `wait`.
    fn accept(listener: &TcpListener, wait: Duration) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let began = Instant::now();
        while began.elapsed() < wait {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return Some(stream);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        None
    }

    fn read_head(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    fn answer(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
        let mut answer = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        answer.extend_from_slice(body);
        answer
    }

    fn client(origin: Origin, limits: Limits) -> Client {
        Client::new(Box::leak(Box::new([origin])), limits)
    }

    /// Where a test holds a request: before its connection is opened, or
    /// once it is open and before anything is written to it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Stage {
        Connect,
        Write,
    }

    /// Runs the test's hook at its stage of a request.
    pub(super) struct Pause(pub(super) Option<Arc<dyn Fn() + Send + Sync>>);

    impl fmt::Debug for Pause {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("Pause")
        }
    }

    impl<In: Wire> Connector<In> for Pause {
        type Out = In;

        fn connect(
            &self,
            _: &ConnectionDetails,
            chained: Option<In>,
        ) -> Result<Option<In>, ureq::Error> {
            if let Some(hook) = &self.0 {
                hook();
            }
            Ok(chained)
        }
    }

    fn post(origin: Origin) -> Request {
        Request {
            origin,
            route: ROUTE,
            user_agent: AGENT,
            headers: &[("x-synthetic-version", "1")],
            bearer: Bearer::copy_from(TOKEN).unwrap(),
            method: Method::Post(b"{}"),
            keep: &[],
        }
    }

    /// Flags that are never set.
    fn running() -> [Arc<AtomicBool>; 1] {
        [Arc::new(AtomicBool::new(false))]
    }

    #[test]
    fn a_request_carries_its_route_agent_headers_token_and_body_and_returns_the_body() {
        let (origin, server, _) = serve(answer("200 OK", "", b"{\"ok\":1}"), Duration::ZERO);
        let body = client(origin, limits())
            .send(post(origin), &running())
            .unwrap()
            .body;
        assert_eq!(body.bytes(), b"{\"ok\":1}");
        let head = server.join().unwrap().to_ascii_lowercase();
        assert!(head.starts_with(&format!("post {PATH} http/1.1\r\n")));
        assert!(head.contains(&format!("user-agent: {AGENT}\r\n")));
        assert!(head.contains(&format!("authorization: bearer {TOKEN}\r\n")));
        assert!(head.contains("content-type: application/json\r\n"));
        assert!(head.contains("x-synthetic-version: 1\r\n"));
    }

    #[test]
    fn a_get_carries_no_body_and_no_content_type() {
        let (origin, server, _) = serve(answer("200 OK", "", b"{\"ok\":2}"), Duration::ZERO);
        let request = Request {
            method: Method::Get,
            ..post(origin)
        };
        let body = client(origin, limits())
            .send(request, &running())
            .unwrap()
            .body;
        assert_eq!(body.bytes(), b"{\"ok\":2}");
        let head = server.join().unwrap().to_ascii_lowercase();
        assert!(
            head.starts_with(&format!("get {PATH} http/1.1\r\n")),
            "{head}"
        );
        assert!(head.contains(&format!("authorization: bearer {TOKEN}\r\n")));
        assert!(!head.contains("content-type") && !head.contains("content-length: 2"));
    }

    #[test]
    fn a_body_larger_than_the_bound_is_an_error() {
        let (origin, server, _) = serve(answer("200 OK", "", &[b'x'; 1025]), Duration::ZERO);
        let result = client(origin, limits()).send(post(origin), &running());
        assert_eq!(result.err(), Some(HttpError::TooLarge));
        server.join().unwrap();
    }

    #[test]
    fn a_body_at_the_bound_is_read() {
        let (origin, server, _) = serve(answer("200 OK", "", &[b'x'; 1024]), Duration::ZERO);
        let body = client(origin, limits())
            .send(post(origin), &running())
            .unwrap()
            .body;
        assert_eq!(body.bytes().len(), 1024);
        server.join().unwrap();
    }

    /// An answer whose head came and whose body broke off is an answer,
    /// not an origin that could not be reached.
    #[test]
    fn a_body_that_breaks_off_after_the_head_is_an_unfinished_answer() {
        let mut broken = answer("200 OK", "", &[b'x'; 100]);
        broken.truncate(broken.len() - 98);
        let (origin, server, _) = serve(broken, Duration::ZERO);
        let result = client(origin, limits()).send(post(origin), &running());
        assert_eq!(result.err(), Some(HttpError::Unfinished));
        assert!(HttpError::Unfinished.answered());
        server.join().unwrap();
    }

    #[test]
    fn a_redirect_is_not_followed() {
        // The redirect points back at the same listener, which takes one
        // connection only: following it would hang until the deadline.
        let (origin, server, _) = serve(
            answer("302 Found", "Location: /elsewhere\r\n", b""),
            Duration::ZERO,
        );
        let result = client(origin, limits()).send(post(origin), &running());
        assert_eq!(result.err(), Some(HttpError::Redirected));
        server.join().unwrap();
    }

    #[test]
    fn an_error_status_is_its_own_error_without_the_body() {
        let (origin, server, _) = serve(
            answer("403 Forbidden", "", TOKEN.as_bytes()),
            Duration::ZERO,
        );
        let result = client(origin, limits()).send(post(origin), &running());
        assert_eq!(
            result.err(),
            Some(HttpError::Status {
                status: 403,
                retry_after: None
            })
        );
        server.join().unwrap();
    }

    /// The wait an error status asks for, read from its `Retry-After`, and
    /// the same wait read from a 2xx answer that kept it.
    #[test]
    fn an_error_status_carries_the_positive_wait_its_retry_after_asks_at_most_an_hour() {
        let hour = Some(RETRY_AFTER_MAX);
        for (status, retry_after, wait) in [
            ("429 Too Many Requests", "Retry-After: 30\r\n", Some(30)),
            ("503 Service Unavailable", "Retry-After: 30\r\n", Some(30)),
            ("503 Service Unavailable", "", None),
            ("429 Too Many Requests", "Retry-After: 0\r\n", None),
            ("429 Too Many Requests", "", None),
            ("429 Too Many Requests", "Retry-After:  120 \r\n", Some(120)),
            ("429 Too Many Requests", "Retry-After: 3601\r\n", Some(3600)),
            (
                "429 Too Many Requests",
                "Retry-After: 99999999999999999999999\r\n",
                Some(3600),
            ),
            (
                "429 Too Many Requests",
                "Retry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\n",
                None,
            ),
            ("429 Too Many Requests", "Retry-After: -5\r\n", None),
            ("429 Too Many Requests", "Retry-After: 1.5\r\n", None),
            (
                "429 Too Many Requests",
                "Retry-After: 30\r\nRetry-After: 60\r\n",
                None,
            ),
        ] {
            let (origin, server, _) = serve(answer(status, retry_after, b"{}"), Duration::ZERO);
            let result = client(origin, limits()).send(post(origin), &running());
            let code = status[..3].parse().unwrap();
            let wait = wait.map(Duration::from_secs);
            assert!(wait <= hour);
            assert_eq!(
                result.err(),
                Some(HttpError::Status {
                    status: code,
                    retry_after: wait
                }),
                "{status} {retry_after:?}"
            );
            server.join().unwrap();
            let (origin, server, _) = serve(answer("200 OK", retry_after, b"{}"), Duration::ZERO);
            let request = Request {
                keep: &[RETRY_AFTER],
                ..post(origin)
            };
            let response = client(origin, limits()).send(request, &running()).unwrap();
            assert_eq!(response.retry_after(), wait, "200 {retry_after:?}");
            server.join().unwrap();
        }
    }

    /// A 2xx answer hands on only the headers its request names, each given
    /// once with a short value of visible ASCII.
    #[test]
    fn a_kept_header_is_handed_on_only_when_named_short_and_plain() {
        let long = "x".repeat(KEPT_MAX + 1);
        let exact = "y".repeat(KEPT_MAX);
        let headers = format!(
            "x-kept: org-0001\r\nx-long: {long}\r\nx-exact: {exact}\r\nx-twice: a\r\nx-twice: b\r\nx-spaced: a b\r\nx-unnamed: 1\r\n"
        );
        let (origin, server, _) = serve(answer("200 OK", &headers, b"{}"), Duration::ZERO);
        let request = Request {
            keep: &[
                "x-kept", "x-long", "x-exact", "x-twice", "x-spaced", "x-absent",
            ],
            ..post(origin)
        };
        let response = client(origin, limits()).send(request, &running()).unwrap();
        server.join().unwrap();
        assert_eq!(response.header("x-kept"), Some("org-0001"));
        // What is shown of it holds neither a value nor the body.
        let shown = format!("{response:?}");
        assert!(
            shown.contains("x-kept") && !shown.contains("org-0001") && !shown.contains("{}"),
            "{shown}"
        );
        assert_eq!(response.header("x-exact"), Some(exact.as_str()));
        for dropped in [
            "x-long",
            "x-twice",
            "x-spaced",
            "x-absent",
            "x-unnamed",
            "content-length",
        ] {
            assert_eq!(response.header(dropped), None, "{dropped}");
        }
        // A request that names none keeps none.
        let (origin, server, _) = serve(answer("200 OK", &headers, b"{}"), Duration::ZERO);
        let response = client(origin, limits())
            .send(post(origin), &running())
            .unwrap();
        server.join().unwrap();
        assert_eq!(
            (response.body.bytes(), format!("{response:?}")),
            (&b"{}"[..], "Response { body: 2, kept: [] }".to_owned())
        );
    }

    #[test]
    fn a_slow_answer_times_out_by_the_deadline() {
        let slow = Duration::from_secs(60);
        let (origin, server, _) = serve(answer("200 OK", "", b"{}"), slow);
        let tight = Limits {
            read: Duration::from_millis(300),
            total: Duration::from_millis(500),
            ..limits()
        };
        let started = Instant::now();
        let result = client(origin, tight).send(post(origin), &running());
        assert_eq!(result.err(), Some(HttpError::TimedOut));
        // The answer comes only once the client has hung up.
        assert!(started.elapsed() < slow);
        server.join().unwrap();
    }

    #[test]
    fn a_cancelled_call_returns_promptly() {
        let (origin, server, has_request) =
            serve(answer("200 OK", "", b"{}"), Duration::from_secs(2));
        let cancel = Arc::new(AtomicBool::new(false));
        // Set once the server has the request, so that what is timed is the
        // call's answer to the cancel, not the connection before it.
        let setter = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let had = has_request.recv_timeout(Duration::from_secs(5)).is_ok();
                cancel.store(true, Ordering::Relaxed);
                (had, Instant::now())
            })
        };
        let result = client(origin, limits()).send(post(origin), std::slice::from_ref(&cancel));
        let returned = Instant::now();
        let (had, cancelled_at) = setter.join().unwrap();
        assert!(had, "the server never had the request");
        assert_eq!(result.err(), Some(HttpError::Cancelled));
        let after = returned.saturating_duration_since(cancelled_at);
        assert!(after < Duration::from_millis(500), "{after:?}");
        server.join().unwrap();
    }

    /// A listener that takes one connection and holds it, keeping every byte
    /// it receives for `hold`.
    fn hold(hold: Duration) -> (Origin, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let began = Instant::now();
            let mut received = Vec::new();
            let mut stream: Option<TcpStream> = None;
            while began.elapsed() < hold {
                match &mut stream {
                    None => match listener.accept() {
                        Ok((accepted, _)) => {
                            accepted.set_nonblocking(false).unwrap();
                            accepted
                                .set_read_timeout(Some(Duration::from_millis(50)))
                                .unwrap();
                            stream = Some(accepted);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    },
                    Some(accepted) => {
                        let mut buffer = [0u8; 1024];
                        match accepted.read(&mut buffer) {
                            Ok(0) => stream = None,
                            Ok(read) => received.extend_from_slice(&buffer[..read]),
                            Err(_) => {}
                        }
                    }
                }
            }
            received
        });
        (Origin::loopback(port), server)
    }

    #[test]
    fn nothing_of_a_cancelled_request_is_sent_after_the_cancel() {
        let limits = Limits {
            connect: Duration::from_secs(1),
            read: Duration::from_secs(1),
            total: Duration::from_millis(1500),
            body_max: 1024,
        };
        // Held before the connection is opened, and once it is open before
        // anything is written: the worker goes on only after the call has
        // returned, as a slow resolve or connect would. A flag cleared after
        // the return lets nothing through either.
        let held = |stage: Stage, clear: bool| {
            let (origin, server) = hold(limits.total + Duration::from_secs(1));
            let (reached, at_stage) = mpsc::channel::<()>();
            let (resume, go) = mpsc::channel::<()>();
            let (reached, go) = (std::sync::Mutex::new(reached), std::sync::Mutex::new(go));
            let (client, ended) = paused(origin, limits, stage, move || {
                let _ = reached.lock().unwrap().send(());
                let _ = go.lock().unwrap().recv_timeout(Duration::from_secs(5));
            });
            let cancel = running();
            let flag = Arc::clone(&cancel[0]);
            let canceller = std::thread::spawn(move || {
                let reached = at_stage.recv_timeout(Duration::from_secs(5)).is_ok();
                flag.store(true, Ordering::Relaxed);
                (reached, Instant::now())
            });
            let began = Instant::now();
            let result = client.send(post(origin), &cancel);
            let returned = Instant::now();
            if clear {
                cancel[0].store(false, Ordering::Relaxed);
            }
            resume.send(()).unwrap();
            let (reached, cancelled_at) = canceller.join().unwrap();
            assert!(reached, "{stage:?}: the request did not reach its stage");
            // The worker is held, so only the caller's own loop can end the
            // call: soon after the cancel, the cancel did.
            assert_eq!(result.err(), Some(HttpError::Cancelled), "{stage:?}");
            let after = returned.saturating_duration_since(cancelled_at);
            assert!(after < Duration::from_millis(500), "{stage:?}: {after:?}");
            // The worker has ended by the call's deadline, while the server
            // still listens.
            let ended = ended_by(&ended, limits.total + Duration::from_secs(1))
                .unwrap_or_else(|| panic!("{stage:?}: the worker did not end"));
            assert!(ended.duration_since(began) <= limits.total, "{stage:?}");
            let received = String::from_utf8_lossy(&server.join().unwrap()).to_ascii_lowercase();
            assert!(!received.contains("authorization"), "{stage:?}: {received}");
            assert!(received.is_empty(), "{stage:?} {clear}: {received}");
        };
        // Each waits for its deadline, so they wait together.
        std::thread::scope(|scope| {
            scope.spawn(|| held(Stage::Connect, false));
            scope.spawn(|| held(Stage::Write, false));
            scope.spawn(|| held(Stage::Write, true));
        });
    }

    #[test]
    fn a_request_cancelled_while_its_connection_is_made_is_not_written() {
        let limits = Limits {
            connect: Duration::from_millis(500),
            read: Duration::from_millis(500),
            total: Duration::from_millis(800),
            body_max: 1024,
        };
        // The flag is set on the worker as the connection is opened, or just
        // after, and the worker goes straight on. The caller sees the flag
        // only at its next poll, so nothing is shut down yet: only the guard
        // on the connection stops the request.
        for stage in [Stage::Connect, Stage::Write] {
            let (origin, server) = hold(Duration::from_secs(1));
            let cancel = running();
            let flag = Arc::clone(&cancel[0]);
            let (client, _) = paused(origin, limits, stage, move || {
                flag.store(true, Ordering::Relaxed)
            });
            let result = client.send(post(origin), &cancel);
            assert_eq!(result.err(), Some(HttpError::Cancelled), "{stage:?}");
            let received = server.join().unwrap();
            assert!(
                received.is_empty(),
                "{stage:?}: {}",
                String::from_utf8_lossy(&received)
            );
        }
    }

    /// A client for `origin` whose requests run `hook` at `stage`, and when
    /// its worker ended.
    fn paused(
        origin: Origin,
        limits: Limits,
        stage: Stage,
        hook: impl Fn() + Send + Sync + 'static,
    ) -> (Client, Arc<std::sync::Mutex<Option<Instant>>>) {
        let mut ureq = Ureq::new(limits);
        ureq.pause = Some((stage, Arc::new(hook)));
        witnessed(origin, limits, ureq)
    }

    fn witnessed(
        origin: Origin,
        limits: Limits,
        mut ureq: Ureq,
    ) -> (Client, Arc<std::sync::Mutex<Option<Instant>>>) {
        let ended = Arc::new(std::sync::Mutex::new(None));
        ureq.ended = Some(Arc::clone(&ended));
        let client = Client::with_transport(Box::leak(Box::new([origin])), limits, Box::new(ureq));
        (client, ended)
    }

    /// Notes when a worker ends: it is dropped with the worker's closure,
    /// after the request it held.
    pub(super) struct Ended(pub(super) Arc<std::sync::Mutex<Option<Instant>>>);

    impl Drop for Ended {
        fn drop(&mut self) {
            *self.0.lock().unwrap() = Some(Instant::now());
        }
    }

    /// When the worker noted in `ended` ended, waiting at most `wait`.
    fn ended_by(ended: &std::sync::Mutex<Option<Instant>>, wait: Duration) -> Option<Instant> {
        let began = Instant::now();
        loop {
            if let Some(at) = *ended.lock().unwrap() {
                return Some(at);
            }
            if began.elapsed() > wait {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A listener that takes one connection, says so once it has read
    /// something from it, and never answers, so that a TLS handshake with it
    /// stalls. It lets go after `hold`.
    fn silent(hold: Duration) -> (Origin, std::thread::JoinHandle<()>, mpsc::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (heard, has_heard) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let began = Instant::now();
            let Some(mut stream) = accept(&listener, hold) else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            let mut buffer = [0u8; 4096];
            while began.elapsed() < hold {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => {
                        let _ = heard.send(());
                    }
                    Err(_) => {}
                }
            }
        });
        (Origin::tls_loopback(port), server, has_heard)
    }

    #[test]
    fn a_worker_ends_by_its_calls_deadline_where_a_phase_alone_would_wait_longer() {
        // The TLS handshake stalls, and its connect limit alone would let
        // the worker wait two seconds.
        let (origin, server, _) = silent(Duration::from_secs(5));
        let ureq = Ureq::new(limits());
        let flags: Arc<[Arc<AtomicBool>]> = running().into_iter().collect();
        let phase = Arc::new(Phase::default());
        let agent = ureq.agent(&flags, &phase);
        let deadline = Instant::now() + Duration::from_millis(300);
        let uri = address(origin, ROUTE).unwrap();
        let result = run(&agent, uri, post(origin), &flags, &phase, 1024, deadline);
        let late = Instant::now().saturating_duration_since(deadline);
        // No secured connection came about.
        assert_eq!(result.err(), Some(HttpError::Unreachable));
        assert!(
            late < Duration::from_millis(500),
            "{late:?} after the deadline"
        );
        drop(agent);
        server.join().unwrap();
    }

    #[test]
    fn a_worker_cancelled_in_its_tls_handshake_has_ended_within_the_limit() {
        let limits = limits();
        let (origin, server, heard) = silent(limits.total + Duration::from_secs(1));
        let (client, ended) = witnessed(origin, limits, Ureq::new(limits));
        let cancel = running();
        let flag = Arc::clone(&cancel[0]);
        // Set once the handshake has begun.
        let canceller = std::thread::spawn(move || {
            let heard = heard.recv_timeout(Duration::from_secs(5)).is_ok();
            flag.store(true, Ordering::Relaxed);
            heard
        });
        let began = Instant::now();
        let result = client.send(post(origin), &cancel);
        assert!(canceller.join().unwrap(), "the handshake did not begin");
        assert_eq!(result.err(), Some(HttpError::Cancelled));
        let ended = ended_by(&ended, limits.total + Duration::from_secs(1))
            .expect("the worker did not end");
        assert!(ended.duration_since(began) <= limits.total);
        server.join().unwrap();
    }

    struct Counting(Arc<AtomicUsize>);

    impl Transport for Counting {
        fn send(&self, _: Request, _: Cancel<'_>) -> Result<Response, HttpError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Response::from(Vec::new()))
        }
    }

    #[test]
    fn an_origin_off_the_list_is_refused_before_anything_is_sent() {
        const LISTED: Origin = Origin::https("usage.example.test");
        const OTHER: Origin = Origin::https("other.example.test");
        let sent = Arc::new(AtomicUsize::new(0));
        let client = Client::with_transport(&[LISTED], limits(), Box::new(Counting(sent.clone())));
        assert_eq!(
            client.send(post(OTHER), &running()).err(),
            Some(HttpError::OriginNotAllowed)
        );
        assert_eq!(sent.load(Ordering::Relaxed), 0);
        assert!(client.send(post(LISTED), &running()).is_ok());
        assert_eq!(sent.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn no_error_message_holds_a_secret_part() {
        let errors = [
            HttpError::OriginNotAllowed,
            HttpError::Cancelled,
            HttpError::TimedOut,
            HttpError::Connection,
            HttpError::Unreachable,
            HttpError::Redirected,
            HttpError::Status {
                status: 403,
                retry_after: Some(Duration::from_secs(30)),
            },
            HttpError::TooLarge,
            HttpError::Unfinished,
            HttpError::Protocol,
        ];
        for error in errors {
            for text in [error.to_string(), format!("{error:?}")] {
                for secret in [TOKEN, "Bearer", "format=synthetic", "127.0.0.1", "example"] {
                    assert!(!text.contains(secret), "{text}");
                }
            }
        }
    }

    #[test]
    fn no_route_can_change_where_a_request_goes() {
        const ORIGIN: Origin = Origin::https("usage.example.test");
        for path in [
            "/",
            "/v1internal:retrieveUserQuotaSummary",
            "/@other.example.test",
            "/:8443/x",
            "//other.example.test/x",
            "/x?to=@other.example.test:1",
        ] {
            let uri = address(ORIGIN, Route::new(path)).unwrap();
            assert_eq!(uri.scheme_str(), Some("https"), "{path}");
            assert_eq!(
                uri.authority().map(|a| a.as_str()),
                Some("usage.example.test"),
                "{path}"
            );
            assert_eq!(uri.path_and_query().map(|p| p.as_str()), Some(path));
        }
        // In a `const`, as every route is, each of these fails the build.
        for path in [
            "",
            ".other.example.test/x",
            "@other.example.test/x",
            ":8443/x",
            "/a b",
            "/a#b",
            "/a\\b",
            "/%2e",
        ] {
            assert!(
                std::panic::catch_unwind(|| Route::new(path)).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_token_that_could_change_the_header_is_refused() {
        assert!(Bearer::copy_from("").is_none());
        assert!(Bearer::copy_from("abc\r\nX-Other: 1").is_none());
        assert!(Bearer::copy_from("abc def").is_none());
        assert!(Bearer::copy_from("ya29.synthetic-Token_0").is_some());
    }

    /// An origin is unreachable when no secured connection to it came
    /// about: a refused connection, or a TLS handshake that fails. Every
    /// other answer, or none in time once the connection was up, is not.
    #[test]
    fn an_origin_without_a_secured_connection_is_unreachable() {
        let limits = limits();
        // Nothing listens on a port that was just let go of.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        for origin in [Origin::loopback(port), Origin::tls_loopback(port)] {
            assert_eq!(
                client(origin, limits).send(post(origin), &running()).err(),
                Some(HttpError::Unreachable),
                "{origin:?}"
            );
        }
        // A listener that answers a TLS handshake with plain HTTP.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = Origin::tls_loopback(listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            if let Some(mut stream) = accept(&listener, Duration::from_secs(5)) {
                let _ = stream.write_all(&answer("200 OK", "", b"{}"));
                drain(&mut stream, Duration::from_millis(500));
            }
        });
        assert_eq!(
            client(origin, limits).send(post(origin), &running()).err(),
            Some(HttpError::Unreachable)
        );
        server.join().unwrap();
    }

    /// Of a library error, those that leave no connection are unreachable
    /// only before the connection was up; after, they keep their kind.
    #[test]
    fn only_an_error_before_the_connection_was_up_is_unreachable() {
        use ureq::Timeout;
        let errors = || {
            [
                ureq::Error::HostNotFound,
                ureq::Error::ConnectionFailed,
                ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
                ureq::Error::Timeout(Timeout::Resolve),
                ureq::Error::Timeout(Timeout::Connect),
                ureq::Error::Timeout(Timeout::Global),
                ureq::Error::Tls("synthetic"),
            ]
        };
        for error in errors() {
            let shown = format!("{error:?}");
            assert_eq!(
                super::error(error, false),
                HttpError::Unreachable,
                "{shown}"
            );
        }
        let after: Vec<HttpError> = errors()
            .into_iter()
            .map(|error| super::error(error, true))
            .collect();
        assert_eq!(
            after,
            [
                HttpError::Connection,
                HttpError::Connection,
                HttpError::Connection,
                HttpError::TimedOut,
                HttpError::TimedOut,
                HttpError::TimedOut,
                HttpError::Connection,
            ]
        );
        // An answer is never unreachable.
        assert_eq!(
            super::error(ureq::Error::StatusCode(503), false),
            HttpError::status(503)
        );
    }
}
