//! The listener: one thread accepts, and a thread per connection reads its
//! requests one at a time and answers each. A connection stays open after an
//! answer that passed, for the page's next request: Chromium on Windows
//! connects from a random local port, and a connect whose port meets one of
//! this server's TIME_WAIT entries fails (docs/design.md, "Connections").
//! The accept thread never waits on a client: a connection past the open ones
//! it serves is closed without a byte, and the page asks again.

use super::act::Desk;
use super::assets::{self, Asset};
use super::gate::{self, Admission, Decision, Facts, Received, Site};
use super::head::{MAX_HEAD, Scan, scan};
use super::hub::Hub;
use super::peer::{Owners, Peer};
use super::respond::{self, Answer, Method, Refusal, respond};
use std::convert::Infallible;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use ttam_core::watch::{STILL, Watch};

/// How long a client has for its whole head, from accept or from the answer
/// before on the connection: also how long an idle connection stays open.
const HEAD_TIME: Duration = Duration::from_secs(5);
/// How long one answer may take to be written.
const WRITE_TIME: Duration = Duration::from_secs(10);
/// What one send offers of `unsent`. On macOS a send's timeout starts again
/// whenever the peer takes data and the free room reaches the socket's send
/// low-water mark, 2048 bytes by default, so a larger send to a client that
/// reads a little at a time could outlast its time; a send of at most that
/// much waits for room once. Elsewhere the timeout bounds the whole send.
fn offered(unsent: &[u8]) -> &[u8] {
    #[cfg(target_os = "macos")]
    {
        &unsent[..unsent.len().min(2048)]
    }
    #[cfg(not(target_os = "macos"))]
    {
        unsent
    }
}
/// After an answer, what the client still sends is read and dropped, to its
/// end, up to this many bytes or for this long: a socket closed with unread
/// input is reset, and a reset can lose the answer before the client reads
/// it.
const DRAIN_BYTES: usize = 64 * 1024;
const DRAIN_TIME: Duration = Duration::from_millis(200);
/// An accept that fails, as when the process has no descriptor left, fails
/// again at once: the loop waits this long before it tries again.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);
/// When a page asks again after a snapshot answered while the pass stands
/// still: as soon as after `starting`.
const STILL_RETRY: Duration = Duration::from_secs(1);
/// The most connections taken in one batch, so that a flood of them cannot
/// hold the accept thread before it checks any. Only Windows gains from a
/// batch, which shares one copy of the connection table: elsewhere each
/// connection is checked as it is accepted, with no descriptor held for a
/// connection that waits behind it.
#[cfg(windows)]
const MAX_BATCH: usize = 64;
#[cfg(not(windows))]
const MAX_BATCH: usize = 1;

/// What a path serves.
#[derive(Clone, Copy)]
enum Route {
    File(&'static Asset),
    Theme,
    Favicon,
    Setup,
    Snapshot,
    Offer,
    Confirm,
}

impl gate::Route for Route {
    fn method(&self) -> Method {
        match self {
            Route::Offer | Route::Confirm => Method::Post,
            _ => Method::Get,
        }
    }
}

/// What a path serves. Every path is in the gate's canonical form.
fn route(path: &str) -> Option<Route> {
    match path {
        "/theme.css" => Some(Route::Theme),
        "/favicon.ico" => Some(Route::Favicon),
        "/api/setup" => Some(Route::Setup),
        "/api/snapshot" => Some(Route::Snapshot),
        "/api/end/offer" => Some(Route::Offer),
        "/api/end/confirm" => Some(Route::Confirm),
        path => assets::FILES
            .iter()
            .find(|file| file.path == path)
            .map(Route::File),
    }
}

pub(crate) struct Server {
    site: Site,
    hub: Arc<Hub>,
    setup: Vec<u8>,
    /// The run's mark, which every answer to a request that passed the token
    /// check carries.
    run: String,
    /// Where the page's offers and confirms go.
    desk: Desk,
    theme: Vec<u8>,
    /// The end's stop flag.
    stop: Arc<AtomicBool>,
    /// What the pass thread reads now.
    watch: Arc<Watch>,
    open: AtomicUsize,
    /// Whether a connection was refused for its owner, which standard error
    /// says once.
    refused: AtomicBool,
}

impl Server {
    pub(crate) fn new(
        site: Site,
        hub: Arc<Hub>,
        setup: Vec<u8>,
        run: String,
        desk: Desk,
        stop: Arc<AtomicBool>,
        watch: Arc<Watch>,
    ) -> Self {
        Self {
            site,
            hub,
            setup,
            run,
            desk,
            theme: crate::ui::web_theme_css().into_bytes(),
            stop,
            watch,
            open: AtomicUsize::new(0),
            refused: AtomicBool::new(false),
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Accept connections until a connection finds stop set, each served on
    /// a thread of its own that holds `alive` until it ends.
    pub(crate) fn accept(
        self: Arc<Self>,
        listener: TcpListener,
        alive: mpsc::Sender<Infallible>,
        owners: &mut Owners,
    ) {
        let Ok(local) = listener.local_addr() else {
            return;
        };
        let mut waiting = Vec::with_capacity(MAX_BATCH);
        while !self.stopping() {
            match listener.accept() {
                Ok((stream, peer)) => waiting.push((stream, peer, Instant::now())),
                Err(_) => {
                    std::thread::sleep(ACCEPT_RETRY);
                    continue;
                }
            }
            #[cfg(windows)]
            take_waiting(&listener, &mut waiting);
            // Made after every connection of the batch was accepted, so the
            // owners it reads hold each of them: one that came later waits
            // for the next batch.
            let mut batch = owners.batch();
            for (stream, peer, accepted) in waiting.drain(..) {
                let owner = |stream: &TcpStream| batch.check(stream, peer, local);
                if !self.admit(stream, accepted, &alive, owner) {
                    return;
                }
            }
        }
    }

    /// Serve or close one accepted connection, or leave the accept loop:
    /// whether it goes on.
    fn admit(
        self: &Arc<Self>,
        stream: TcpStream,
        accepted: Instant,
        alive: &mpsc::Sender<Infallible>,
        owner: impl FnOnce(&TcpStream) -> Peer,
    ) -> bool {
        let open = self.open.load(Ordering::SeqCst);
        // The owner is looked up by the four addresses alone. That is
        // enough: a client reads only through a socket it still holds, no
        // other socket can have those addresses while it does, and once it
        // lets go nothing sent on this stream can reach it.
        match gate::admit(self.stopping(), open, || owner(&stream)) {
            Admission::EndLoop => return false,
            Admission::NotOurs => self.refused_for_its_owner(),
            Admission::Full => {}
            Admission::Read => {
                let connection = Connection::open(self);
                let alive = alive.clone();
                let _ = std::thread::Builder::new()
                    .name("ttam-web-connection".into())
                    .spawn(move || {
                        connection.serve(stream, accepted);
                        drop(alive);
                    });
            }
        }
        true
    }

    fn refused_for_its_owner(&self) {
        if !self.refused.swap(true, Ordering::SeqCst) {
            let _ = writeln!(
                io::stderr(),
                "ttam: refused a connection whose socket is not this user's"
            );
        }
    }
}

/// Add to `waiting` the connections that wait to be accepted already, up to
/// [`MAX_BATCH`], without waiting for more.
#[cfg(windows)]
fn take_waiting(
    listener: &TcpListener,
    waiting: &mut Vec<(TcpStream, std::net::SocketAddr, Instant)>,
) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    while waiting.len() < MAX_BATCH {
        let Ok((stream, peer)) = listener.accept() else {
            break;
        };
        let accepted = Instant::now();
        // On Windows a socket accepted from a non-blocking listener is
        // non-blocking too, and its reads and writes need their timeouts.
        if stream.set_nonblocking(false).is_ok() {
            waiting.push((stream, peer, accepted));
        }
    }
    let _ = listener.set_nonblocking(false);
}

/// One open connection, counted while it lives.
struct Connection(Arc<Server>);

impl Connection {
    fn open(server: &Arc<Server>) -> Self {
        server.open.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(server))
    }

    fn serve(&self, mut stream: TcpStream, accepted: Instant) {
        let server = &self.0;
        let mut since = accepted;
        loop {
            let (decision, reusable) = read_request(
                &mut stream,
                since + HEAD_TIME,
                &server.site,
                || server.stopping(),
                route,
            );
            let Some((answer, open)) = server.reply(decision, reusable) else {
                return;
            };
            let write = Instant::now() + WRITE_TIME;
            if !open {
                return finish(stream, &answer, write);
            }
            if !send(&mut stream, &answer, write) {
                return;
            }
            since = Instant::now();
        }
    }
}

impl Server {
    /// The whole answer to `decision` and whether the connection stays open
    /// after it, which it may only when `reusable`; `None` to close without
    /// an answer.
    fn reply(&self, decision: Decision<Route>, reusable: bool) -> Option<(Vec<u8>, bool)> {
        let pass;
        let mut waiting = None;
        let mut json = Vec::new();
        // The answer to a request that showed the token carries the mark: a
        // data route passes only with it.
        let run = matches!(
            decision,
            Decision::Pass(
                Route::Setup | Route::Snapshot | Route::Offer | Route::Confirm,
                _
            ) | Decision::RefuseAuthorized(_)
        )
        .then_some(self.run.as_str());
        let answer = match decision {
            Decision::Close => return None,
            Decision::Refuse(refusal) | Decision::RefuseAuthorized(refusal) => {
                Answer::Refused(refusal)
            }
            Decision::Pass(Route::File(file), _) => Answer::Ok {
                content_type: file.content_type,
                body: file.body,
            },
            Decision::Pass(Route::Theme, _) => Answer::Ok {
                content_type: assets::CSS,
                body: &self.theme,
            },
            Decision::Pass(Route::Favicon, _) => Answer::NoContent,
            Decision::Pass(Route::Setup, _) => Answer::Ok {
                content_type: assets::JSON,
                body: &self.setup,
            },
            Decision::Pass(Route::Snapshot, _) => {
                let answered = self.hub.snapshot(|| self.watch.still(STILL).is_some());
                // Read after the wait for the pass, so that the answer of a
                // pass that stands still says what it waits for.
                waiting = self
                    .watch
                    .still(STILL)
                    .map(|stall| respond::waiting(&stall));
                match answered {
                    Ok(published) => {
                        pass = published;
                        let mut next = self.hub.next(&pass, Instant::now());
                        // The page asks again soon, for the pass that ends
                        // when the read answers, without asking at once.
                        if waiting.is_some() {
                            next = next.max(STILL_RETRY);
                        }
                        Answer::Snapshot {
                            line: pass.line.as_bytes(),
                            next_ms: next.as_millis() as u64,
                        }
                    }
                    Err(refusal) => Answer::Refused(refusal),
                }
            }
            // The terminal's refusal of a row answers the offer, as its facts
            // would: a refused request is the gate's or the desk's.
            Decision::Pass(Route::Offer, body) => as_json(self.desk.offer(&body), &mut json),
            Decision::Pass(Route::Confirm, body) => as_json(self.desk.confirm(&body), &mut json),
        };
        let open = reusable && !matches!(answer, Answer::Refused(_));
        Some((respond(&answer, run, waiting.as_deref(), !open), open))
    }
}

/// The desk's answer: its value as JSON, or its refusal.
fn as_json<T: serde::Serialize>(answer: Result<T, Refusal>, json: &mut Vec<u8>) -> Answer<'_> {
    match answer {
        Ok(value) => {
            *json = serde_json::to_vec(&value).expect("the desk's answers serialize");
            Answer::Ok {
                content_type: assets::JSON,
                body: json,
            }
        }
        Err(refusal) => Answer::Refused(refusal),
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The time from now until `until`, or `None` once it has come.
fn time_left(until: Instant) -> Option<Duration> {
    until
        .checked_duration_since(Instant::now())
        .filter(|wait| !wait.is_zero())
}

/// One request read from `stream` by `until`, the gate's decision on it,
/// and whether the connection can carry another request after it: the
/// request passed, does not ask to close, and nothing came after it. The
/// stop flag is read once the head is in, and for a POST again with the
/// deadline once its body is.
fn read_request<R: gate::Route>(
    stream: &mut TcpStream,
    until: Instant,
    site: &Site,
    stopping: impl Fn() -> bool,
    route: impl FnOnce(&str) -> Option<R>,
) -> (Decision<R>, bool) {
    let mut head = Vec::new();
    read_head(stream, &mut head, until);
    let facts = Facts {
        received: Received::of(&head),
        stopping: stopping(),
    };
    let decision = gate::gate(&facts, site, route, |body, length| {
        read_body(stream, body, length, until);
        if stopping() {
            Err(Refusal::ShuttingDown)
        } else if time_left(until).is_none() {
            Err(Refusal::Timeout)
        } else {
            Ok(())
        }
    });
    let reusable = match (&decision, &facts.received) {
        // A body is read only to its length, so the bytes past the head
        // that it does not hold came after the request.
        (Decision::Pass(_, body), Received::Done(Ok(parsed))) => {
            parsed.rest.len() <= body.len() && !parsed.closes()
        }
        _ => false,
    };
    (decision, reusable)
}

/// Read into `body` until it holds `length` bytes, the client stops sending
/// or `until` passes.
fn read_body(stream: &mut TcpStream, body: &mut Vec<u8>, length: usize, until: Instant) {
    let mut chunk = [0; gate::MAX_BODY];
    while body.len() < length {
        let Some(wait) = time_left(until) else {
            return;
        };
        if stream.set_read_timeout(Some(wait)).is_err() {
            return;
        }
        let want = (length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => return,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Read into `head` until it ends, it is larger than a head may be, the
/// client stops sending or `until` passes. Bytes read past the head's end
/// are the start of a body.
fn read_head(stream: &mut TcpStream, head: &mut Vec<u8>, until: Instant) {
    let mut chunk = [0; 4096];
    loop {
        let Some(wait) = time_left(until) else {
            return;
        };
        if stream.set_read_timeout(Some(wait)).is_err() {
            return;
        }
        // A read takes no more than the head's room, so the body's first
        // bytes are kept, never cut off past the bound.
        let room = (MAX_HEAD - head.len()).min(chunk.len());
        let read = match stream.read(&mut chunk[..room]) {
            Ok(0) => return,
            Ok(read) => &chunk[..read],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        head.extend_from_slice(read);
        // Only a line end can end a head, and only a full buffer can be too
        // large without one, so a head sent a byte at a time is not read
        // over again for every byte.
        if (read.contains(&b'\n') || head.len() == MAX_HEAD) && !matches!(scan(head), Scan::Partial)
        {
            return;
        }
    }
}

/// Write `answer` by `write`: whether it was written whole.
fn send(stream: &mut TcpStream, answer: &[u8], write: Instant) -> bool {
    let mut unsent = answer;
    while !unsent.is_empty() {
        // On Unix a send that times out after some progress returns what it
        // sent, so each send may take only the time left.
        let Some(wait) = time_left(write) else {
            return false;
        };
        if stream.set_write_timeout(Some(wait)).is_err() {
            return false;
        }
        match stream.write(offered(unsent)) {
            Ok(0) => return false,
            Ok(sent) => unsent = &unsent[sent..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

/// Write `answer` by `write`, end the writing side, and drain the input for
/// [`DRAIN_TIME`] after.
fn finish(mut stream: TcpStream, answer: &[u8], write: Instant) {
    if !send(&mut stream, answer, write) {
        return;
    }
    let _ = stream.shutdown(Shutdown::Write);
    let until = Instant::now() + DRAIN_TIME;
    let mut left = DRAIN_BYTES;
    let mut chunk = [0; 4096];
    while left > 0 {
        let Some(wait) = time_left(until) else {
            return;
        };
        if stream.set_read_timeout(Some(wait)).is_err() {
            return;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => left = left.saturating_sub(read),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Whether this server can tell this user's connections from others': its
/// own connection must read as this user's, or it cannot keep anyone out.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn check_start(listener: &TcpListener, owners: &mut Owners) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    const SOURCE: &str = "the kernel's socket diagnostics";
    #[cfg(windows)]
    const SOURCE: &str = "the system's TCP connection table";
    #[cfg(target_os = "macos")]
    const SOURCE: &str = "the process the system names for its client";
    let local = listener.local_addr()?;
    let client = TcpStream::connect_timeout(&local, Duration::from_secs(1))?;
    let mine = client.local_addr()?;
    loop {
        let (server, peer) = listener.accept()?;
        if peer == mine {
            return match owners.batch().check(&server, peer, local) {
                Peer::Ours => Ok(()),
                Peer::NotOurs => Err(io::Error::other(format!(
                    "web cannot keep other users of this machine out: the owner of its own \
                     connection could not be read from {SOURCE}"
                ))),
            };
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn check_start(_listener: &TcpListener, _owners: &mut Owners) -> io::Result<()> {
    Err(io::Error::other(
        "web cannot keep other users of this machine out on this system: it has no way to tell \
         whose a connection is",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::gate::Token;

    /// A snapshot request that waits for a pass is answered once the pass
    /// has stood still, long before a request gives up waiting,
    /// and says what the pass waits for, also before there is a snapshot;
    /// once the read answers, the answer carries the snapshot and no such
    /// word. A step with no mark of its own is told by what the pass read
    /// before it.
    #[test]
    fn the_answer_to_a_snapshot_request_says_what_a_pass_that_stands_still_waits_for() {
        for unnamed in [false, true] {
            answer_while_a_pass_stands_still(unnamed);
        }
    }

    fn answer_while_a_pass_stands_still(unnamed: bool) {
        use crate::web::hub::{Collected, Pace};
        use crate::web::respond::tests::read;
        use ttam_core::model::{Provider, Snapshot, UsageMode};
        use ttam_core::watch::Subject;
        let stop = Arc::new(AtomicBool::new(false));
        let hub = Arc::new(Hub::new(Pace {
            interval: Duration::from_secs(1),
            wait: Duration::from_secs(3600),
        }));
        let desk = Desk::new(
            Arc::clone(&hub),
            Arc::new(std::sync::OnceLock::from(Vec::new())),
            Arc::clone(&stop),
            true,
            crate::web::act::Seams::default(),
        );
        let watch = Watch::new();
        let server = Server::new(
            Site::new(1, Token::from_random([0x5a; 32])),
            Arc::clone(&hub),
            Vec::new(),
            String::new(),
            desk,
            stop,
            Arc::clone(&watch),
        );
        let hold = watch.hold("codex:spare");
        // The step after the read, which answers once opened.
        let (open, step) = std::sync::mpsc::channel::<()>();
        let serving = {
            let (hub, watch) = (Arc::clone(&hub), Arc::clone(&watch));
            std::thread::spawn(move || {
                let _watched = watch.install();
                hub.serve(|| {
                    ttam_core::watch::collecting(|| {
                        ttam_core::watch::reading(Subject::Home(Provider::Codex, "spare"), || {});
                        if unnamed {
                            let _ = step.recv();
                        }
                        Some(Collected::new(Snapshot::empty(), false, UsageMode::Cached))
                    })
                });
            })
        };
        let server = Arc::new(server);
        let ask = {
            let server = Arc::clone(&server);
            move || {
                read(
                    &server
                        .reply(Decision::Pass(Route::Snapshot, Vec::new()), true)
                        .unwrap()
                        .0,
                )
            }
        };
        // The first request asks for the pass, which holds, and waits.
        let (answered, first) = std::sync::mpsc::channel();
        std::thread::spawn({
            let ask = ask.clone();
            move || answered.send(ask()).unwrap()
        });
        let waited = if unnamed {
            hold.release();
            ttam_core::watch::test_support::stands_still_in(
                &watch,
                "a step after codex:spare",
                STILL,
            );
            "a step after codex:spare"
        } else {
            hold.entered();
            watch.expire(STILL);
            "codex:spare"
        };
        let first = first.recv_timeout(Duration::from_secs(60)).unwrap();
        for waiting in [first, ask()] {
            assert_eq!(waiting.code, 503);
            let told: serde_json::Value =
                serde_json::from_str(waiting.header("ttam-waiting").unwrap()).unwrap();
            assert_eq!(told["subject"], waited);
        }
        hold.release();
        drop(open);
        let answered = loop {
            let answer = ask();
            if answer.code == 200 {
                break answer;
            }
        };
        assert_eq!(answered.header("ttam-waiting"), None);
        hub.stop();
        serving.join().unwrap();
    }

    /// A connected pair: the server's end and the client's.
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, client)
    }

    /// A client that keeps reading a little at a time cannot stretch an
    /// answer past its write time, however large the answer.
    #[test]
    fn a_slow_reader_does_not_hold_an_answer_past_its_write_time() {
        let (server, mut client) = pair();
        std::thread::spawn(move || {
            let mut chunk = [0; 1024];
            let began = Instant::now();
            while began.elapsed() < Duration::from_secs(30) {
                match client.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        });
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let answer = vec![b'x'; 64 << 20];
            let began = Instant::now();
            finish(server, &answer, began + Duration::from_millis(500));
            let _ = done.send(began.elapsed());
        });
        let took = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("the answer outlived its write time");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    /// A route that takes a POST, which only these tests have.
    #[derive(Debug, PartialEq, Eq)]
    struct Ask;

    impl gate::Route for Ask {
        fn method(&self) -> Method {
            Method::Post
        }
    }

    const BODY: &[u8] = br#"{"row":"r1"}"#;

    /// The page's POST head for [`BODY`], padded to `total` bytes.
    fn post_head(total: usize) -> Vec<u8> {
        let start = format!(
            "POST /api/ask HTTP/1.1\r\nHost: 127.0.0.1:8123\r\n\
             Origin: http://127.0.0.1:8123\r\nSec-Fetch-Site: same-origin\r\n\
             Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nX-Pad: ",
            "5a".repeat(32),
            BODY.len()
        );
        let pad = total - start.len() - "\r\n\r\n".len();
        let head = format!("{start}{}\r\n\r\n", "a".repeat(pad));
        assert_eq!(head.len(), total);
        head.into_bytes()
    }

    /// What the client does, in order.
    enum Step {
        /// Write these, then pause, so the next write comes as a read of
        /// its own.
        Bytes(Vec<u8>),
        /// Wait until this long after the request began.
        Until(Duration),
        /// Set the server's stop flag.
        Stop,
    }

    use Step::{Bytes, Stop, Until};

    /// The decision on a request whose client takes `steps` and then sends
    /// nothing, its socket open, `deadline` after it began.
    fn decided(steps: Vec<Step>, deadline: Duration) -> Decision<Ask> {
        let (mut server, mut client) = pair();
        let stop = Arc::new(AtomicBool::new(false));
        let began = Instant::now();
        let writer = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                for step in steps {
                    match step {
                        Bytes(bytes) => {
                            client.write_all(&bytes).unwrap();
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Until(at) => {
                            std::thread::sleep(
                                (began + at).saturating_duration_since(Instant::now()),
                            );
                        }
                        Stop => stop.store(true, Ordering::SeqCst),
                    }
                }
                client
            })
        };
        let site = Site::new(8123, Token::from_random([0x5a; 32]));
        let (decision, _) = read_request(
            &mut server,
            began + deadline,
            &site,
            || stop.load(Ordering::SeqCst),
            |path| (path == "/api/ask").then_some(Ask),
        );
        drop(writer.join().unwrap());
        decision
    }

    /// The page's POST of [`BODY`], with the head as short as it is.
    fn post() -> Vec<u8> {
        let mut bytes = post_head(300);
        bytes.extend_from_slice(BODY);
        bytes
    }

    /// The last read of a head of the bound can bring the body's first
    /// bytes, wherever the client's writes split it.
    #[test]
    fn a_body_sent_with_a_head_of_the_bound_is_read_whole() {
        for first in [0, 1, 100, 4095, 4096, 4097] {
            let mut bytes = post_head(MAX_HEAD);
            bytes.extend_from_slice(BODY);
            let rest = bytes.split_off(first);
            let writes = [bytes, rest].into_iter().filter(|w| !w.is_empty());
            assert_eq!(
                decided(writes.map(Bytes).collect(), Duration::from_secs(5)),
                Decision::Pass(Ask, BODY.to_vec()),
                "first write of {first} bytes"
            );
        }
    }

    #[test]
    fn a_body_in_fragments_is_read_whole() {
        let mut writes = vec![Bytes(post_head(300))];
        writes.extend(BODY.chunks(5).map(|chunk| Bytes(chunk.to_vec())));
        assert_eq!(
            decided(writes, Duration::from_secs(5)),
            Decision::Pass(Ask, BODY.to_vec())
        );
    }

    #[test]
    fn a_body_shorter_than_its_length_is_refused_at_the_deadline() {
        let mut bytes = post();
        bytes.pop();
        let deadline = Duration::from_millis(300);
        let began = Instant::now();
        assert_eq!(
            decided(vec![Bytes(bytes)], deadline),
            Decision::RefuseAuthorized(Refusal::Timeout)
        );
        // The socket's own timeout can end the wait a timer tick early.
        let waited = began.elapsed();
        assert!(waited + Duration::from_millis(50) >= deadline, "{waited:?}");
    }

    /// A read that waits for a last byte can return it after the deadline,
    /// as most tries of a short one on Windows do: the request is refused
    /// all the same, also when that byte ends the head and the body came
    /// with it. On a busy machine the first bytes can miss so short a
    /// deadline too, and then the connection is closed without an answer.
    #[test]
    fn bytes_sent_at_the_deadline_are_refused() {
        let deadline = Duration::from_millis(40);
        let whole = post();
        for last in [1, BODY.len() + 2] {
            for _ in 0..10 {
                let mut bytes = whole.clone();
                let end = bytes.split_off(bytes.len() - last);
                let steps = vec![Bytes(bytes), Until(deadline), Bytes(end)];
                let decision = decided(steps, deadline);
                assert!(
                    matches!(
                        decision,
                        Decision::Refuse(Refusal::Timeout)
                            | Decision::RefuseAuthorized(Refusal::Timeout)
                            | Decision::Close
                    ),
                    "the last {last} bytes: {decision:?}"
                );
            }
        }
    }

    #[test]
    fn stop_while_the_body_comes_refuses_it() {
        let mut bytes = post();
        let rest = bytes.split_off(bytes.len() - 5);
        let steps = vec![
            Bytes(bytes),
            Until(Duration::from_millis(100)),
            Stop,
            Bytes(rest),
        ];
        assert_eq!(
            decided(steps, Duration::from_secs(5)),
            Decision::RefuseAuthorized(Refusal::ShuttingDown)
        );
    }

    /// The answers that the accept loop, run with `owners`, gives on
    /// `listener` while `read` runs.
    #[cfg(windows)]
    fn served<T>(listener: TcpListener, owners: &mut Owners, read: impl FnOnce() -> T) -> T {
        use crate::web::hub::Pace;
        let local = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hub = Arc::new(Hub::new(Pace {
            interval: Duration::from_secs(1),
            wait: Duration::from_secs(5),
        }));
        // A demo desk, which ends nothing.
        let desk = Desk::new(
            Arc::clone(&hub),
            Arc::new(std::sync::OnceLock::from(Vec::new())),
            Arc::clone(&stop),
            true,
            crate::web::act::Seams::default(),
        );
        let server = Arc::new(Server::new(
            Site::new(local.port(), Token::from_random([0x5a; 32])),
            hub,
            Vec::new(),
            String::new(),
            desk,
            Arc::clone(&stop),
            Watch::new(),
        ));
        let (alive, _settled) = mpsc::channel();
        std::thread::scope(|scope| {
            let accepting = scope.spawn(move || server.accept(listener, alive, owners));
            let read = read();
            stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(local);
            accepting.join().unwrap();
            read
        })
    }

    /// Clients that each sent a whole `GET /` before the server accepts.
    #[cfg(windows)]
    fn waiting(listener: &TcpListener, count: usize) -> Vec<TcpStream> {
        let local = listener.local_addr().unwrap();
        let head = format!("GET / HTTP/1.1\r\nHost: {local}\r\nConnection: close\r\n\r\n");
        (0..count)
            .map(|_| {
                let mut client = TcpStream::connect(local).unwrap();
                client.write_all(head.as_bytes()).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(60)))
                    .unwrap();
                client
            })
            .collect()
    }

    /// Everything the server sent until it closed or reset the connection,
    /// which it must: a connection left open is no answer.
    #[cfg(windows)]
    fn answer(mut client: TcpStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Err(error) = client.read_to_end(&mut bytes) {
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ),
                "the server left the connection open: {error}"
            );
        }
        bytes
    }

    #[cfg(windows)]
    #[test]
    fn a_socket_of_another_user_is_closed_without_a_byte() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let [client] = waiting(&listener, 1).try_into().unwrap();
        // S-1-5-18, LocalSystem: the owners take this process for another
        // user's.
        let mut owners = Owners::for_user(vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]);
        let bytes = served(listener, &mut owners, || answer(client));
        assert_eq!(String::from_utf8_lossy(&bytes), "");
    }

    /// A page load opens many connections at once. The ones waiting when
    /// the accept thread takes the first share one copy of the table, and
    /// each is served as a connection of its own.
    #[cfg(windows)]
    #[test]
    fn a_burst_of_waiting_connections_costs_one_table_copy() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let clients = waiting(&listener, 40);
        let mut owners = Owners::new();
        let answers = served(listener, &mut owners, || {
            clients.into_iter().map(answer).collect::<Vec<_>>()
        });
        assert_eq!(owners.copies(), 1);
        let code =
            |bytes: &[u8]| String::from_utf8_lossy(bytes.get(..12).unwrap_or(bytes)).into_owned();
        let served = answers
            .iter()
            .filter(|bytes| code(bytes) == "HTTP/1.1 200")
            .count();
        // Every slot is free when the burst comes; the connections past
        // them are refused, with an answer or without a byte.
        assert!(served >= gate::MAX_OPEN, "{served} served");
        for bytes in &answers {
            assert!(
                bytes.is_empty()
                    || ["HTTP/1.1 200", "HTTP/1.1 503"].contains(&code(bytes).as_str()),
                "{:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    /// The head and the body share one deadline: a body that comes soon
    /// after a late head is still past it.
    #[test]
    fn a_body_has_only_the_time_its_head_left() {
        let deadline = Duration::from_millis(1500);
        let at = Duration::from_millis;
        let late = vec![
            Until(at(500)),
            Bytes(post_head(300)),
            Until(at(1600)),
            Bytes(BODY.to_vec()),
        ];
        assert_eq!(
            decided(late, deadline),
            Decision::RefuseAuthorized(Refusal::Timeout)
        );
    }
}
