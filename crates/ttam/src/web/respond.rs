//! Every answer `ttam web` writes, with the headers that keep the page from
//! being framed, sniffed, cached, embedded by another origin or granted to one.

use std::fmt::Write as _;

/// On every answer. No `Access-Control-*` header is ever written, so no other
/// origin may read an answer or send the `Authorization` header.
const POLICY: [(&str, &str); 6] = [
    (
        "Content-Security-Policy",
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
         connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; \
         require-trusted-types-for 'script'; trusted-types 'none'",
    ),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    ("Cross-Origin-Opener-Policy", "same-origin"),
    ("Cross-Origin-Resource-Policy", "same-origin"),
    ("Cache-Control", "no-store"),
];

/// The one method a route takes, which a refusal of any other names in
/// `Allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// Why a request gets no route. The reason is the answer's whole body, for
/// the page to tell the cases apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    Timeout,
    TooLarge,
    ShuttingDown,
    Starting,
    Version,
    BadRequest,
    Host,
    /// Not the method the route takes, which the answer names.
    Method(Method),
    Origin,
    FetchSite,
    Token,
    /// A POST whose `Content-Type` is not exactly `application/json`.
    ContentType,
    /// A POST body without a length, over the bound, or not the JSON its
    /// route reads.
    Body,
    NotFound,
    /// An action's ticket that is unknown, spent or past its time to live.
    Ticket,
    /// An action while another one runs.
    Busy,
    /// What the page was shown no longer holds, or never did: a new offer
    /// says what holds now.
    Changed,
}

/// A status line's code and phrase.
type Status = (u16, &'static str);
/// A header that only some answers carry.
type Extra = Option<(&'static str, &'static str)>;

impl Refusal {
    fn spec(self) -> (Status, &'static str, Extra) {
        const UNAVAILABLE: Status = (503, "Service Unavailable");
        const FORBIDDEN: Status = (403, "Forbidden");
        const CONFLICT: Status = (409, "Conflict");
        match self {
            Self::Timeout => ((408, "Request Timeout"), "timeout", None),
            Self::TooLarge => ((431, "Request Header Fields Too Large"), "too_large", None),
            Self::ShuttingDown => (UNAVAILABLE, "shutting_down", None),
            Self::Starting => (UNAVAILABLE, "starting", Some(("Retry-After", "1"))),
            Self::Version => ((505, "HTTP Version Not Supported"), "version", None),
            Self::BadRequest => ((400, "Bad Request"), "bad_request", None),
            Self::Host => ((421, "Misdirected Request"), "host", None),
            Self::Method(method) => (
                (405, "Method Not Allowed"),
                "method",
                Some(("Allow", method.as_str())),
            ),
            Self::Origin => (FORBIDDEN, "origin", None),
            Self::FetchSite => (FORBIDDEN, "fetch_site", None),
            Self::Token => (
                (401, "Unauthorized"),
                "token",
                Some(("WWW-Authenticate", "Bearer")),
            ),
            Self::ContentType => ((415, "Unsupported Media Type"), "content_type", None),
            Self::Body => ((400, "Bad Request"), "body", None),
            Self::NotFound => ((404, "Not Found"), "not_found", None),
            Self::Ticket => (CONFLICT, "ticket", None),
            Self::Busy => (CONFLICT, "busy", None),
            Self::Changed => (CONFLICT, "changed", None),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Answer<'a> {
    Refused(Refusal),
    Ok {
        content_type: &'static str,
        body: &'a [u8],
    },
    /// A snapshot line, and how many milliseconds from now the page asks
    /// again.
    Snapshot {
        line: &'a [u8],
        next_ms: u64,
    },
    NoContent,
}

/// The `Ttam-Waiting` header of the pass that stands still at `stall`: the
/// page's `Waiting` (web/api.schema.json) in JSON, every character but
/// printable ASCII escaped, as a header value holds no other. The watch
/// bounds the subject, and so the header.
pub(crate) fn waiting(stall: &ttam_core::watch::Stall) -> String {
    let json = serde_json::json!({ "subject": stall.subject, "since_ms": stall.since_ms });
    let mut ascii = String::new();
    for c in json.to_string().chars() {
        if c == ' ' || c.is_ascii_graphic() {
            ascii.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
    }
    ascii
}

/// The whole answer as written to the socket, with `run`, the run's mark, in
/// its `Ttam-Run` header, what the pass waits for, if it stands still, in its
/// `Ttam-Waiting` header, and `Connection: close` when the server closes the
/// connection after it.
pub(crate) fn respond(
    answer: &Answer,
    run: Option<&str>,
    waiting: Option<&str>,
    close: bool,
) -> Vec<u8> {
    let next_ms;
    let mut extra = Vec::new();
    let (status, content) = match *answer {
        Answer::Refused(refusal) => {
            let (status, reason, header) = refusal.spec();
            extra.extend(header);
            (
                status,
                Some(("text/plain; charset=utf-8", reason.as_bytes())),
            )
        }
        Answer::Ok { content_type, body } => ((200, "OK"), Some((content_type, body))),
        Answer::Snapshot { line, next_ms: ms } => {
            next_ms = ms.to_string();
            extra.push(("Ttam-Next-Ms", next_ms.as_str()));
            ((200, "OK"), Some(("application/json", line)))
        }
        Answer::NoContent => ((204, "No Content"), None),
    };
    extra.extend(run.map(|run| ("Ttam-Run", run)));
    extra.extend(waiting.map(|waiting| ("Ttam-Waiting", waiting)));
    extra.extend(close.then_some(("Connection", "close")));
    let (code, phrase) = status;
    let mut head = format!("HTTP/1.1 {code} {phrase}\r\n");
    let mut header = |name: &str, value: &str| {
        let _ = write!(head, "{name}: {value}\r\n");
    };
    for (name, value) in POLICY.into_iter().chain(extra) {
        header(name, value);
    }
    // A 204 carries no Content-Length (RFC 9110, 8.6).
    let body = match content {
        Some((content_type, body)) => {
            header("Content-Type", content_type);
            header("Content-Length", &body.len().to_string());
            body
        }
        None => &[],
    };
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An answer as a browser reads it: status, headers by lowercase name, body.
    pub(crate) struct Read {
        pub(crate) code: u16,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    impl Read {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            let mut values = self.headers.iter().filter(|(n, _)| n == name);
            let value = values.next().map(|(_, v)| v.as_str());
            assert!(values.next().is_none(), "{name} sent twice");
            value
        }
    }

    pub(crate) fn read(bytes: &[u8]) -> Read {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut response = httparse::Response::new(&mut headers);
        let httparse::Status::Complete(len) = response.parse(bytes).expect("an HTTP answer") else {
            panic!("a whole head");
        };
        assert_eq!(response.version, Some(1));
        Read {
            code: response.code.expect("a status"),
            headers: response
                .headers
                .iter()
                .map(|h| {
                    let value = String::from_utf8(h.value.to_vec()).expect("text");
                    (h.name.to_ascii_lowercase(), value)
                })
                .collect(),
            body: bytes[len..].to_vec(),
        }
    }

    /// The headers every answer carries, and the ones none carries.
    pub(crate) fn assert_policy(answer: &Read) {
        let want = [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                 connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; \
                 form-action 'none'; require-trusted-types-for 'script'; trusted-types 'none'",
            ),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            ("cross-origin-opener-policy", "same-origin"),
            ("cross-origin-resource-policy", "same-origin"),
            ("cache-control", "no-store"),
        ];
        for (name, value) in want {
            assert_eq!(answer.header(name), Some(value), "{name}");
        }
        for (name, _) in &answer.headers {
            assert!(!name.starts_with("access-control-"), "CORS header {name}");
            assert_ne!(name, "set-cookie");
        }
        if answer.code != 204 {
            assert_eq!(
                answer.header("content-length"),
                Some(answer.body.len().to_string().as_str())
            );
        }
    }

    const ALL: [Refusal; 18] = [
        Refusal::Timeout,
        Refusal::TooLarge,
        Refusal::ShuttingDown,
        Refusal::Starting,
        Refusal::Version,
        Refusal::BadRequest,
        Refusal::Host,
        Refusal::Method(Method::Get),
        Refusal::Method(Method::Post),
        Refusal::Origin,
        Refusal::FetchSite,
        Refusal::Token,
        Refusal::ContentType,
        Refusal::Body,
        Refusal::NotFound,
        Refusal::Ticket,
        Refusal::Busy,
        Refusal::Changed,
    ];

    #[test]
    fn every_refusal_has_its_status_reason_and_policy() {
        let want: [(u16, &str, Extra); 18] = [
            (408, "timeout", None),
            (431, "too_large", None),
            (503, "shutting_down", None),
            (503, "starting", Some(("retry-after", "1"))),
            (505, "version", None),
            (400, "bad_request", None),
            (421, "host", None),
            (405, "method", Some(("allow", "GET"))),
            (405, "method", Some(("allow", "POST"))),
            (403, "origin", None),
            (403, "fetch_site", None),
            (401, "token", Some(("www-authenticate", "Bearer"))),
            (415, "content_type", None),
            (400, "body", None),
            (404, "not_found", None),
            (409, "ticket", None),
            (409, "busy", None),
            (409, "changed", None),
        ];
        for (refusal, (code, reason, extra)) in ALL.into_iter().zip(want) {
            let answer = read(&respond(&Answer::Refused(refusal), None, None, true));
            assert_policy(&answer);
            assert_eq!(answer.header("ttam-run"), None);
            assert_eq!(answer.code, code, "{refusal:?}");
            assert_eq!(answer.body, reason.as_bytes(), "{refusal:?}");
            assert_eq!(
                answer.header("content-type"),
                Some("text/plain; charset=utf-8")
            );
            for name in ["retry-after", "allow", "www-authenticate"] {
                let expected = extra.filter(|(n, _)| *n == name).map(|(_, v)| v);
                assert_eq!(answer.header(name), expected, "{refusal:?} {name}");
            }
        }
    }

    #[test]
    fn content_and_no_content_carry_the_policy() {
        let body = br#"{"id":null}"#;
        let answer = read(&respond(
            &Answer::Ok {
                content_type: "application/json",
                body,
            },
            None,
            None,
            false,
        ));
        assert_policy(&answer);
        assert_eq!(answer.code, 200);
        assert_eq!(answer.header("content-type"), Some("application/json"));
        assert_eq!(answer.header("connection"), None);
        assert_eq!(answer.body, body);

        let answer = read(&respond(&Answer::NoContent, None, None, true));
        assert_policy(&answer);
        assert_eq!(answer.code, 204);
        assert_eq!(answer.header("connection"), Some("close"));
        assert_eq!(answer.header("content-length"), None);
        assert!(answer.body.is_empty());

        let line = b"{\"id\":null}\n";
        let run = "5a".repeat(32);
        let answer = read(&respond(
            &Answer::Snapshot { line, next_ms: 740 },
            Some(&run),
            None,
            false,
        ));
        assert_policy(&answer);
        assert_eq!(answer.code, 200);
        assert_eq!(answer.header("content-type"), Some("application/json"));
        assert_eq!(answer.header("ttam-next-ms"), Some("740"));
        assert_eq!(answer.header("ttam-run"), Some(run.as_str()));
        assert_eq!(answer.header("ttam-waiting"), None);
        assert_eq!(answer.body, line);
    }

    /// What the pass waits for reaches the page whole, whatever its
    /// subject's characters: a header value holds only printable ASCII.
    #[test]
    fn a_pass_that_stands_still_is_told_in_a_header() {
        let subject = "codex:späre ✓ 𝄞 \"q\" \u{7f}";
        let stall = ttam_core::watch::Stall::told(subject, 1_700_000_000_000);
        let told = waiting(&stall);
        for answer in [
            Answer::Snapshot {
                line: b"{}
",
                next_ms: 1,
            },
            Answer::Refused(Refusal::Starting),
        ] {
            let answer = read(&respond(&answer, None, Some(&told), false));
            let header = answer.header("ttam-waiting").unwrap();
            assert!(
                header.bytes().all(|b| b == b' ' || b.is_ascii_graphic()),
                "{header:?}"
            );
            let value: serde_json::Value = serde_json::from_str(header).unwrap();
            assert_eq!(
                value,
                serde_json::json!({ "subject": subject, "since_ms": 1_700_000_000_000_u64 })
            );
        }
    }

    /// A refusal of a request that passed the token check says it is the
    /// run's, so the page can show it.
    #[test]
    fn a_refusal_with_the_mark_carries_it() {
        let run = "5a".repeat(32);
        let answer = read(&respond(
            &Answer::Refused(Refusal::ShuttingDown),
            Some(&run),
            None,
            true,
        ));
        assert_policy(&answer);
        assert_eq!(
            (answer.code, &answer.body[..]),
            (503, &b"shutting_down"[..])
        );
        assert_eq!(answer.header("ttam-run"), Some(run.as_str()));
    }

    /// The page reads a refusal's body as `Refusal` in web/api.schema.json.
    #[test]
    fn every_refusal_is_a_reason_the_page_knows() {
        use ttam_core::wire::schema_check::{Schemas, WEB_API};
        let schemas = Schemas::load();
        for refusal in ALL {
            let body = read(&respond(&Answer::Refused(refusal), None, None, true)).body;
            let body = serde_json::Value::from(String::from_utf8(body).unwrap());
            schemas.assert_valid(WEB_API, Some("Refusal"), &body);
        }
        let unknown = serde_json::Value::from("not_a_reason");
        assert!(
            !schemas
                .errors(WEB_API, Some("Refusal"), &unknown)
                .is_empty()
        );
        assert!(
            Schemas::published()
                .errors(WEB_API, Some("Refusal"), &unknown)
                .is_empty(),
            "a reason the page does not know is still one"
        );
    }
}
