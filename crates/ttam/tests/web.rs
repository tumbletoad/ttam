//! `ttam web` as a browser and other local programs meet it: the real
//! binary, over raw sockets. It starts only where it can keep other users
//! out.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::ops::{Deref, DerefMut};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ttam_core::wire::schema_check;

/// The served files as the server lists them.
#[path = "../src/web/assets.rs"]
#[expect(
    dead_code,
    reason = "each served type is checked against this file's own table"
)]
mod assets;

/// Generous: several test suites share the machine.
const WAIT: Duration = Duration::from_secs(60);

/// A child that is killed and reaped when it is dropped, also when a test
/// panics.
struct Owned(Child);

impl Deref for Owned {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A running `ttam web` and what its link says.
struct Web {
    child: Owned,
    address: SocketAddr,
    token: String,
    /// The fingerprint of the run's mark, which the page keeps from the link.
    fingerprint: String,
    /// The lines printed before the run serves, the link first.
    banner: Vec<String>,
    /// The folder it is isolated in.
    _fixture: tempfile::TempDir,
}

/// `ttam` isolated in `fixture`.
fn ttam(fixture: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ttam"));
    ttam_core::test_support::isolated(&mut command, fixture);
    command
}

impl Web {
    /// `command`, a `ttam web` isolated in `fixture`, once it has printed
    /// its link. The link holds the run's token, so no failure here quotes
    /// what it printed.
    fn start(command: &mut Command, fixture: tempfile::TempDir) -> Self {
        let mut child = Owned(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("ttam web did not start"),
        );
        let out = child.stdout.take().expect("stdout is piped");
        let (sent, banner) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = BufReader::new(out);
            let mut lines = Vec::new();
            while lines.len() < 3 {
                let mut line = String::new();
                if out.read_line(&mut line).is_err() || line.is_empty() {
                    break;
                }
                let last = line == STOP_LINE;
                lines.push(line);
                if last {
                    break;
                }
            }
            let _ = sent.send(lines);
        });
        let banner = banner
            .recv_timeout(WAIT)
            .expect("ttam web printed no banner in time");
        let (address, token, fingerprint) = link(&banner)
            .expect("ttam web's banner is not a link to 127.0.0.1 with a token and a fingerprint");
        Self {
            child,
            address,
            token,
            fingerprint,
            banner,
            _fixture: fixture,
        }
    }

    /// `ttam --demo -i 1 web`.
    fn demo() -> Self {
        let fixture = tempfile::tempdir().unwrap();
        let mut command = ttam(fixture.path());
        command.args(["--demo", "-i", "1", "web"]);
        Self::start(&mut command, fixture)
    }

    fn host(&self) -> String {
        format!("Host: {}", self.address)
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(self.address).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream
    }

    /// The answer to a request of `line` and `headers`, sent whole.
    fn ask(&self, line: &str, headers: &[&str]) -> Answer {
        let mut head = format!("{line}\r\n");
        for header in headers {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut stream = self.connect();
        stream.write_all(head.as_bytes()).unwrap();
        Answer::read(&mut stream)
    }

    /// The page's own request for an API route.
    fn api(&self, path: &str) -> Answer {
        let bearer = format!("Authorization: Bearer {}", self.token);
        let host = self.host();
        self.ask(
            &format!("GET {path} HTTP/1.1"),
            &[&host, "Sec-Fetch-Site: same-origin", &bearer],
        )
    }

    /// The headers of the page's own POST, by name, as its script sends them.
    fn page_post(&self) -> Vec<(&'static str, String)> {
        vec![
            ("Host", self.address.to_string()),
            ("Origin", format!("http://{}", self.address)),
            ("Sec-Fetch-Site", "same-origin".into()),
            ("Authorization", format!("Bearer {}", self.token)),
            ("Content-Type", "application/json".into()),
        ]
    }

    /// A POST of `body` to `path` with `headers` and the body's length.
    fn post_with(&self, path: &str, headers: &[(&str, String)], body: &str) -> Answer {
        let mut head = format!("POST {path} HTTP/1.1\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        let mut stream = self.connect();
        stream.write_all(head.as_bytes()).unwrap();
        Answer::read(&mut stream)
    }

    /// The page's own POST of `body` to `path`.
    fn post(&self, path: &str, body: &serde_json::Value) -> Answer {
        self.post_with(path, &self.page_post(), &body.to_string())
    }
}

const STOP_LINE: &str = "Ctrl-C stops it.\n";

/// The address, token and fingerprint of a banner that starts with the link
/// and ends with the stop line.
fn link(banner: &[String]) -> Option<(SocketAddr, String, String)> {
    let (first, _) = banner.split_first()?;
    if banner.last()? != STOP_LINE {
        return None;
    }
    let link = first
        .strip_prefix("TTAM web: http://")?
        .strip_suffix('\n')?;
    let (address, fragment) = link.split_once("/#token=")?;
    let (token, run) = fragment.split_once("&run=")?;
    let address: SocketAddr = address.parse().ok()?;
    let hex = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    (address.ip() == Ipv4Addr::LOCALHOST && hex(token) && hex(run) && token != run)
        .then(|| (address, token.to_owned(), run.to_owned()))
}

#[derive(Debug)]
struct Answer {
    code: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    /// One whole answer, as a browser reads it: the head, and the body to the
    /// length the head gives.
    fn read(stream: &mut TcpStream) -> Self {
        Self::try_read(stream).unwrap_or_else(|bytes| {
            panic!(
                "closed before a whole answer: {:?}",
                String::from_utf8_lossy(&bytes)
            )
        })
    }

    /// One whole answer, or what came before the server closed or reset the
    /// connection.
    fn try_read(stream: &mut TcpStream) -> Result<Self, Vec<u8>> {
        let mut bytes = Vec::new();
        let mut chunk = [0; 64 * 1024];
        loop {
            if let Some(answer) = Self::parse(&bytes).filter(Self::whole) {
                return Ok(answer);
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return Err(bytes),
                Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            }
        }
    }

    fn whole(&self) -> bool {
        self.header("content-length")
            .is_none_or(|length| self.body.len() >= length.parse().unwrap())
    }

    /// Whether the server closed the connection after the answer before,
    /// without another byte.
    fn closed_after(stream: &mut TcpStream) -> bool {
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).is_ok() && rest.is_empty()
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut response = httparse::Response::new(&mut headers);
        let httparse::Status::Complete(length) = response.parse(bytes).ok()? else {
            return None;
        };
        Some(Self {
            code: response.code.unwrap(),
            headers: response
                .headers
                .iter()
                .map(|h| {
                    let value = String::from_utf8(h.value.to_vec()).unwrap();
                    (h.name.to_ascii_lowercase(), value)
                })
                .collect(),
            body: bytes[length..].to_vec(),
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        let mut values = self.headers.iter().filter(|(n, _)| n == name);
        let value = values.next().map(|(_, v)| v.as_str());
        assert!(values.next().is_none(), "{name} twice");
        value
    }

    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// The headers that keep the page from being framed, sniffed, cached or
    /// read by another origin, which every answer carries.
    fn assert_policy(&self) {
        for (name, value) in [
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
        ] {
            assert_eq!(self.header(name), Some(value), "{name} on {}", self.code);
        }
        for (name, _) in &self.headers {
            assert!(!name.starts_with("access-control-"), "{name}");
        }
    }
}

fn served(path: &str) -> &'static str {
    let file = assets::FILES.iter().find(|file| file.path == path).unwrap();
    std::str::from_utf8(file.body).unwrap()
}

/// The quoted values that follow each `start` in `text`.
fn quoted<'a>(text: &'a str, start: &str) -> Vec<&'a str> {
    text.split(start)
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect()
}

/// `text` without its `/* */` comments, where the page's types name modules
/// that are never fetched, as `import("./wire.js")`.
fn code(text: &str) -> String {
    let mut code = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("/*") {
        code.push_str(before);
        rest = after.split_once("*/").map_or("", |(_, after)| after);
    }
    code.push_str(rest);
    code
}

/// What one served file makes the browser fetch: the page's `src` and
/// `href`, and the modules a module imports or exports from.
fn fetches(path: &str) -> Vec<String> {
    let text = served(path);
    if path == "/" {
        let mut found = quoted(text, " src=\"");
        found.extend(quoted(text, " href=\""));
        return found.into_iter().map(str::to_owned).collect();
    }
    if !path.ends_with(".js") {
        return Vec::new();
    }
    let code = code(text);
    assert!(
        !code.contains("import("),
        "{path} imports a module at run time, which this walk cannot follow"
    );
    code.lines()
        .filter(|line| {
            line.starts_with("import ")
                || (line.starts_with("export ") && line.contains(" from \""))
        })
        .map(|line| {
            let module = quoted(line, "\"").into_iter().next().unwrap_or_default();
            let name = module.strip_prefix("./").unwrap_or_else(|| {
                panic!("{path} imports {module:?}: only a module of web/ is served")
            });
            format!("/{name}")
        })
        .collect()
}

#[test]
fn every_file_the_page_fetches_is_served_and_every_served_file_is_fetched() {
    let mut fetched = std::collections::BTreeSet::from(["/".to_owned()]);
    let mut next = vec!["/".to_owned()];
    while let Some(path) = next.pop() {
        for found in fetches(&path) {
            // The server writes the theme; it is no file of web/.
            if found != "/theme.css" && fetched.insert(found.clone()) {
                assert!(
                    assets::FILES.iter().any(|file| file.path == found),
                    "{path} fetches {found}, which is not served"
                );
                next.push(found);
            }
        }
    }
    let served: std::collections::BTreeSet<String> = assets::FILES
        .iter()
        .map(|file| file.path.to_owned())
        .collect();
    assert_eq!(served, fetched, "a served file that nothing fetches");
    assert_eq!(served.len(), assets::FILES.len(), "a path served twice");
}

/// The Content-Type a browser needs for each kind of file: under `nosniff` it
/// runs a module, applies a style sheet or shows an image only of its type.
fn content_type_of(path: &str) -> &'static str {
    let kinds = [
        (".js", "text/javascript; charset=utf-8"),
        (".css", "text/css; charset=utf-8"),
        (".svg", "image/svg+xml"),
    ];
    if path == "/" {
        return "text/html; charset=utf-8";
    }
    kinds
        .into_iter()
        .find(|(end, _)| path.ends_with(end))
        .map(|(_, content_type)| content_type)
        .unwrap_or_else(|| panic!("{path} is of no kind the page uses"))
}

#[test]
fn every_answer_has_the_policy_and_each_file_its_type() {
    let web = Web::demo();
    let host = web.host();
    let get = |path: &str| web.ask(&format!("GET {path} HTTP/1.1"), &[&host]);
    for file in assets::FILES {
        let answer = get(file.path);
        answer.assert_policy();
        assert_eq!(answer.code, 200, "{}", file.path);
        assert_eq!(
            answer.header("content-type"),
            Some(content_type_of(file.path)),
            "{}",
            file.path
        );
        assert_eq!(answer.body, file.body, "{}", file.path);
    }
    for (path, code, content_type) in [
        ("/theme.css", 200, Some(content_type_of("/theme.css"))),
        ("/favicon.ico", 204, None),
        ("/nope", 404, Some("text/plain; charset=utf-8")),
        ("/api/setup", 401, Some("text/plain; charset=utf-8")),
    ] {
        let answer = get(path);
        answer.assert_policy();
        assert_eq!(answer.code, code, "{path}");
        assert_eq!(answer.header("content-type"), content_type, "{path}");
    }
    let theme = String::from_utf8(get("/theme.css").body).unwrap();
    assert!(theme.contains("prefers-color-scheme"), "{theme}");
    // The page's own styles colour only with the theme's roles.
    let used: std::collections::BTreeSet<&str> = assets::FILES
        .iter()
        .filter(|file| file.path.ends_with(".css"))
        .flat_map(|file| served(file.path).split("var(").skip(1))
        .map(|rest| rest.split(')').next().unwrap())
        .collect();
    assert!(!used.is_empty());
    for name in used {
        assert!(
            theme.contains(&format!("{name}:")),
            "/theme.css has no {name}"
        );
    }
    let foreign = web.ask("GET / HTTP/1.1", &["Host: evil.test"]);
    foreign.assert_policy();
    assert_eq!((foreign.code, &foreign.body[..]), (421, &b"host"[..]));
}

#[test]
fn the_setup_names_this_build_its_providers_and_the_demo_home() {
    let web = Web::demo();
    let answer = web.api("/api/setup");
    answer.assert_policy();
    assert_eq!(answer.code, 200);
    assert_eq!(answer.header("content-type"), Some(assets::JSON));
    let setup = answer.json();
    let schemas = schema_check::Schemas::load();
    schemas.assert_valid(schema_check::WEB_API, Some("Setup"), &setup);
    assert_eq!(setup["hello"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(setup["demo"], true);
    assert_eq!(setup["home"], "/home/demo");
    assert_eq!(setup["interval_ms"], 1000);
    let providers: Vec<&str> = setup["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    // The page reads a provider's usage switch by its ID: each listed
    // provider has one. The parsed switches come sorted by name.
    let switches: Vec<&str> = setup["live_usage"]["enabled"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let mut sorted = providers.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, switches);
    assert_eq!(providers[..3], ["claude", "codex", "antigravity"]);
}

/// The run's mark comes only with answers to the token: the printed link
/// carries its fingerprint, and no answer to a request without the token
/// holds it, so a program that has only the link cannot answer as the run.
/// The page's own tests check that the fingerprint is the mark's SHA-256.
#[test]
fn the_run_mark_comes_only_with_the_token() {
    let web = Web::demo();
    let other = Web::demo();
    let run = |web: &Web| {
        let setup = web.api("/api/setup");
        assert_eq!(setup.code, 200);
        assert!(setup.json().get("run").is_none(), "the mark is a header");
        setup.header("ttam-run").unwrap().to_owned()
    };
    let (mark, other_mark) = (run(&web), run(&other));
    assert!(
        mark.len() == 64 && mark.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "64 lowercase hex digits"
    );
    assert_ne!(mark, other_mark, "each run its own");
    assert_ne!(mark, web.token, "the mark is no token");
    assert_ne!(mark, web.fingerprint, "the link holds no mark");
    assert_eq!(run(&web), mark, "one mark for the whole run");
    for _ in 0..2 {
        let answer = web.api("/api/snapshot");
        assert_eq!(answer.code, 200);
        assert_eq!(answer.header("ttam-run"), Some(mark.as_str()));
    }
    let host = web.host();
    let wrong = format!("Authorization: Bearer {}", "0".repeat(64));
    let unauthenticated = [
        web.ask("GET /api/setup HTTP/1.1", &[&host]),
        web.ask("GET /api/snapshot HTTP/1.1", &[&host, &wrong]),
        web.ask("GET / HTTP/1.1", &[&host]),
        web.ask("GET /app.js HTTP/1.1", &[&host]),
        web.ask("GET /api/setup HTTP/1.1", &["Host: localhost"]),
    ];
    for answer in unauthenticated {
        let all = format!(
            "{:?}{}",
            answer.headers,
            String::from_utf8_lossy(&answer.body)
        );
        assert!(
            !all.contains(&mark),
            "the mark in an answer of {}",
            answer.code
        );
    }
}

/// Pages that ask within an interval share a pass, and no pass runs while
/// none asks.
#[test]
fn two_pages_300_ms_apart_share_a_pass_and_an_idle_server_runs_none() {
    let web = Web::demo();
    let schemas = schema_check::Schemas::load();
    let snapshot = || {
        let answer = web.api("/api/snapshot");
        answer.assert_policy();
        assert_eq!(
            answer.code,
            200,
            "{:?}",
            String::from_utf8_lossy(&answer.body)
        );
        assert_eq!(answer.header("content-type"), Some(assets::JSON));
        let line = answer.json();
        schemas.assert_valid(schema_check::LINES, Some("SnapshotLine"), &line);
        assert!(line["id"].is_null());
        let next: u64 = answer.header("ttam-next-ms").unwrap().parse().unwrap();
        assert!(next <= 1000, "{next}");
        (line["snapshot"]["generation"].as_u64().unwrap(), next)
    };
    let (first, next) = snapshot();
    std::thread::sleep(Duration::from_millis(300));
    let (second, sooner) = snapshot();
    assert_eq!(second, first, "one pass");
    assert!(sooner < next, "{sooner} after {next}: one phase");
    std::thread::sleep(Duration::from_secs(5));
    let (third, _) = snapshot();
    assert_eq!(third, first + 1, "no pass while none asked");
}

/// A client that sends a byte a second gets 408 when its five seconds are
/// up; one that sends nothing gets no byte at all.
#[test]
fn a_slow_head_times_out_and_silence_is_closed_without_a_byte() {
    let web = Web::demo();
    let silent = {
        let stream = web.connect();
        std::thread::spawn(move || {
            let began = Instant::now();
            let mut bytes = Vec::new();
            let _ = (&stream).read_to_end(&mut bytes);
            (bytes, began.elapsed())
        })
    };
    let mut slow = web.connect();
    let mut writer = slow.try_clone().unwrap();
    let began = Instant::now();
    std::thread::spawn(move || {
        for byte in b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n" {
            if writer.write_all(&[*byte]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    let answer = Answer::read(&mut slow);
    let took = began.elapsed();
    answer.assert_policy();
    assert_eq!((answer.code, &answer.body[..]), (408, &b"timeout"[..]));
    assert!(took >= Duration::from_millis(4_500), "{took:?}");
    assert!(took < Duration::from_secs(8), "{took:?}");
    let (bytes, took) = silent.join().unwrap();
    assert!(bytes.is_empty(), "{:?}", String::from_utf8_lossy(&bytes));
    assert!(took >= Duration::from_millis(4_500), "{took:?}");
}

/// The page sends its next request on the connection its last answer came
/// on. An answer that passed leaves the connection open; a refusal and a
/// request that asks to close end it; an idle connection is closed without a
/// byte when its five seconds are up.
#[test]
fn a_connection_carries_requests_until_a_refusal_a_close_or_five_idle_seconds() {
    let web = Web::demo();
    let host = web.host();
    let bearer = format!("Authorization: Bearer {}", web.token);
    let get = |path: &str, extra: &str| {
        format!(
            "GET {path} HTTP/1.1\r\n{host}\r\nSec-Fetch-Site: same-origin\r\n{bearer}\r\n{extra}\r\n"
        )
    };
    let connection =
        |answer: &Answer| (answer.code, answer.header("connection").map(str::to_owned));
    let close = Some("close".to_owned());

    let mut stream = web.connect();
    for path in [
        "/",
        "/app.js",
        "/api/setup",
        "/api/snapshot",
        "/api/snapshot",
    ] {
        stream.write_all(get(path, "").as_bytes()).unwrap();
        assert_eq!(
            connection(&Answer::read(&mut stream)),
            (200, None),
            "{path}"
        );
    }
    stream.write_all(get("/nope", "").as_bytes()).unwrap();
    assert_eq!(connection(&Answer::read(&mut stream)), (404, close.clone()));
    assert!(Answer::closed_after(&mut stream), "open after a refusal");

    let mut asks = web.connect();
    asks.write_all(get("/app.js", "Connection: close\r\n").as_bytes())
        .unwrap();
    assert_eq!(connection(&Answer::read(&mut asks)), (200, close));
    assert!(
        Answer::closed_after(&mut asks),
        "open after a close was asked"
    );

    let mut idle = web.connect();
    idle.write_all(get("/app.css", "").as_bytes()).unwrap();
    assert_eq!(connection(&Answer::read(&mut idle)), (200, None));
    let began = Instant::now();
    assert!(
        Answer::closed_after(&mut idle),
        "a byte on an idle connection"
    );
    let took = began.elapsed();
    assert!(took >= Duration::from_millis(4_500), "{took:?}");
    assert!(took < Duration::from_secs(8), "{took:?}");
}

/// The 17th open connection is closed without a byte, and a connection
/// that comes after a slot frees is served at once.
#[test]
fn the_17th_open_connection_is_closed_until_a_slot_frees() {
    let web = Web::demo();
    let mut held: Vec<TcpStream> = (0..16)
        .map(|_| {
            let mut stream = web.connect();
            stream
                .write_all(
                    b"GET / HTTP/1.1
",
                )
                .unwrap();
            stream
        })
        .collect();
    let head = format!(
        "GET / HTTP/1.1
{}

",
        web.host()
    );
    let mut excess = web.connect();
    let mut bytes = Vec::new();
    let _ = excess
        .write_all(head.as_bytes())
        .and_then(|()| excess.read_to_end(&mut bytes).map(drop));
    assert!(bytes.is_empty(), "{:?}", String::from_utf8_lossy(&bytes));
    let began = Instant::now();
    let mut freed = held.pop().unwrap();
    freed.shutdown(Shutdown::Write).unwrap();
    assert_eq!(Answer::read(&mut freed).code, 408);
    // The server counts the slot free only after it has closed the socket,
    // so the first connections may still be closed.
    let answer = loop {
        let mut stream = web.connect();
        let read = stream.write_all(head.as_bytes()).ok();
        if let Some(Ok(answer)) = read.map(|()| Answer::try_read(&mut stream)) {
            break answer;
        }
        let took = began.elapsed();
        assert!(took < Duration::from_secs(1), "closed for {took:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(answer.code, 200);
    drop(held);
}

#[test]
fn a_head_of_16385_bytes_is_too_large() {
    let web = Web::demo();
    let start = format!("GET / HTTP/1.1\r\n{}\r\nX-Pad: ", web.host());
    let pad = 16_385 - start.len() - "\r\n\r\n".len();
    let head = format!("{start}{}\r\n\r\n", "a".repeat(pad));
    assert_eq!(head.len(), 16_385);
    let mut stream = web.connect();
    stream.write_all(head.as_bytes()).unwrap();
    let answer = Answer::read(&mut stream);
    answer.assert_policy();
    assert_eq!((answer.code, &answer.body[..]), (431, &b"too_large"[..]));
}

/// No route but the end routes takes a POST: one with a body, as a page's
/// `fetch` sends it, cannot be read and is a bad request, and one without is
/// the wrong method, before any token is looked at.
#[test]
fn a_post_to_any_other_route_is_refused() {
    let web = Web::demo();
    let host = web.host();
    let origin = format!("Origin: http://{}", web.address);
    let bearer = format!("Authorization: Bearer {}", web.token);
    let mut paths = vec!["/theme.css", "/favicon.ico", "/api/setup", "/api/snapshot"];
    paths.extend(assets::FILES.iter().map(|file| file.path));
    paths.extend(["/nope", "/api/nope", "/api/end", "/api/end/nope"]);
    for path in paths {
        let line = format!("POST {path} HTTP/1.1");
        let page = [
            host.as_str(),
            &origin,
            "Sec-Fetch-Site: same-origin",
            &bearer,
            "Content-Type: application/json",
        ];
        let mut stream = web.connect();
        let mut head = format!("{line}\r\n");
        for header in page.iter().chain(&["Content-Length: 2"]) {
            head.push_str(header);
            head.push_str("\r\n");
        }
        head.push_str("\r\n{}");
        stream.write_all(head.as_bytes()).unwrap();
        let answer = Answer::read(&mut stream);
        answer.assert_policy();
        assert_eq!(
            (answer.code, &answer.body[..]),
            (400, &b"bad_request"[..]),
            "{path} with a body"
        );
        assert_eq!(answer.header("ttam-run"), None, "{path}");

        for headers in [&page[..], &[host.as_str()][..]] {
            let answer = web.ask(&line, headers);
            answer.assert_policy();
            assert_eq!(
                (answer.code, &answer.body[..]),
                (405, &b"method"[..]),
                "{path} without a body"
            );
            assert_eq!(answer.header("allow"), Some("GET"), "{path}");
            assert_eq!(answer.header("ttam-run"), None, "{path}");
        }
    }
}

#[test]
fn options_web_does_not_take_exit_with_code_2() {
    for args in [
        &["web", "--once"][..],
        &["web", "--json"],
        &["--plain", "web"],
        &["web", "--theme", "dark"],
        &["web", "--demo", "--live-usage"],
        &["web", "--demo", "--actions"],
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let output = ttam(tmp.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: no link");
    }
}

#[test]
fn web_is_a_documented_command_whose_link_can_end_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let output = ttam(tmp.path()).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let all = help(&["--help"]);
    assert!(
        all.lines()
            .any(|line| line.trim_start().starts_with("web ") && line.contains("browser")),
        "{all}"
    );
    let own = help(&["web", "--help"])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for fact in [
        "127.0.0.1",
        "token",
        "end a session's process after confirmation",
        "whoever holds the link can end sessions",
        "cannot change a setting",
        "elevated",
        "Ctrl-C stops it",
        "Linux, macOS and Windows",
    ] {
        assert!(own.contains(fact), "{fact}: {own}");
    }
    for refused in ["--once", "--json", "--plain", "--theme", "--actions"] {
        assert!(!own.contains(refused), "{refused}: {own}");
    }
}

const END_ROUTES: [&str; 2] = ["/api/end/offer", "/api/end/confirm"];

/// What the run prints before it serves: the link, what the link can do,
/// and how to stop it.
#[test]
fn the_banner_says_the_link_can_end_sessions() {
    assert_eq!(
        Web::demo().banner[1..],
        [
            "This page can end sessions. Keep the link private.\n",
            STOP_LINE
        ]
    );
}

/// The end routes take only a POST, and read its body.
#[test]
fn the_end_routes_take_a_post() {
    let web = Web::demo();
    for path in END_ROUTES {
        let got = web.api(path);
        got.assert_policy();
        assert_eq!((got.code, &got.body[..]), (405, &b"method"[..]), "{path}");
        assert_eq!(got.header("allow"), Some("POST"), "{path}");
        let posted = web.post(path, &serde_json::json!({}));
        posted.assert_policy();
        // Read by the route: the body lacks what it needs.
        assert_eq!(
            (posted.code, &posted.body[..]),
            (400, &b"body"[..]),
            "{path}"
        );
    }
}

/// The demo answers an offer with the terminal's facts and a ticket, or its
/// refusal, and a confirm with the demo's outcome: nothing is ended. Every
/// answer of the routes carries the run's mark, and standard error says
/// what the page did.
#[test]
fn the_demo_offers_and_confirms_and_ends_nothing() {
    let mut web = Web::demo();
    let schemas = schema_check::Schemas::load();
    let mark = web.api("/api/setup").header("ttam-run").unwrap().to_owned();
    let snapshot = web.api("/api/snapshot").json();
    let (mut offers, mut refused) = (Vec::new(), Vec::new());
    for agent in snapshot["snapshot"]["agents"].as_array().unwrap() {
        let ask = serde_json::json!({
            "row_id": agent["row_id"],
            "owner": agent["owner"],
            "force": false,
        });
        schemas.assert_valid(schema_check::WEB_API, Some("EndAsk"), &ask);
        let answer = web.post("/api/end/offer", &ask);
        answer.assert_policy();
        assert_eq!(
            answer.code,
            200,
            "{}",
            String::from_utf8_lossy(&answer.body)
        );
        assert_eq!(answer.header("content-type"), Some(assets::JSON));
        assert_eq!(answer.header("ttam-run"), Some(mark.as_str()));
        let body = answer.json();
        schemas.assert_valid(schema_check::WEB_API, Some("EndOfferAnswer"), &body);
        if body.get("ticket").is_some() {
            offers.push(body);
        } else {
            refused.push(body);
        }
    }
    assert!(
        !refused.is_empty(),
        "the demo has a row the terminal refuses"
    );
    let offer = offers
        .first()
        .expect("the demo has a row the terminal ends");
    assert_eq!(offer["demo"], true);
    assert!(!offer["facts"].as_array().unwrap().is_empty());
    let confirm = serde_json::json!({ "ticket": offer["ticket"] });
    let answer = web.post("/api/end/confirm", &confirm);
    answer.assert_policy();
    assert_eq!(answer.header("ttam-run"), Some(mark.as_str()));
    let outcome = answer.json();
    schemas.assert_valid(schema_check::WEB_API, Some("EndOutcome"), &outcome);
    assert_eq!(
        outcome,
        serde_json::json!({
            "ok": false,
            "brief": "demo data: nothing was killed",
            "text": "demo data: nothing was killed",
        })
    );
    let replay = web.post("/api/end/confirm", &confirm);
    replay.assert_policy();
    assert_eq!((replay.code, &replay.body[..]), (409, &b"ticket"[..]));
    assert_eq!(replay.header("ttam-run"), Some(mark.as_str()));

    // A thread of the run writes the line after the answer.
    let stderr = BufReader::new(web.child.stderr.take().unwrap());
    let (lines, said) = mpsc::channel();
    let reading = std::thread::spawn(move || {
        for line in stderr.lines() {
            let _ = lines.send(line.unwrap());
        }
    });
    assert_eq!(
        said.recv_timeout(WAIT).unwrap(),
        "ttam web: demo data: nothing was killed"
    );
    let _ = web.child.kill();
    let _ = web.child.wait();
    reading.join().unwrap();
    assert_eq!(said.try_iter().collect::<Vec<_>>(), Vec::<String>::new());
}

/// An end route takes only the page's own POST: with the token, its own
/// `Origin` and a JSON body. An answer carries the run's mark exactly when
/// the request showed the token, whatever is refused after that check.
#[test]
fn a_post_to_an_end_route_needs_the_token_the_origin_and_json() {
    let web = Web::demo();
    let page = web.page_post();
    let mark = web.api("/api/setup").header("ttam-run").unwrap().to_owned();
    let without = |name: &str| -> Vec<(&str, String)> {
        page.iter().filter(|(n, _)| *n != name).cloned().collect()
    };
    let with = |name: &'static str, value: &str| -> Vec<(&str, String)> {
        let mut headers = without(name);
        headers.push((name, value.to_owned()));
        headers
    };
    let cases = [
        (without("Authorization"), 401, "token"),
        (
            with("Authorization", &format!("Bearer {}", "0".repeat(64))),
            401,
            "token",
        ),
        (without("Origin"), 403, "origin"),
        (with("Origin", "http://localhost"), 403, "origin"),
        (with("Origin", "null"), 403, "origin"),
    ];
    let shown = [
        (
            with("Content-Type", "text/plain"),
            "{}".to_owned(),
            415,
            "content_type",
        ),
        (
            with("Content-Type", "application/x-www-form-urlencoded"),
            "{}".to_owned(),
            415,
            "content_type",
        ),
        (page.clone(), " ".repeat(1025), 400, "body"),
        (page.clone(), "[]".to_owned(), 400, "body"),
    ];
    for path in END_ROUTES {
        // No message quotes the headers, which hold the token.
        for (case, (headers, code, reason)) in cases.iter().enumerate() {
            let answer = web.post_with(path, headers, "{}");
            answer.assert_policy();
            assert_eq!(
                (answer.code, &answer.body[..]),
                (*code, reason.as_bytes()),
                "{path}, case {case}"
            );
            assert_eq!(answer.header("ttam-run"), None, "{path}, case {case}");
        }
        for (case, (headers, body, code, reason)) in shown.iter().enumerate() {
            let answer = web.post_with(path, headers, body);
            answer.assert_policy();
            assert_eq!(
                (answer.code, &answer.body[..]),
                (*code, reason.as_bytes()),
                "{path}, after the token, case {case}"
            );
            assert_eq!(
                answer.header("ttam-run"),
                Some(mark.as_str()),
                "{path}, after the token, case {case}"
            );
        }
    }
    // A body shorter than its length is refused at the head's deadline.
    let mut head = format!("POST {} HTTP/1.1\r\n", END_ROUTES[1]);
    for (name, value) in &page {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Content-Length: 40\r\n\r\n{}");
    let mut stream = web.connect();
    stream.write_all(head.as_bytes()).unwrap();
    let late = Answer::read(&mut stream);
    assert_eq!((late.code, &late.body[..]), (408, &b"timeout"[..]));
    assert_eq!(late.header("ttam-run"), Some(mark.as_str()));
}

/// The start check passes for this user's own connection, and the
/// connections of this user raise no refusal.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn this_users_connections_pass_the_owner_check() {
    let mut web = Web::demo();
    assert_eq!(web.ask("GET / HTTP/1.1", &[&web.host()]).code, 200);
    let mut stderr = web.child.stderr.take().unwrap();
    let _ = web.child.kill();
    let _ = web.child.wait();
    let mut text = String::new();
    stderr.read_to_string(&mut text).unwrap();
    assert_eq!(text, "");
}

#[cfg(unix)]
fn terminate(child: &Child) {
    // SAFETY: kill takes a PID and a signal number.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
}

#[cfg(unix)]
fn exits(child: &mut Child) -> (Duration, Option<i32>) {
    let began = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return (began.elapsed(), status.code());
        }
        assert!(began.elapsed() < WAIT, "ttam did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// SIGTERM ends it with code 0 within a second, also with a head half sent
/// and an answer nobody reads. A request whose head comes after the signal
/// still gets an answer, and the port is closed after the end.
#[cfg(unix)]
#[test]
fn sigterm_ends_web_with_code_0_and_closes_the_port() {
    let mut web = Web::demo();
    let mut half = web.connect();
    half.write_all(b"GET /api/snapshot HTTP/1.1\r\nHo").unwrap();
    let mut unread = web.connect();
    let bearer = format!("Authorization: Bearer {}", web.token);
    let head = format!(
        "GET /api/snapshot HTTP/1.1\r\n{}\r\n{bearer}\r\n\r\n",
        web.host()
    );
    unread.write_all(head.as_bytes()).unwrap();
    let mut late = web.connect();
    std::thread::sleep(Duration::from_millis(300));
    terminate(&web.child);
    // Well inside the quarter second the end waits for open connections.
    std::thread::sleep(Duration::from_millis(50));
    late.write_all(head.as_bytes()).unwrap();
    let answer = Answer::read(&mut late);
    assert!(
        answer.code == 200 || (answer.code, &answer.body[..]) == (503, &b"shutting_down"[..]),
        "{} {:?}",
        answer.code,
        String::from_utf8_lossy(&answer.body)
    );
    let (took, code) = exits(&mut web.child);
    assert_eq!(code, Some(0));
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(
        TcpStream::connect(web.address).is_err(),
        "the port is closed"
    );
}

/// A snapshot starts the account query that is due, and SIGTERM ends the
/// query's process with ttam.
#[cfg(unix)]
#[test]
fn sigterm_ends_the_account_query_that_a_snapshot_started() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("query.pid");
    let script = tmp.path().join("codex");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec /bin/sleep 30\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let home = tmp.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"synthetic","account_id":"synthetic"}}"#,
    )
    .unwrap();
    let config = tmp.path().join("config.toml");
    std::fs::write(&config, "").unwrap();
    let mut command = ttam(tmp.path());
    command
        .args(["-i", "1", "web", "--config"])
        .arg(&config)
        .arg("--binary")
        .arg(format!("claude={}", tmp.path().join("missing").display()))
        .arg("--binary")
        .arg(format!("codex={}", script.display()))
        .arg("--home")
        .arg(format!("codex:synthetic={}", home.display()));
    let mut web = Web::start(&mut command, tmp);
    let answer = web.api("/api/snapshot");
    assert_eq!(
        answer.code,
        200,
        "{:?}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(answer.json()["usage"], "live");
    let began = Instant::now();
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
        {
            break pid;
        }
        assert!(began.elapsed() < WAIT, "the query did not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    terminate(&web.child);
    let (took, code) = exits(&mut web.child);
    assert_eq!(code, Some(0));
    assert!(took < Duration::from_millis(1_500), "{took:?}");
    let gone = Instant::now();
    // SAFETY: signal 0 only asks whether the process exists.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(
            gone.elapsed() < Duration::from_secs(5),
            "the query outlived ttam"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
