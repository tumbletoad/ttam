//! The checks every connection and request passes, in order: the first that
//! refuses decides. `admit` runs on the accept thread before a byte is read,
//! `gate` once the head is in or its deadline has passed, and it reads a
//! POST's body by that same deadline.
//!
//! A navigation to `/` sends `Sec-Fetch-Site: none` and no `Origin`. The shell
//! and its assets carry no data, so Fetch Metadata and the token guard only
//! `/api/` and every POST: the printed token is the access.

use super::head::{Head, Scan, Unparsed, Version, scan};
use super::peer::Peer;
use super::respond::{Method, Refusal};
use std::fmt;

/// The most connections open at once.
pub(crate) const MAX_OPEN: usize = 16;

/// The most bytes a request body may take.
pub(crate) const MAX_BODY: usize = 1024;

const API: &str = "/api/";

/// 32 bytes as 64 lowercase hex digits.
pub(crate) fn hex(bytes: [u8; 32]) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = [0; 64];
    for (pair, byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        *pair = [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 0xf)]];
    }
    hex
}

/// A secret of 32 random bytes as 64 lowercase hex digits: the run's token,
/// or the ticket of an offer to end a session.
pub(crate) struct Token([u8; 64]);

impl Token {
    pub(crate) fn from_random(bytes: [u8; 32]) -> Self {
        Self(hex(bytes))
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("hex digits are ASCII")
    }

    /// Whether an `Authorization` value is `Bearer`, one or more spaces and
    /// this token (RFC 6750, section 2.1).
    fn authorizes(&self, value: &[u8]) -> bool {
        const SCHEME: &[u8] = b"Bearer";
        let Some((scheme, rest)) = value.split_at_checked(SCHEME.len()) else {
            return false;
        };
        let spaces = rest.iter().take_while(|&&b| b == b' ').count();
        scheme.eq_ignore_ascii_case(SCHEME) && spaces > 0 && self.is(&rest[spaces..])
    }

    /// Whether `presented` is this secret. The source folds the differences
    /// of all 64 bytes and has no branch on any of them, so it does not stop
    /// at the first wrong byte of a guess. `black_box` only asks the compiler
    /// to keep it so: Rust promises no constant time.
    pub(crate) fn is(&self, presented: &[u8]) -> bool {
        let mut differ = u8::from(presented.len() != self.0.len());
        for (i, expected) in self.0.iter().enumerate() {
            let byte = presented.get(i).copied().unwrap_or(0);
            differ = std::hint::black_box(differ | (expected ^ byte));
        }
        differ == 0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// What this server answers to.
#[derive(Debug)]
pub(crate) struct Site {
    host: String,
    origin: String,
    token: Token,
}

impl Site {
    pub(crate) fn new(port: u16, token: Token) -> Self {
        Self {
            host: format!("127.0.0.1:{port}"),
            origin: format!("http://127.0.0.1:{port}"),
            token,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// Stop was set: drop the socket and leave the accept loop.
    EndLoop,
    /// The socket is not this user's: close without writing a byte.
    NotOurs,
    /// Every connection that is served is open: close without writing a
    /// byte.
    Full,
    Read,
}

/// The accept thread's checks for a connection `accept` just returned, with
/// `open` connections already open. `peer` runs only when stop is not set.
pub(crate) fn admit(stopping: bool, open: usize, peer: impl FnOnce() -> Peer) -> Admission {
    if stopping {
        return Admission::EndLoop;
    }
    if peer() == Peer::NotOurs {
        return Admission::NotOurs;
    }
    if open >= MAX_OPEN {
        return Admission::Full;
    }
    Admission::Read
}

/// What the connection gave within its read deadline.
#[derive(Debug)]
pub(crate) enum Received<'b> {
    Nothing,
    Incomplete,
    TooLarge,
    Done(Result<Head<'b>, Unparsed>),
}

impl<'b> Received<'b> {
    /// The bytes as the server holds them when the client stops sending or
    /// the deadline passes.
    pub(crate) fn of(bytes: &'b [u8]) -> Self {
        match scan(bytes) {
            Scan::Partial if bytes.is_empty() => Self::Nothing,
            Scan::Partial => Self::Incomplete,
            Scan::TooLarge => Self::TooLarge,
            Scan::Done(parsed) => Self::Done(parsed),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Facts<'b> {
    pub(crate) received: Received<'b>,
    /// The stop flag, read after the head.
    pub(crate) stopping: bool,
}

/// What a path serves.
pub(crate) trait Route {
    /// The one method the route takes. A POST route takes a JSON body, and
    /// the token, `Origin` and Fetch Metadata guard it wherever it lies.
    fn method(&self) -> Method;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision<R> {
    /// The route, with the body a POST route was sent: whole and within
    /// [`MAX_BODY`], for the route to read with [`json`]. A GET has none.
    Pass(R, Vec<u8>),
    /// Close without writing a byte.
    Close,
    /// Refused before the request showed the run's token.
    Refuse(Refusal),
    /// Refused after the request showed the run's token: its answer carries
    /// the run's mark, as the answer to a request that passed does.
    RefuseAuthorized(Refusal),
}

/// The request checks. `route` names what a path serves, if anything.
/// `read_body` adds to a body the bytes the client sends after those that
/// came with the head, until it holds the length given or the head's
/// deadline passes. Then it refuses a body once stop is set or the deadline
/// has passed, which the last read can overrun.
pub(crate) fn gate<R: Route>(
    facts: &Facts,
    site: &Site,
    route: impl FnOnce(&str) -> Option<R>,
    read_body: impl FnOnce(&mut Vec<u8>, usize) -> Result<(), Refusal>,
) -> Decision<R> {
    use Decision::Refuse;
    let parsed = match &facts.received {
        Received::Nothing => return Decision::Close,
        Received::Incomplete => return Refuse(Refusal::Timeout),
        Received::TooLarge => return Refuse(Refusal::TooLarge),
        Received::Done(parsed) => parsed,
    };
    if facts.stopping {
        return Refuse(Refusal::ShuttingDown);
    }
    let head = match parsed {
        Ok(head) if head.version == Version::Http11 => head,
        Ok(_) | Err(Unparsed::Version) => return Refuse(Refusal::Version),
        Err(Unparsed::Malformed) => return Refuse(Refusal::BadRequest),
    };
    if !is_canonical(head.target) {
        return Refuse(Refusal::BadRequest);
    }
    let found = route(head.target);
    // An unknown path answers a method other than GET as a read route does.
    let takes = found.as_ref().map_or(Method::Get, Route::method);
    let post = takes == Method::Post && head.method == "POST";
    let Some(fields) = Fields::of(head, post) else {
        return Refuse(Refusal::BadRequest);
    };
    if fields.host != site.host.as_bytes() {
        return Refuse(Refusal::Host);
    }
    if head.method != takes.as_str() {
        return Refuse(Refusal::Method(takes));
    }
    // A GET may lack Origin and Fetch Metadata, as a navigation does; a
    // POST comes only from the page's own script, which sends both.
    let exact = |value: Option<&[u8]>, expected: &[u8]| match value {
        None => !post,
        Some(value) => value == expected,
    };
    if !exact(fields.origin, site.origin.as_bytes()) {
        return Refuse(Refusal::Origin);
    }
    let guarded = post || head.target.starts_with(API);
    if guarded {
        if !exact(fields.fetch_site, b"same-origin") {
            return Refuse(Refusal::FetchSite);
        }
        if !fields
            .authorization
            .is_some_and(|value| site.token.authorizes(value))
        {
            return Refuse(Refusal::Token);
        }
    }
    let refuse = if guarded {
        Decision::RefuseAuthorized
    } else {
        Refuse
    };
    let mut body = Vec::new();
    if post {
        // A type other than JSON is one a cross-origin form or simple
        // request can send without a preflight.
        if fields.content_type != Some(b"application/json") {
            return refuse(Refusal::ContentType);
        }
        let Some(length) = fields
            .content_length
            .and_then(decimal)
            .filter(|&length| length <= MAX_BODY)
        else {
            return refuse(Refusal::Body);
        };
        body.extend_from_slice(&head.rest[..head.rest.len().min(length)]);
        let read = read_body(&mut body, length);
        if body.len() < length {
            return refuse(Refusal::Timeout);
        }
        if let Err(refusal) = read {
            return refuse(refusal);
        }
    }
    match found {
        Some(route) => Decision::Pass(route, body),
        None => refuse(Refusal::NotFound),
    }
}

/// One or more ASCII digits as a number, without a sign or a list.
fn decimal(value: &[u8]) -> Option<usize> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// The last check of a POST: its body as the JSON object its route reads.
/// `T` refuses fields it does not know (`#[serde(deny_unknown_fields)]`),
/// and a derived `T` a field given twice. serde would read a struct from an
/// array too; a body has one form. The bytes go straight into `T`: a map
/// read first would keep only the last of a repeated field.
pub(crate) fn json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Refusal> {
    let first = body
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'));
    if first != Some(&b'{') {
        return Err(Refusal::Body);
    }
    serde_json::from_slice(body).map_err(|_| Refusal::Body)
}

/// The headers the checks read, from a head the server can read only one way:
/// each of them at most once, no upgrade, and no body framing but a
/// `Content-Length` on a POST to a route that takes one.
struct Fields<'b> {
    host: &'b [u8],
    origin: Option<&'b [u8]>,
    fetch_site: Option<&'b [u8]>,
    authorization: Option<&'b [u8]>,
    content_type: Option<&'b [u8]>,
    content_length: Option<&'b [u8]>,
}

impl<'b> Fields<'b> {
    fn of(head: &Head<'b>, post: bool) -> Option<Self> {
        let is = |name: &str, names: &[&str]| names.iter().any(|n| name.eq_ignore_ascii_case(n));
        let body = ["content-type", "content-length"];
        for (i, (name, _)) in head.headers.iter().enumerate() {
            let single = is(name, &["host", "origin", "authorization"])
                || (post && is(name, &body))
                || name
                    .get(..10)
                    .is_some_and(|p| p.eq_ignore_ascii_case("sec-fetch-"));
            let repeated = single && head.headers[..i].iter().any(|(n, _)| is(n, &[name]));
            let framing = is(name, &["transfer-encoding", "upgrade"])
                || (!post && is(name, &["content-length"]));
            if repeated || framing {
                return None;
            }
        }
        let one = |name: &str| {
            let found = head.headers.iter().find(|(n, _)| is(n, &[name]));
            found.map(|(_, value)| *value)
        };
        Some(Self {
            host: one("host")?,
            origin: one("origin"),
            fetch_site: one("sec-fetch-site"),
            authorization: one("authorization"),
            content_type: one("content-type"),
            content_length: one("content-length"),
        })
    }
}

/// Whether `target` is `/` or `/`-separated segments of lowercase letters,
/// digits, `-`, `_` and `.`, none of them empty, `.` or `..`. The token check
/// reads the target as it came, so a target that a router could decode, fold
/// or resolve into an `/api/` path must never reach the router.
fn is_canonical(target: &str) -> bool {
    let segment = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'))
    };
    target == "/"
        || target
            .strip_prefix('/')
            .is_some_and(|path| path.split('/').all(segment))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::head::MAX_HEAD;
    use crate::web::respond::tests::{assert_policy, read};
    use crate::web::respond::{Answer, respond};

    const PORT: u16 = 8123;

    fn token() -> Token {
        Token::from_random([0x5a; 32])
    }

    fn site() -> Site {
        Site::new(PORT, token())
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Route {
        Shell,
        Asset,
        Setup,
        /// A route that takes a POST, which only these tests have.
        Ask,
        /// Another, outside `/api/`.
        Note,
    }

    impl super::Route for Route {
        fn method(&self) -> Method {
            match self {
                Self::Ask | Self::Note => Method::Post,
                Self::Shell | Self::Asset | Self::Setup => Method::Get,
            }
        }
    }

    fn route(path: &str) -> Option<Route> {
        match path {
            "/" => Some(Route::Shell),
            "/app.js" => Some(Route::Asset),
            "/api/setup" => Some(Route::Setup),
            "/api/ask" => Some(Route::Ask),
            "/note" => Some(Route::Note),
            _ => None,
        }
    }

    /// The body `Route::Ask` reads.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ask {
        #[expect(dead_code, reason = "only whether it reads counts")]
        row: String,
    }

    const ASK: &str = r#"{"row":"r1"}"#;

    /// What the client gets: a route's answer, a close without a byte, or a
    /// refusal's status, reason and `Allow` as written to the socket.
    #[derive(Debug, PartialEq, Eq)]
    enum Seen {
        Pass(Route),
        Closed,
        Refused(u16, String, Option<String>),
    }

    use Seen::{Closed, Pass, Refused};

    fn refused(code: u16, reason: &str) -> Seen {
        Refused(code, reason.to_owned(), None)
    }

    fn method(allow: &str) -> Seen {
        Refused(405, "method".to_owned(), Some(allow.to_owned()))
    }

    /// A passed POST reads its body as its route does, the last check.
    fn seen(decision: Decision<Route>) -> Seen {
        use super::Route as _;
        let refusal = match decision {
            Decision::Close => return Closed,
            Decision::Refuse(refusal) | Decision::RefuseAuthorized(refusal) => refusal,
            Decision::Pass(route, body) => {
                let read_body = match route.method() {
                    Method::Post => json::<Ask>(&body).map(drop),
                    Method::Get => {
                        assert!(body.is_empty(), "a GET with a body");
                        Ok(())
                    }
                };
                match read_body {
                    Ok(()) => {
                        let ok = Answer::Ok {
                            content_type: "application/json",
                            body: b"{}",
                        };
                        assert_policy(&read(&respond(&ok, None, None, false)));
                        return Pass(route);
                    }
                    Err(refusal) => refusal,
                }
            }
        };
        let answer = read(&respond(&Answer::Refused(refusal), None, None, true));
        assert_policy(&answer);
        let allow = answer.header("allow").map(str::to_owned);
        Refused(answer.code, String::from_utf8(answer.body).unwrap(), allow)
    }

    /// The decision on `bytes`, after which the client sends nothing.
    fn decide(bytes: &[u8], stopping: bool) -> Seen {
        decide_with(bytes, stopping, &[])
    }

    /// The decision on `bytes`, after which the client sends `later`, one
    /// read each, and then nothing until the deadline.
    fn decide_with(bytes: &[u8], stopping: bool, later: &[&[u8]]) -> Seen {
        let facts = Facts {
            received: Received::of(bytes),
            stopping,
        };
        let read_body = |body: &mut Vec<u8>, length: usize| {
            for fragment in later {
                let want = (length - body.len()).min(fragment.len());
                body.extend_from_slice(&fragment[..want]);
            }
            Ok(())
        };
        seen(gate(&facts, &site(), route, read_body))
    }

    #[derive(Clone)]
    struct Req {
        line: String,
        headers: Vec<String>,
    }

    impl Req {
        fn new(line: &str, headers: &[&str]) -> Self {
            Self {
                line: line.to_owned(),
                headers: headers.iter().map(|h| (*h).to_owned()).collect(),
            }
        }

        fn line(mut self, line: &str) -> Self {
            self.line = line.to_owned();
            self
        }

        fn with(mut self, header: &str) -> Self {
            self.headers.push(header.to_owned());
            self
        }

        fn without(mut self, name: &str) -> Self {
            let prefix = format!("{}:", name.to_ascii_lowercase());
            self.headers
                .retain(|h| !h.to_ascii_lowercase().starts_with(&prefix));
            self
        }

        /// The head with a `Content-Length` of `body`, and `body`.
        fn body(&self, body: &str) -> Vec<u8> {
            let length = format!("Content-Length: {}", body.len());
            self.clone().with(&length).then(body)
        }

        /// The head as it is, and `body`.
        fn then(&self, body: &str) -> Vec<u8> {
            let mut bytes = self.bytes();
            bytes.extend_from_slice(body.as_bytes());
            bytes
        }

        fn bytes(&self) -> Vec<u8> {
            let mut text = self.line.clone();
            for header in &self.headers {
                text.push_str("\r\n");
                text.push_str(header);
            }
            text.push_str("\r\n\r\n");
            text.into_bytes()
        }

        /// The head padded by one header to exactly `total` bytes.
        fn sized(self, total: usize) -> Vec<u8> {
            let short = self.clone().with("X-Pad: ").bytes().len();
            let pad = format!("X-Pad: {}", "a".repeat(total - short));
            let bytes = self.with(&pad).bytes();
            assert_eq!(bytes.len(), total);
            bytes
        }
    }

    /// A browser's navigation to the printed link.
    fn nav() -> Req {
        Req::new(
            "GET / HTTP/1.1",
            &[
                "Host: 127.0.0.1:8123",
                "Sec-Fetch-Site: none",
                "Sec-Fetch-Mode: navigate",
                "Sec-Fetch-Dest: document",
                "Sec-Fetch-User: ?1",
                "Accept: text/html",
            ],
        )
    }

    /// The page's own fetch of an API route.
    fn api() -> Req {
        Req::new(
            "GET /api/setup HTTP/1.1",
            &[
                "Host: 127.0.0.1:8123",
                "Sec-Fetch-Site: same-origin",
                "Sec-Fetch-Mode: cors",
                "Sec-Fetch-Dest: empty",
            ],
        )
        .with(&format!("Authorization: Bearer {}", token().as_str()))
    }

    /// The page's own POST to a route that takes one, without its
    /// `Content-Length`.
    fn post() -> Req {
        post_to("/api/ask")
    }

    fn post_to(path: &str) -> Req {
        Req::new(
            &format!("POST {path} HTTP/1.1"),
            &[
                "Host: 127.0.0.1:8123",
                "Origin: http://127.0.0.1:8123",
                "Sec-Fetch-Site: same-origin",
                "Sec-Fetch-Mode: cors",
                "Sec-Fetch-Dest: empty",
                "Content-Type: application/json",
            ],
        )
        .with(&format!("Authorization: Bearer {}", token().as_str()))
    }

    fn with_headers(count: usize) -> Vec<u8> {
        let mut req = nav();
        for i in req.headers.len()..count {
            req = req.with(&format!("X-Extra-{i}: {i}"));
        }
        assert_eq!(req.headers.len(), count);
        req.bytes()
    }

    #[test]
    fn requests_meet_the_checks_in_order() {
        let tok = token();
        let tok = tok.as_str();
        let mut wrong = tok.to_owned();
        wrong.replace_range(40..41, "0");
        let bearer = |value: &str| {
            api()
                .without("Authorization")
                .with(&format!("Authorization: {value}"))
        };
        let fetch_site = |req: Req, value: &str| {
            req.without("Sec-Fetch-Site")
                .with(&format!("Sec-Fetch-Site: {value}"))
        };
        let host = |req: Req, value: &str| req.without("Host").with(&format!("Host: {value}"));
        let cases: Vec<(&str, Vec<u8>, bool, Seen)> = vec![
            ("a navigation", nav().bytes(), false, Pass(Route::Shell)),
            ("the page's fetch", api().bytes(), false, Pass(Route::Setup)),
            // No byte, an unfinished head, a head over the bounds.
            ("no byte", vec![], false, Closed),
            ("no byte while stopping", vec![], true, Closed),
            (
                "half a head",
                b"GET / HTTP/1.1\r\nHost: 127.0.0.1:8123\r\n".to_vec(),
                false,
                refused(408, "timeout"),
            ),
            (
                "half a head while stopping",
                b"GET / HT".to_vec(),
                true,
                refused(408, "timeout"),
            ),
            (
                "a head of 16384 bytes",
                nav().sized(MAX_HEAD),
                false,
                Pass(Route::Shell),
            ),
            (
                "a head of 16385 bytes",
                nav().sized(MAX_HEAD + 1),
                false,
                refused(431, "too_large"),
            ),
            (
                "16385 bytes while stopping",
                nav().sized(MAX_HEAD + 1),
                true,
                refused(431, "too_large"),
            ),
            (
                "32 header lines",
                with_headers(32),
                false,
                Pass(Route::Shell),
            ),
            (
                "33 header lines",
                with_headers(33),
                false,
                refused(431, "too_large"),
            ),
            // Stop.
            (
                "stopping",
                nav().bytes(),
                true,
                refused(503, "shutting_down"),
            ),
            (
                "HTTP/1.0 while stopping",
                nav().line("GET / HTTP/1.0").bytes(),
                true,
                refused(503, "shutting_down"),
            ),
            (
                "garbage while stopping",
                b"\x16\x03\x01\r\n\r\n".to_vec(),
                true,
                refused(503, "shutting_down"),
            ),
            // Version.
            (
                "HTTP/2.0",
                nav().line("GET / HTTP/2.0").bytes(),
                false,
                refused(505, "version"),
            ),
            (
                "HTTP/1.0",
                nav().line("GET / HTTP/1.0").bytes(),
                false,
                refused(505, "version"),
            ),
            (
                "HTTP/1.2",
                nav().line("GET / HTTP/1.2").bytes(),
                false,
                refused(505, "version"),
            ),
            (
                "the HTTP/2 preface",
                b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec(),
                false,
                refused(505, "version"),
            ),
            (
                "HTTP/1.0 without Host",
                nav().line("GET / HTTP/1.0").without("Host").bytes(),
                false,
                refused(505, "version"),
            ),
            (
                "HTTP/1.0 with an obsolete line folding",
                nav()
                    .line("GET / HTTP/1.0")
                    .with("X-Folded: a")
                    .with(" b")
                    .bytes(),
                false,
                refused(505, "version"),
            ),
            // One way to read the head.
            (
                "a request line without a version",
                b"GET /\r\n\r\n".to_vec(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a TLS hello",
                b"\x16\x03\x01\x02\x00\x01\x00\r\n\r\n".to_vec(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two spaces in the request line",
                nav().line("GET  / HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "an obsolete line folding",
                nav().with("X-Folded: a").with(" b").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "no Host",
                nav().without("Host").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Host",
                nav().with("host: 127.0.0.1:8123").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two wrong Host",
                host(nav(), "evil.test").with("Host: evil.test").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Origin",
                nav()
                    .with("Origin: http://127.0.0.1:8123")
                    .with("Origin: http://127.0.0.1:8123")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Authorization",
                api().with(&format!("Authorization: Bearer {tok}")).bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Sec-Fetch-Site",
                api().with("Sec-Fetch-Site: same-origin").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Sec-Fetch-Mode",
                nav().with("sec-fetch-mode: navigate").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Sec-Fetch-Dest",
                nav().with("Sec-Fetch-Dest: document").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Content-Length: 0",
                nav().with("Content-Length: 0").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Transfer-Encoding",
                nav().with("Transfer-Encoding: chunked").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Upgrade",
                nav()
                    .with("Connection: Upgrade")
                    .with("Upgrade: websocket")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a query",
                nav().line("GET /?a=1 HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "an empty query",
                api().line("GET /api/setup? HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "an absolute target",
                nav().line("GET http://127.0.0.1:8123/ HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            // A target a router could read as another path, the token
            // check never having seen it.
            (
                "a dot segment before /api/",
                api()
                    .line("GET /./api/setup HTTP/1.1")
                    .without("Authorization")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "an empty segment before api/",
                api()
                    .line("GET //api/setup HTTP/1.1")
                    .without("Authorization")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a percent-escape in api",
                api()
                    .line("GET /%61pi/setup HTTP/1.1")
                    .without("Authorization")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a dot-dot segment into /api/, cross-site",
                fetch_site(api().line("GET /x/../api/setup HTTP/1.1"), "cross-site")
                    .without("Authorization")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "/API/setup",
                nav().line("GET /API/setup HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "an asterisk target",
                nav().line("OPTIONS * HTTP/1.1").bytes(),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a body on a POST",
                nav()
                    .line("POST / HTTP/1.1")
                    .with("Content-Length: 2")
                    .bytes(),
                false,
                refused(400, "bad_request"),
            ),
            // Host.
            (
                "Host localhost",
                host(nav(), "localhost:8123").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "Host of another port",
                host(nav(), "127.0.0.1:8124").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "Host without a port",
                host(nav(), "127.0.0.1").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "Host of IPv6",
                host(nav(), "[::1]:8123").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "Host of a rebound name",
                host(nav(), "evil.test:8123").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "Host with whitespace around it",
                host(nav(), " 127.0.0.1:8123 ").bytes(),
                false,
                Pass(Route::Shell),
            ),
            (
                "a wrong Host and no token",
                host(api().without("Authorization"), "evil.test").bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "a wrong Host on a POST",
                host(nav().line("POST / HTTP/1.1"), "evil.test").bytes(),
                false,
                refused(421, "host"),
            ),
            // Method.
            (
                "POST",
                nav().line("POST / HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            (
                "HEAD",
                nav().line("HEAD / HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            (
                "a preflight",
                api()
                    .line("OPTIONS /api/setup HTTP/1.1")
                    .with("Origin: http://evil.test")
                    .bytes(),
                false,
                method("GET"),
            ),
            (
                "a lowercase method",
                nav().line("get / HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            (
                "POST with a foreign Origin",
                nav()
                    .line("POST / HTTP/1.1")
                    .with("Origin: http://evil.test")
                    .bytes(),
                false,
                method("GET"),
            ),
            // Origin, on every route.
            (
                "our Origin",
                nav().with("Origin: http://127.0.0.1:8123").bytes(),
                false,
                Pass(Route::Shell),
            ),
            (
                "Origin localhost",
                nav().with("Origin: http://localhost:8123").bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin null",
                nav().with("Origin: null").bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin of another port",
                nav().with("Origin: http://127.0.0.1:8124").bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin over https",
                nav().with("Origin: https://127.0.0.1:8123").bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin with a slash",
                nav().with("Origin: http://127.0.0.1:8123/").bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "a foreign Origin on an asset",
                nav()
                    .line("GET /app.js HTTP/1.1")
                    .with("Origin: http://evil.test")
                    .bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "a foreign Origin on an unknown path",
                nav()
                    .line("GET /nope HTTP/1.1")
                    .with("Origin: http://evil.test")
                    .bytes(),
                false,
                refused(403, "origin"),
            ),
            (
                "a foreign Origin, cross-site, no token",
                fetch_site(api().without("Authorization"), "cross-site")
                    .with("Origin: http://evil.test")
                    .bytes(),
                false,
                refused(403, "origin"),
            ),
            // Fetch Metadata, on /api/ only.
            (
                "/ with Sec-Fetch-Site none",
                nav().bytes(),
                false,
                Pass(Route::Shell),
            ),
            (
                "/ with Sec-Fetch-Site cross-site",
                fetch_site(nav(), "cross-site").bytes(),
                false,
                Pass(Route::Shell),
            ),
            (
                "an asset with cross-site",
                fetch_site(nav().line("GET /app.js HTTP/1.1"), "cross-site").bytes(),
                false,
                Pass(Route::Asset),
            ),
            (
                "/api/setup with none",
                fetch_site(api(), "none").bytes(),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "/api/setup with same-site",
                fetch_site(api(), "same-site").bytes(),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "/api/setup with cross-site",
                fetch_site(api(), "cross-site").bytes(),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "/api/setup cross-site without a token",
                fetch_site(api().without("Authorization"), "cross-site").bytes(),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "/api/setup without Fetch Metadata",
                api()
                    .without("Sec-Fetch-Site")
                    .without("Sec-Fetch-Mode")
                    .without("Sec-Fetch-Dest")
                    .bytes(),
                false,
                Pass(Route::Setup),
            ),
            // The token, on /api/ only.
            (
                "no token",
                api().without("Authorization").bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "a wrong token",
                bearer(&format!("Bearer {wrong}")).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "a token one digit short",
                bearer(&format!("Bearer {}", &tok[..63])).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "a token one digit long",
                bearer(&format!("Bearer {tok}0")).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "the token in capitals",
                bearer(&format!("Bearer {}", tok.to_ascii_uppercase())).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "the token without its scheme",
                bearer(tok).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "the token as Basic",
                bearer(&format!("Basic {tok}")).bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "an empty bearer",
                bearer("Bearer").bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "two spaces after the scheme",
                bearer(&format!("Bearer  {tok}")).bytes(),
                false,
                Pass(Route::Setup),
            ),
            (
                "the scheme in lowercase",
                bearer(&format!("bearer {tok}")).bytes(),
                false,
                Pass(Route::Setup),
            ),
            (
                "/ without a token",
                nav().bytes(),
                false,
                Pass(Route::Shell),
            ),
            // What exists.
            (
                "an unknown path",
                nav().line("GET /nope HTTP/1.1").bytes(),
                false,
                refused(404, "not_found"),
            ),
            (
                "/api alone",
                nav().line("GET /api HTTP/1.1").bytes(),
                false,
                refused(404, "not_found"),
            ),
            (
                "an unknown API path without a token",
                api()
                    .line("GET /api/nope HTTP/1.1")
                    .without("Authorization")
                    .bytes(),
                false,
                refused(401, "token"),
            ),
            (
                "an unknown API path with the token",
                api().line("GET /api/nope HTTP/1.1").bytes(),
                false,
                refused(404, "not_found"),
            ),
        ];
        for (name, bytes, stopping, want) in cases {
            assert_eq!(decide(&bytes, stopping), want, "{name}");
        }
    }

    /// Every POST route meets the same checks, under `/api/` or not.
    #[test]
    fn posts_meet_the_checks_in_order() {
        for path in ["/api/ask", "/note"] {
            posts_to_meet_the_checks_in_order(path);
        }
    }

    fn posts_to_meet_the_checks_in_order(path: &str) {
        let post = || post_to(path);
        let pass = || Pass(route(path).unwrap());
        let tok = token();
        let tok = tok.as_str();
        let set =
            |req: Req, name: &str, value: &str| req.without(name).with(&format!("{name}: {value}"));
        // A body of exactly the bound that reads as the route's JSON.
        let padded = format!(r#"{{"row":"{}"}}"#, "a".repeat(MAX_BODY - 10));
        assert_eq!(padded.len(), MAX_BODY);
        let cases: Vec<(&str, Vec<u8>, bool, Seen)> = vec![
            ("the page's POST", post().body(ASK), false, pass()),
            ("a body of the bound", post().body(&padded), false, pass()),
            (
                "bytes after the body",
                post()
                    .with(&format!("Content-Length: {}", ASK.len()))
                    .then(&format!("{ASK}GET / HTTP/1.1\r\n\r\n")),
                false,
                pass(),
            ),
            // As for a GET.
            (
                "stopping",
                post().body(ASK),
                true,
                refused(503, "shutting_down"),
            ),
            (
                "HTTP/1.0",
                post().line(&format!("POST {path} HTTP/1.0")).body(ASK),
                false,
                refused(505, "version"),
            ),
            (
                "a query",
                post().line(&format!("POST {path}?a=1 HTTP/1.1")).body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "a dot segment",
                post().line(&format!("POST /x/..{path} HTTP/1.1")).body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Transfer-Encoding",
                post()
                    .with("Transfer-Encoding: chunked")
                    .then("2\r\n{}\r\n0\r\n\r\n"),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Transfer-Encoding and Content-Length",
                post().with("Transfer-Encoding: chunked").body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "Upgrade",
                post().with("Upgrade: websocket").body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Origin",
                post().with("Origin: http://127.0.0.1:8123").body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Content-Length",
                post()
                    .with(&format!("Content-Length: {}", ASK.len()))
                    .body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "two Content-Type",
                post().with("Content-Type: application/json").body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            // Host, then the method.
            (
                "a wrong Host",
                set(post(), "Host", "evil.test").body(ASK),
                false,
                refused(421, "host"),
            ),
            (
                "a wrong Host and nothing else",
                Req::new(&format!("POST {path} HTTP/1.1"), &["Host: evil.test"]).bytes(),
                false,
                refused(421, "host"),
            ),
            (
                "GET on a POST route",
                post().line(&format!("GET {path} HTTP/1.1")).bytes(),
                false,
                method("POST"),
            ),
            (
                "GET with a body on a POST route",
                post().line(&format!("GET {path} HTTP/1.1")).body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "PUT on a POST route",
                post().line(&format!("PUT {path} HTTP/1.1")).bytes(),
                false,
                method("POST"),
            ),
            (
                "a lowercase post",
                post().line(&format!("post {path} HTTP/1.1")).bytes(),
                false,
                method("POST"),
            ),
            (
                "POST on a GET route",
                post().line("POST /api/setup HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            (
                "POST with a body on a GET route",
                post().line("POST /api/setup HTTP/1.1").body(ASK),
                false,
                refused(400, "bad_request"),
            ),
            (
                "POST on an unknown path outside /api/",
                post().line("POST /nope HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            (
                "POST on an unknown path",
                post().line("POST /api/nope HTTP/1.1").bytes(),
                false,
                method("GET"),
            ),
            // Origin, present and exact.
            (
                "no Origin",
                post().without("Origin").body(ASK),
                false,
                refused(403, "origin"),
            ),
            (
                "a foreign Origin",
                set(post(), "Origin", "http://evil.test").body(ASK),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin null",
                set(post(), "Origin", "null").body(ASK),
                false,
                refused(403, "origin"),
            ),
            (
                "Origin localhost",
                set(post(), "Origin", "http://localhost:8123").body(ASK),
                false,
                refused(403, "origin"),
            ),
            (
                "no Origin, no token, no body",
                Req::new(&format!("POST {path} HTTP/1.1"), &["Host: 127.0.0.1:8123"]).bytes(),
                false,
                refused(403, "origin"),
            ),
            // Fetch Metadata, present and same-origin.
            (
                "no Sec-Fetch-Site",
                post().without("Sec-Fetch-Site").body(ASK),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "Sec-Fetch-Site cross-site",
                set(post(), "Sec-Fetch-Site", "cross-site").body(ASK),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "Sec-Fetch-Site same-site",
                set(post(), "Sec-Fetch-Site", "same-site").body(ASK),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "Sec-Fetch-Site none",
                set(post(), "Sec-Fetch-Site", "none").body(ASK),
                false,
                refused(403, "fetch_site"),
            ),
            (
                "cross-site without a token",
                set(post(), "Sec-Fetch-Site", "cross-site")
                    .without("Authorization")
                    .body(ASK),
                false,
                refused(403, "fetch_site"),
            ),
            // The token.
            (
                "no token",
                post().without("Authorization").body(ASK),
                false,
                refused(401, "token"),
            ),
            (
                "a wrong token",
                set(
                    post(),
                    "Authorization",
                    &format!("Bearer {}", "0".repeat(64)),
                )
                .body(ASK),
                false,
                refused(401, "token"),
            ),
            (
                "no token and no Content-Type",
                post()
                    .without("Authorization")
                    .without("Content-Type")
                    .body(ASK),
                false,
                refused(401, "token"),
            ),
            // Content-Type, exactly application/json.
            (
                "no Content-Type",
                post().without("Content-Type").body(ASK),
                false,
                refused(415, "content_type"),
            ),
            (
                "text/plain",
                set(post(), "Content-Type", "text/plain").body(ASK),
                false,
                refused(415, "content_type"),
            ),
            (
                "a form",
                set(post(), "Content-Type", "application/x-www-form-urlencoded").body("row=r1"),
                false,
                refused(415, "content_type"),
            ),
            (
                "multipart",
                set(post(), "Content-Type", "multipart/form-data; boundary=x").body(ASK),
                false,
                refused(415, "content_type"),
            ),
            (
                "JSON with a charset",
                set(post(), "Content-Type", "application/json; charset=utf-8").body(ASK),
                false,
                refused(415, "content_type"),
            ),
            (
                "JSON in capitals",
                set(post(), "Content-Type", "Application/JSON").body(ASK),
                false,
                refused(415, "content_type"),
            ),
            (
                "text/plain and no Content-Length",
                set(post(), "Content-Type", "text/plain").then(ASK),
                false,
                refused(415, "content_type"),
            ),
            // Content-Length, present and within the bound.
            (
                "no Content-Length",
                post().then(ASK),
                false,
                refused(400, "body"),
            ),
            (
                "a Content-Length over the bound",
                post()
                    .with(&format!("Content-Length: {}", MAX_BODY + 1))
                    .then(&format!("{padded} ")),
                false,
                refused(400, "body"),
            ),
            (
                "a Content-Length past usize",
                post()
                    .with("Content-Length: 99999999999999999999999")
                    .then(ASK),
                false,
                refused(400, "body"),
            ),
            (
                "a signed Content-Length",
                post().with("Content-Length: +12").then(ASK),
                false,
                refused(400, "body"),
            ),
            (
                "an empty Content-Length",
                post().with("Content-Length:").then(ASK),
                false,
                refused(400, "body"),
            ),
            (
                "a list for Content-Length",
                post().with("Content-Length: 12, 12").then(ASK),
                false,
                refused(400, "body"),
            ),
            // The body, read by the deadline.
            (
                "a body shorter than its length",
                post()
                    .with(&format!("Content-Length: {}", ASK.len() + 1))
                    .then(ASK),
                false,
                refused(408, "timeout"),
            ),
            (
                "a length and no body",
                post().with("Content-Length: 2").bytes(),
                false,
                refused(408, "timeout"),
            ),
            // JSON its route reads.
            (
                "an empty body",
                post().body(""),
                false,
                refused(400, "body"),
            ),
            (
                "not JSON",
                post().body("row=r1"),
                false,
                refused(400, "body"),
            ),
            (
                "JSON of another shape",
                post().body(r#"["r1"]"#),
                false,
                refused(400, "body"),
            ),
            (
                "an unknown field",
                post().body(r#"{"row":"r1","all":true}"#),
                false,
                refused(400, "body"),
            ),
            (
                "a missing field",
                post().body("{}"),
                false,
                refused(400, "body"),
            ),
            (
                "a field twice",
                post().body(r#"{"row":"r1","row":"r2"}"#),
                false,
                refused(400, "body"),
            ),
            (
                "an object after whitespace",
                post().body(" \t\r\n{\"row\":\"r1\"}"),
                false,
                pass(),
            ),
            (
                "an object with trailing bytes",
                post().body(r#"{"row":"r1"}x"#),
                false,
                refused(400, "body"),
            ),
            (
                "the token's place taken by the body",
                post()
                    .without("Authorization")
                    .body(&format!(r#"{{"row":"{tok}"}}"#)),
                false,
                refused(401, "token"),
            ),
        ];
        for (name, bytes, stopping, want) in cases {
            assert_eq!(decide(&bytes, stopping), want, "{path}: {name}");
        }
    }

    /// A body that came with the head, at the head's bound or past it,
    /// and one that comes later in pieces, are read whole.
    #[test]
    fn a_body_is_read_whole_wherever_its_bytes_come() {
        let length = format!("Content-Length: {}", ASK.len());
        let at_bound = |total: usize| {
            let mut bytes = post().with(&length).sized(total);
            bytes.extend_from_slice(ASK.as_bytes());
            bytes
        };
        assert_eq!(decide(&at_bound(MAX_HEAD), false), Pass(Route::Ask));
        assert_eq!(
            decide(&at_bound(MAX_HEAD + 1), false),
            refused(431, "too_large")
        );
        let head = post().with(&length).bytes();
        let (first, rest) = ASK.as_bytes().split_at(3);
        let (second, third) = rest.split_at(4);
        let mut with_first = head.clone();
        with_first.extend_from_slice(first);
        for (name, bytes, later) in [
            ("all later", &head, vec![ASK.as_bytes()]),
            ("in fragments", &head, vec![first, second, third]),
            ("some with the head", &with_first, vec![second, third]),
            (
                "a byte at a time",
                &head,
                ASK.as_bytes().chunks(1).collect(),
            ),
        ] {
            assert_eq!(
                decide_with(bytes, false, &later),
                Pass(Route::Ask),
                "{name}"
            );
        }
        assert_eq!(
            decide_with(&with_first, false, &[second]),
            refused(408, "timeout"),
            "the rest never comes"
        );
    }

    #[test]
    fn the_accept_thread_checks_in_order() {
        let peer_after_stop = || -> Peer { panic!("the peer was checked after stop") };
        assert_eq!(admit(true, 0, peer_after_stop), Admission::EndLoop);
        assert_eq!(admit(false, 0, || Peer::NotOurs), Admission::NotOurs);
        assert_eq!(admit(false, MAX_OPEN, || Peer::NotOurs), Admission::NotOurs);
        assert_eq!(admit(false, MAX_OPEN - 1, || Peer::Ours), Admission::Read);
        assert_eq!(admit(false, MAX_OPEN, || Peer::Ours), Admission::Full);
    }

    #[test]
    fn the_token_is_hex_and_never_printed() {
        let token = token();
        let hex = token.as_str().to_owned();
        assert_eq!(hex, "5a".repeat(32));
        assert_eq!(Token::from_random([0xc3; 32]).as_str(), "c3".repeat(32));
        assert!(!format!("{token:?} {:?}", site()).contains(&hex));
    }

    /// xorshift64*, so a failing case replays from the seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
        const BYTES: &[u8] = b"\r\n\t :/?#,;=\"\\\x00\x7f\x80\xffAaZz09-_";
        let at = rng.below(bytes.len() + 1);
        let byte = if rng.below(2) == 0 {
            BYTES[rng.below(BYTES.len())]
        } else {
            rng.next() as u8
        };
        match rng.below(6) {
            0 if at < bytes.len() => bytes[at] = byte,
            1 => bytes.insert(at, byte),
            2 if at < bytes.len() => {
                bytes.remove(at);
            }
            3 => {
                let start = bytes[..at].iter().rposition(|&b| b == b'\n');
                let start = start.map_or(0, |i| i + 1);
                let end = bytes[at..].iter().position(|&b| b == b'\n');
                let end = end.map_or(bytes.len(), |i| at + i + 1);
                let line = bytes[start..end].to_vec();
                bytes.splice(end..end, line);
            }
            4 => bytes.truncate(at),
            _ if at < bytes.len() => bytes[at] ^= 0x20,
            _ => {}
        }
    }

    #[test]
    fn mutated_heads_get_an_answer_with_the_policy() {
        let tok = token().as_str().to_owned();
        let seeds = [
            nav().bytes(),
            api().bytes(),
            nav()
                .line("GET /app.js HTTP/1.1")
                .with("Origin: http://127.0.0.1:8123")
                .bytes(),
            post().body(ASK),
            post_to("/note").body(ASK),
        ];
        let mut rng = Rng(0x7474_616d_7765_6231);
        let (mut passed, mut refusals) = (0, 0);
        for _ in 0..20_000 {
            let mut bytes = seeds[rng.below(seeds.len())].clone();
            for _ in 0..=rng.below(4) {
                mutate(&mut rng, &mut bytes);
            }
            let stopping = rng.below(16) == 0;
            match decide(&bytes, stopping) {
                Pass(route) => {
                    passed += 1;
                    let text = String::from_utf8_lossy(&bytes);
                    if matches!(route, Route::Setup | Route::Ask | Route::Note) {
                        assert!(text.contains(&tok), "{text:?} passed without the token");
                    }
                }
                Refused(..) => refusals += 1,
                Closed => assert!(bytes.is_empty()),
            }
        }
        assert!(passed > 1_000 && refusals > 1_000, "{passed} {refusals}");
    }
}
