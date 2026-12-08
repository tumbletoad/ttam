//! What collection reads at this moment, so that a pass that does not move
//! on can say what it waits for.
//!
//! A thread that collects installs a [`Watch`]. A one-shot command's
//! collection, a pass and the building of the collector each run inside one
//! outer mark ([`collecting`]). A read inside it that is known to be able to
//! hang, such as a home on a network share or a credential store, runs
//! inside [`reading`], which names its subject. Another thread asks whether
//! the innermost mark has stayed the same, with nothing inside it entered,
//! left or answered, for [`STILL`]. A read that has no name of its own costs
//! precision, never silence: the outer mark then says what was read last.
//! Nothing here ends or replaces a read that does not answer.

use crate::model::{Moment, Provider};
use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// How long a mark must stay the same before the pass counts as waiting
/// for it. A healthy pass never comes near it: each provider's reads are
/// bounded by a budget of a few hundred milliseconds, and the longest
/// healthy single call on record, one ownership question on a loaded
/// Windows machine, took over two seconds.
pub const STILL: Duration = Duration::from_secs(5);

/// How long a one-shot command waits for collection that stands still
/// before it gives up. Longer than a one-shot command's wait for live usage
/// answers, during which the subjects keep changing.
pub const GIVE_UP: Duration = Duration::from_secs(30);

/// The exit code of a one-shot command that gave up.
pub const EXIT_GAVE_UP: i32 = 4;

/// The most characters of a subject that are shown: a path can be far
/// longer than any line that shows it.
const SUBJECT_MAX: usize = 240;

/// How long the exit of a one-shot command that gave up gives its line on
/// standard error, which may be a pipe that takes no more.
const REPORT_WAIT: Duration = Duration::from_millis(250);

/// What a read reads.
#[derive(Clone, Copy, Debug)]
pub enum Subject<'a> {
    /// One home's sessions or account, by provider and label, as
    /// diagnostics name a home: `codex:spare`.
    Home(Provider, &'a str),
    /// One home's saved sign-in.
    SignIn(Provider, &'a str),
    /// A home's directory, or the folder that holds it, by its path.
    Folder(&'a Path),
    /// One file, by its path.
    File(&'a Path),
    /// The user's home folder, where the default homes and account files
    /// are.
    UserFolder,
    /// The folder Claude Code's status line exports to.
    StatusExport,
    /// The running processes.
    Processes,
    /// One process, by its PID: what `kill` checks of it before it acts.
    Process(u32),
    /// TTAM's configuration file.
    Config,
}

impl fmt::Display for Subject<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        /// `path` as `crate::wire::display_path` shows it, without a copy.
        fn path(f: &mut fmt::Formatter<'_>, path: &Path) -> fmt::Result {
            let text = path.to_string_lossy();
            match text.strip_prefix("\\\\?\\UNC\\").filter(|_| cfg!(windows)) {
                Some(unc) => write!(f, "\\\\{unc}"),
                None if cfg!(windows) => f.write_str(text.strip_prefix("\\\\?\\").unwrap_or(&text)),
                None => f.write_str(&text),
            }
        }
        match *self {
            Self::Home(provider, label) => write!(f, "{}:{label}", provider.id()),
            Self::SignIn(provider, label) => {
                write!(f, "the saved sign-in of {}:{label}", provider.id())
            }
            Self::Folder(folder) => {
                f.write_str("the folder ")?;
                path(f, folder)
            }
            Self::File(file) => {
                f.write_str("the file ")?;
                path(f, file)
            }
            Self::UserFolder => f.write_str("the user folder"),
            Self::StatusExport => f.write_str("the status line export folder"),
            Self::Processes => f.write_str("the process list"),
            Self::Process(pid) => write!(f, "the process {pid}"),
            Self::Config => f.write_str("the configuration file"),
        }
    }
}

/// One mark entered and not left.
#[derive(Debug, Default)]
struct Level {
    /// The subject as shown, for a read.
    name: String,
    /// A read's mark, not an outer one.
    read: bool,
}

/// The marks entered and not left on the thread that collects.
#[derive(Debug, Default)]
struct Marks {
    /// Outermost first. The levels past `depth` are kept for the next mark,
    /// so that a pass whose subjects fit their names allocates nothing.
    levels: Vec<Level>,
    depth: usize,
    /// The subject of the read left last, while `after` says there is one:
    /// what an outer mark that stands still read last.
    last: String,
    after: bool,
    /// When a mark was last entered or left, or a read inside it answered:
    /// the steady time says how long it has stood still, the wall time since
    /// when. Neither is worked out again, so every view of one stall says the
    /// same.
    moved: Option<Moment>,
    /// The moves so far, which tell one stall from the next.
    moves: u64,
    /// A watcher acts on the stall that stands: the pass does not move
    /// until it is done.
    held: bool,
    /// A watcher waits, without a deadline, for a mark to be entered.
    parked: bool,
    /// A watcher waits, without a deadline, for the stall it told to move.
    told: bool,
    /// The watchers return.
    closed: bool,
}

/// What a watcher does next.
#[derive(Debug)]
enum Look {
    /// Act on this stall.
    Act(Stall),
    /// Wait, without a deadline, for a mark to be entered.
    Park,
    /// Wait until the mark that stands comes to the limit, unless it moves
    /// first.
    Until(Instant),
    /// Wait, without a deadline, for the stall already told to move.
    Moved,
    /// Return.
    Closed,
}

impl Marks {
    /// Enter `subject`, or an outer mark when there is none. Whether a
    /// watcher must be woken.
    fn enter(&mut self, subject: Option<Subject<'_>>) -> bool {
        if self.depth == self.levels.len() {
            self.levels.push(Level::default());
        }
        let level = &mut self.levels[self.depth];
        self.depth += 1;
        level.read = subject.is_some();
        if let Some(subject) = subject {
            level.name.clear();
            let _ = write!(level.name, "{subject}");
            shown(&mut level.name);
        }
        std::mem::take(&mut self.parked) | self.moved()
    }

    /// Whether a watcher must be woken.
    fn leave(&mut self) -> bool {
        let Some(depth) = self.depth.checked_sub(1) else {
            return false;
        };
        self.depth = depth;
        let level = &self.levels[depth];
        if level.read {
            self.last.clear();
            self.last.push_str(&level.name);
            self.after = true;
        }
        // What an outer mark read last belongs to that stretch of work alone.
        if depth == 0 {
            self.after = false;
        }
        self.moved()
    }

    /// Whether a watcher waits for this move.
    fn moved(&mut self) -> bool {
        self.moved = Some(Moment::now());
        self.moves += 1;
        std::mem::take(&mut self.told)
    }

    /// The mark that has stood still for `limit` at `now`.
    fn stall(&self, limit: Duration, now: Instant) -> Option<Stall> {
        let level = self.levels[..self.depth].last()?;
        let moved = self.moved?;
        if now.saturating_duration_since(moved.at) < limit {
            return None;
        }
        let subject = if level.read {
            level.name.clone()
        } else if self.after {
            let mut subject = format!("a step after {}", self.last);
            shown(&mut subject);
            subject
        } else {
            "a step of collection".to_owned()
        };
        Some(Stall {
            subject,
            moves: self.moves,
            since_ms: moved.at_ms,
        })
    }

    /// What a watcher that waits for a stall of `limit`, and has told
    /// `told`, does at `now`.
    fn look(&self, limit: Duration, now: Instant, told: Option<&Stall>) -> Look {
        if self.closed {
            return Look::Closed;
        }
        match self.stall(limit, now) {
            Some(stall) if told.is_some_and(|told| told.same(&stall)) => Look::Moved,
            Some(stall) => Look::Act(stall),
            None => match self.moved.filter(|_| self.depth > 0) {
                Some(moved) => Look::Until(moved.at + limit),
                None => Look::Park,
            },
        }
    }
}

/// `name` as people are shown it: a control character, such as a line end
/// in a folder's name, would break the line that shows it, and a long path
/// keeps its beginning and its end.
fn shown(name: &mut String) {
    if name.contains(|c: char| c.is_control() || c == '\u{2028}' || c == '\u{2029}') {
        *name = crate::model::clean_text(name);
    }
    // A character takes at least a byte.
    let count = if name.len() > SUBJECT_MAX {
        name.chars().count()
    } else {
        0
    };
    if count > SUBJECT_MAX {
        const HEAD: usize = SUBJECT_MAX / 3;
        let at = |nth: usize| {
            name.char_indices()
                .nth(nth)
                .map_or(name.len(), |(at, _)| at)
        };
        let (head, tail) = (at(HEAD), at(count - (SUBJECT_MAX - HEAD - 1)));
        *name = format!("{}…{}", &name[..head], &name[tail..]);
    }
}

/// A mark that stands still: what it waits for and since when it has not
/// moved.
#[derive(Clone, Debug)]
pub struct Stall {
    /// What the pass waits for, in words that follow "waiting 12 s for":
    /// a read's subject, or a step of collection.
    pub subject: String,
    moves: u64,
    /// When it last moved, in Unix epoch milliseconds.
    pub since_ms: u64,
}

impl Stall {
    /// A stall known by its subject and since when, as a frame, a sample or
    /// a test shows it.
    pub fn told(subject: impl Into<String>, since_ms: u64) -> Self {
        Self {
            subject: subject.into(),
            moves: 0,
            since_ms,
        }
    }

    /// Whether `other` is this same stall, seen again.
    pub fn same(&self, other: &Self) -> bool {
        self.moves == other.moves && self.subject == other.subject
    }

    /// The stall at `at_ms` in words: `waiting 12 s for codex:spare`.
    pub fn waiting(&self, at_ms: u64) -> String {
        format!(
            "waiting {} s for {}",
            at_ms.saturating_sub(self.since_ms) / 1000,
            self.subject
        )
    }
}

/// What the thread that collects reads now, for another thread to look at.
#[derive(Debug, Default)]
pub struct Watch {
    marks: Mutex<Marks>,
    /// Wakes a watcher: a mark entered while it is parked, a move of the
    /// stall it told, or the close; and the pass, when a watcher is done
    /// with the stall it held.
    changed: Condvar,
    #[cfg(any(test, feature = "test-support"))]
    holds: Mutex<Vec<Arc<test_support::Held>>>,
}

thread_local! {
    static WATCHED: RefCell<Option<Arc<Watch>>> = const { RefCell::new(None) };
}

/// The watch of this thread, until it drops.
#[must_use = "the watch is installed until this drops"]
pub struct Installed {
    previous: Option<Arc<Watch>>,
    _thread: PhantomData<*const ()>,
}

impl Drop for Installed {
    fn drop(&mut self) {
        WATCHED.set(self.previous.take());
    }
}

/// The next stall a watcher is to act on. The pass cannot move while this
/// lives, but the marks are not locked: a watcher that waits for something
/// else meanwhile, such as room for its line, blocks no one who only looks.
pub(crate) struct Next<'a> {
    watch: &'a Watch,
    pub(crate) stall: Stall,
}

impl Drop for Next<'_> {
    fn drop(&mut self) {
        self.watch.marks().held = false;
        self.watch.changed.notify_all();
    }
}

impl Watch {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Watch what this thread reads, until the returned value drops.
    pub fn install(self: &Arc<Self>) -> Installed {
        Installed {
            previous: WATCHED.replace(Some(Arc::clone(self))),
            _thread: PhantomData,
        }
    }

    fn marks(&self) -> MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The marks, once no watcher holds the pass.
    fn moving(&self) -> MutexGuard<'_, Marks> {
        let mut marks = self.marks();
        while marks.held {
            marks = self
                .changed
                .wait(marks)
                .unwrap_or_else(PoisonError::into_inner);
        }
        marks
    }

    fn wake(&self, wake: bool) {
        if wake {
            self.changed.notify_all();
        }
    }

    fn enter(&self, subject: Option<Subject<'_>>) {
        let wake = self.moving().enter(subject);
        self.wake(wake);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(subject) = subject {
            self.wait_while_held(subject);
        }
    }

    fn leave(&self) {
        let wake = self.moving().leave();
        self.wake(wake);
    }

    /// The mark that has stood still for `limit`, if one has.
    pub fn still(&self, limit: Duration) -> Option<Stall> {
        self.marks().stall(limit, Instant::now())
    }

    /// End every wait for a stall on this watch, now and later.
    pub fn close(&self) {
        self.marks().closed = true;
        self.changed.notify_all();
    }

    /// Wait for the first mark that has stood still for `limit` and is not
    /// `told`, until the watch closes. While no mark stands the wait has no
    /// deadline; while one stands it looks again when that mark comes to
    /// `limit`, and once `told` is seen it waits for a move. A healthy read
    /// wakes it at most once per `limit`, and a read that answers wakes
    /// nothing.
    pub(crate) fn next_stall(&self, limit: Duration, told: Option<&Stall>) -> Option<Next<'_>> {
        let mut marks = self.marks();
        loop {
            let now = Instant::now();
            marks = match marks.look(limit, now, told) {
                Look::Closed => return None,
                Look::Act(stall) => {
                    marks.held = true;
                    return Some(Next { watch: self, stall });
                }
                Look::Moved => {
                    marks.told = true;
                    self.changed.wait(marks)
                }
                Look::Until(due) => {
                    let rest = due.saturating_duration_since(now);
                    let waited = self.changed.wait_timeout(marks, rest);
                    Ok(waited.unwrap_or_else(PoisonError::into_inner).0)
                }
                Look::Park => {
                    marks.parked = true;
                    self.changed.wait(marks)
                }
            }
            .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Run `run` with `subject`, or else an outer mark, entered on this
/// thread's watch. Off a watched thread it is `run` alone.
fn marked<R>(subject: Option<Subject<'_>>, run: impl FnOnce() -> R) -> R {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            WATCHED.with_borrow(|watched| {
                if let Some(watch) = watched {
                    watch.leave();
                }
            });
        }
    }
    let watched =
        WATCHED.with_borrow(|watched| watched.as_ref().map(|watch| watch.enter(subject)).is_some());
    let _leave = watched.then_some(Leave);
    run()
}

/// `read`, with `subject` as what this thread reads while it runs. Off a
/// watched thread it is `read` alone.
pub fn reading<R>(subject: Subject<'_>, read: impl FnOnce() -> R) -> R {
    marked(Some(subject), read)
}

/// `run`, a stretch of collection: a read inside it that has no mark of its
/// own counts against it.
pub fn collecting<R>(run: impl FnOnce() -> R) -> R {
    marked(None, run)
}

/// Count one read inside the current mark as answered: the pass moves,
/// though its subject stays.
pub fn progress() {
    WATCHED.with_borrow(|watched| {
        if let Some(watch) = watched {
            let mut marks = watch.moving();
            if marks.depth > 0 {
                let wake = marks.moved();
                drop(marks);
                watch.wake(wake);
            }
        }
    });
}

/// Ends the waits on a watch when it drops.
struct Closes<'a>(&'a Watch);

impl Drop for Closes<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Run the collection of a one-shot command, `run`, on this thread, with
/// what it reads watched. Once a mark has stood still for `limit`, standard
/// error says what it waits for and the process exits with
/// [`EXIT_GAVE_UP`], ending the account query processes. Only what runs
/// inside a mark counts: a confirmation that waits for a person stays
/// outside every mark. Once this has returned no give-up can come, since
/// the pass cannot leave a mark a watcher acts on: a command that writes
/// its output after it has written nothing when it gives up, whoever reads
/// that output and however slowly.
pub fn one_shot<R>(watch: &Arc<Watch>, limit: Duration, run: impl FnOnce() -> R) -> R {
    let _watched = watch.install();
    let watching = Arc::clone(watch);
    std::thread::Builder::new()
        .name("ttam-give-up".into())
        .spawn(move || {
            if let Some(next) = watching.next_stall(limit, None) {
                give_up(limit, &next.stall);
            }
        })
        .expect("a thread to watch the one-shot command");
    let _closes = Closes(watch);
    run()
}

/// The line of a one-shot command that gave up.
fn gave_up(limit: Duration, stall: &Stall) -> String {
    format!(
        "ttam: gave up after {} s waiting for {}",
        limit.as_secs(),
        stall.subject
    )
}

fn give_up(limit: Duration, stall: &Stall) -> ! {
    let line = gave_up(limit, stall);
    // Apart, so that a standard error nobody reads cannot hold the exit.
    let (said, done) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = writeln!(std::io::stderr(), "{line}");
        let _ = said.send(());
    });
    let _ = done.recv_timeout(REPORT_WAIT);
    crate::live_usage::exit(EXIT_GAVE_UP)
}

/// Wait on `watch` until it closes, and `say` each stall once, after it
/// has stood still for [`STILL`] and before the pass moves on. `say` runs
/// with the pass held but the marks free, so it may wait, for room in an
/// output for example, while the end closes the watch.
pub(crate) fn tell_stalls(watch: &Watch, mut say: impl FnMut(&Stall)) {
    let mut told: Option<Stall> = None;
    while let Some(next) = watch.next_stall(STILL, told.as_ref()) {
        say(&next.stall);
        told = Some(next.stall.clone());
    }
}

/// What the core's tests and the app's share to drive a [`Watch`] and a
/// child test process.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;

    /// One subject held by a test.
    #[derive(Debug)]
    pub(super) struct Held {
        subject: String,
        /// Entered, released.
        state: Mutex<(bool, bool)>,
        changed: Condvar,
    }

    /// While this lives, a read of its subject on the watch's thread
    /// blocks once it has entered, as a read of a share that does not
    /// answer would.
    pub struct Hold(Arc<Held>);

    impl Hold {
        /// Wait until a read of the subject has entered, for at most a
        /// minute.
        pub fn entered(&self) {
            let state = self.0.state.lock().unwrap();
            let (state, timeout) = self
                .0
                .changed
                .wait_timeout_while(state, Duration::from_secs(60), |(entered, _)| !*entered)
                .unwrap();
            assert!(
                state.0 && !timeout.timed_out(),
                "{} was never read",
                self.0.subject
            );
        }

        pub fn release(&self) {
            // Also when a failed `entered` poisoned the lock, so that the
            // test fails with its own message.
            self.0
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .1 = true;
            self.0.changed.notify_all();
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            self.release();
        }
    }

    impl Watch {
        /// Hold every read of `subject` from now on, until released.
        pub fn hold(&self, subject: &str) -> Hold {
            let held = Arc::new(Held {
                subject: subject.into(),
                state: Mutex::new((false, false)),
                changed: Condvar::new(),
            });
            self.holds.lock().unwrap().push(Arc::clone(&held));
            Hold(held)
        }

        /// The mark that stands has stood still `by` longer than it has:
        /// the expiry of a bound, without waiting for it.
        pub fn expire(&self, by: Duration) {
            let mut marks = self.marks();
            if let Some(moved) = &mut marks.moved {
                moved.at = moved
                    .at
                    .checked_sub(by)
                    .expect("a clock that goes back that far");
                moved.at_ms = moved.at_ms.saturating_sub(by.as_millis() as u64);
            }
            drop(marks);
            // A watcher with a deadline looks again.
            self.changed.notify_all();
        }

        pub(super) fn wait_while_held(&self, subject: Subject<'_>) {
            let held: Vec<_> = {
                let holds = self.holds.lock().unwrap();
                if holds.is_empty() {
                    return;
                }
                let name = subject.to_string();
                holds
                    .iter()
                    .filter(|h| h.subject == name)
                    .cloned()
                    .collect()
            };
            for held in held {
                let mut state = held.state.lock().unwrap();
                state.0 = true;
                held.changed.notify_all();
                while !state.1 {
                    state = held.changed.wait(state).unwrap();
                }
            }
        }
    }

    /// Wait for `done`, for at most a minute.
    pub fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// What the ignored test `name` of this binary does in a child process
    /// whose `TTAM_TEST_CHILD` is `case`, which must end within a minute.
    pub fn child(name: &str, case: &str) -> std::process::Output {
        child_fed(name, case, b"")
    }

    /// [`child`], with `input` on its standard input.
    pub fn child_fed(name: &str, case: &str, input: &[u8]) -> std::process::Output {
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                name,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TTAM_TEST_CHILD", case)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Small enough for the pipe, so the write cannot wait for the child. A child that ends
        // without reading its input closes the pipe first, which is not a failure.
        let _ = child.stdin.take().unwrap().write_all(input);
        let until = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name} {case} did not end");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    /// What a child test writes on standard output before the command it
    /// runs, after the test harness's own lines.
    const BEGIN: &str = "<<begin>>";

    /// Mark the start of what a child test's command writes.
    pub fn begin() {
        print!("{BEGIN}");
        std::io::stdout().flush().unwrap();
    }

    /// What the command of a child test wrote on standard output.
    pub fn after_begin(stdout: &str) -> &str {
        stdout
            .split_once(BEGIN)
            .unwrap_or_else(|| panic!("the child never began: {stdout}"))
            .1
    }

    /// The case of a child test, or `None` in the parent's own run.
    pub fn child_case() -> Option<String> {
        std::env::var("TTAM_TEST_CHILD").ok()
    }

    /// Hold the next read of `subject` on `watch`, and once it has entered
    /// let it stand still `by` longer than it has, then release it when
    /// `release`.
    pub fn stand_still(watch: &Arc<Watch>, subject: &str, by: Duration, release: bool) {
        let hold = watch.hold(subject);
        let watch = Arc::clone(watch);
        std::thread::spawn(move || {
            hold.entered();
            watch.expire(by);
            if release {
                hold.release();
            } else {
                std::mem::forget(hold);
            }
        });
    }

    /// Once `subject` is what the pass on `watch` waits for, let it stand
    /// still `by` longer than it has, without holding it: for a step that
    /// blocks on its own.
    pub fn stands_still_in(watch: &Arc<Watch>, subject: &str, by: Duration) {
        let (watch, subject) = (Arc::clone(watch), subject.to_owned());
        std::thread::spawn(move || {
            until(&format!("{subject} was never waited for"), || {
                watch
                    .still(Duration::ZERO)
                    .is_some_and(|stall| stall.subject == subject)
            });
            watch.expire(by);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::model::now_ms;

    impl Watch {
        /// How often the pass has moved.
        pub(crate) fn moves(&self) -> u64 {
            self.marks().moves
        }

        /// Whether a watcher has told the stall that stands and waits for
        /// it to move.
        pub(crate) fn told(&self) -> bool {
            self.marks().told
        }
    }

    /// Block this thread for good, as a read that never answers would.
    pub(crate) fn never_answers() -> ! {
        loop {
            std::thread::park();
        }
    }

    /// A one-shot mode whose read stands still past the limit says what it
    /// waited for on standard error, prints none of its result and exits
    /// with its own code; one whose read answers before the limit prints
    /// its result and exits 0. A step with no mark of its own gives up as
    /// well, and says what was read before it.
    #[test]
    fn a_one_shot_mode_gives_up_only_on_a_read_that_stood_still_past_the_limit() {
        for (case, waited) in [
            ("stands still", "codex:spare"),
            ("unnamed", "a step after codex:spare"),
        ] {
            let gave_up = child("watch::tests::one_shot_child", case);
            let (stdout, stderr) = (
                String::from_utf8_lossy(&gave_up.stdout),
                String::from_utf8_lossy(&gave_up.stderr),
            );
            assert_eq!(gave_up.status.code(), Some(EXIT_GAVE_UP), "{stderr}");
            assert!(
                stderr.contains(&format!("ttam: gave up after 30 s waiting for {waited}\n")),
                "{stderr}"
            );
            assert!(!stdout.contains("RESULT"), "{stdout}");
        }
        let answered = child("watch::tests::one_shot_child", "answers");
        let stdout = String::from_utf8_lossy(&answered.stdout);
        assert_eq!(answered.status.code(), Some(0), "{stdout}");
        assert!(stdout.contains("RESULT"), "{stdout}");
        assert!(!String::from_utf8_lossy(&answered.stderr).contains("gave up"));
    }

    #[test]
    #[ignore = "a child of a_one_shot_mode_gives_up_only_on_a_read_that_stood_still_past_the_limit"]
    fn one_shot_child() {
        let Some(case) = child_case() else { return };
        let watch = Watch::new();
        match case.as_str() {
            "stands still" => stand_still(&watch, "codex:spare", GIVE_UP, false),
            "unnamed" => stands_still_in(&watch, "a step after codex:spare", GIVE_UP),
            // Short of the limit by more than a look takes.
            _ => stand_still(
                &watch,
                "codex:spare",
                GIVE_UP - Duration::from_secs(5),
                true,
            ),
        }
        one_shot(&watch, GIVE_UP, || {
            collecting(|| {
                reading(Subject::Home(Provider::Codex, "spare"), || {});
                if case == "unnamed" {
                    never_answers();
                }
            });
        });
        println!("RESULT");
    }

    #[test]
    fn subjects_read_as_diagnostics_name_them() {
        assert_eq!(
            Subject::Home(Provider::Codex, "spare").to_string(),
            "codex:spare"
        );
        assert_eq!(
            Subject::SignIn(Provider::Claude, "work").to_string(),
            "the saved sign-in of claude:work"
        );
        assert_eq!(Subject::Processes.to_string(), "the process list");
        assert_eq!(Subject::Process(4242).to_string(), "the process 4242");
        let path = Path::new("/srv/share/.codex");
        assert_eq!(
            Subject::Folder(path).to_string(),
            format!("the folder {}", crate::wire::display_path(path))
        );
        let file = Path::new("/etc/machine-id");
        assert_eq!(
            Subject::File(file).to_string(),
            format!("the file {}", crate::wire::display_path(file))
        );
        #[cfg(windows)]
        for (path, shown) in [
            (r"\\?\C:\Users\x\.codex", r"the folder C:\Users\x\.codex"),
            (
                r"\\?\UNC\nas\share\.codex",
                r"the folder \\nas\share\.codex",
            ),
        ] {
            assert_eq!(Subject::Folder(Path::new(path)).to_string(), shown);
        }
    }

    /// A read stands still once it has neither ended nor seen a read
    /// inside it enter or leave for the bound; the innermost subject is
    /// what the pass waits for, and leaving it gives the outer one back.
    #[test]
    fn a_read_stands_still_until_a_read_inside_it_moves() {
        let watch = Watch::new();
        let _watched = watch.install();
        assert!(watch.still(Duration::ZERO).is_none(), "nothing is read");
        reading(Subject::Home(Provider::Codex, "spare"), || {
            watch.expire(STILL);
            let stall = watch.still(STILL).expect("the home stands still");
            assert_eq!(stall.subject, "codex:spare");
            assert!(stall.since_ms <= now_ms().saturating_sub(STILL.as_millis() as u64));
            // A large home: one read inside it after another answers.
            reading(Subject::Folder(Path::new("/srv/share/.codex")), || {
                assert!(watch.still(STILL).is_none(), "entering moves");
                watch.expire(STILL);
                assert!(
                    watch
                        .still(STILL)
                        .unwrap()
                        .subject
                        .starts_with("the folder")
                );
            });
            assert!(watch.still(STILL).is_none(), "leaving moves");
            watch.expire(STILL);
            assert_eq!(watch.still(STILL).unwrap().subject, "codex:spare");
            progress();
            assert!(watch.still(STILL).is_none(), "an answer inside it moves");
        });
        watch.expire(STILL);
        assert!(watch.still(Duration::ZERO).is_none(), "nothing is read");
    }

    /// A step with no mark of its own stands still as the outer mark, which
    /// says what was read last in that stretch of work, or, before any read,
    /// that it is a step of collection.
    #[test]
    fn a_step_without_a_mark_is_told_by_its_outer_mark() {
        let watch = Watch::new();
        let _watched = watch.install();
        let waits = || watch.still(Duration::ZERO).map(|stall| stall.subject);
        collecting(|| {
            assert_eq!(waits().as_deref(), Some("a step of collection"));
            reading(Subject::Home(Provider::Codex, "spare"), || {
                reading(Subject::Processes, || {});
                assert_eq!(waits().as_deref(), Some("codex:spare"));
            });
            assert_eq!(waits().as_deref(), Some("a step after codex:spare"));
            collecting(|| {
                assert_eq!(waits().as_deref(), Some("a step after codex:spare"));
                watch.expire(STILL);
            });
            assert!(watch.still(STILL).is_none(), "leaving a mark moves");
        });
        assert_eq!(waits(), None, "nothing is read");
        collecting(|| {
            assert_eq!(
                waits().as_deref(),
                Some("a step of collection"),
                "a new stretch of work has read nothing yet"
            );
        });
    }

    /// A look that comes long after the one before, as a loaded machine's
    /// watching thread may make it, tells a stall at once, and since when
    /// it stands still is the moment it last moved.
    #[test]
    fn a_late_look_tells_a_stall_on_time() {
        let mut marks = Marks::default();
        marks.enter(Some(Subject::Home(Provider::Codex, "spare")));
        let moved = marks.moved.unwrap();
        assert!(
            marks
                .stall(STILL, moved.at + Duration::from_secs(1))
                .is_none()
        );
        let late = moved.at + Duration::from_secs(35);
        let stall = marks.stall(STILL, late).expect("the read stands still");
        assert_eq!(stall.subject, "codex:spare");
        assert_eq!(stall.since_ms, moved.at_ms);
        assert!(marks.stall(GIVE_UP, late).is_some(), "a one-shot gives up");
    }

    /// A folder's name may hold any character: what is shown of it stays one
    /// line of printable text, and a long path keeps its beginning and end.
    #[test]
    fn a_subject_is_shown_on_one_line_and_bounded() {
        let mut marks = Marks::default();
        let odd = Path::new("/srv/share/a\nline\u{7f}\u{2028}.codex");
        marks.enter(Some(Subject::Folder(odd)));
        let stall = marks.stall(Duration::ZERO, Instant::now()).unwrap();
        assert!(
            stall.subject.ends_with("/srv/share/a line  .codex"),
            "{:?}",
            stall.subject
        );
        let line = gave_up(GIVE_UP, &stall);
        assert!(!line.contains(char::is_control), "{line:?}");
        let long = format!("/srv/{}.codex", "deep/".repeat(100));
        marks.enter(Some(Subject::Folder(Path::new(&long))));
        let stall = marks.stall(Duration::ZERO, Instant::now()).unwrap();
        assert_eq!(stall.subject.chars().count(), SUBJECT_MAX);
        assert!(
            stall.subject.starts_with("the folder ") && stall.subject.contains("srv"),
            "{}",
            stall.subject
        );
        assert!(stall.subject.ends_with("deep/.codex"), "{}", stall.subject);
        assert!(stall.subject.contains('…'));
        marks.leave();
        let stall = marks.stall(Duration::ZERO, Instant::now()).unwrap();
        assert!(stall.subject.ends_with("line  .codex"), "{}", stall.subject);
        marks.leave();
        marks.enter(None);
        marks.enter(Some(Subject::Folder(Path::new(&long))));
        marks.leave();
        let stall = marks.stall(Duration::ZERO, Instant::now()).unwrap();
        assert_eq!(stall.subject.chars().count(), SUBJECT_MAX);
        assert!(stall.subject.starts_with("a step after the folder "));
    }

    #[test]
    fn a_thread_without_a_watch_reads_unwatched() {
        let watch = Watch::new();
        let other = std::thread::spawn(|| reading(Subject::Processes, || 7));
        assert_eq!(other.join().unwrap(), 7);
        {
            let _watched = watch.install();
        }
        reading(Subject::Processes, || {
            watch.expire(STILL);
            assert!(watch.still(Duration::ZERO).is_none());
        });
    }

    /// A stall is told once, while the read stands still, and a new stall
    /// of the same subject is told again.
    #[test]
    fn each_stall_is_told_once_before_the_pass_reads_on() {
        let watch = Watch::new();
        let told = Arc::new(Mutex::new(Vec::new()));
        let teller = {
            let (watch, told) = (Arc::clone(&watch), Arc::clone(&told));
            std::thread::spawn(move || {
                tell_stalls(&watch, |stall| {
                    told.lock().unwrap().push(stall.subject.clone());
                });
            })
        };
        let first = watch.hold("codex:spare");
        let pass = {
            let watch = Arc::clone(&watch);
            let told = Arc::clone(&told);
            std::thread::spawn(move || {
                let _watched = watch.install();
                for _ in 0..2 {
                    reading(Subject::Home(Provider::Codex, "spare"), || {});
                    told.lock().unwrap().push("read".into());
                }
            })
        };
        let count = |n: usize| {
            let told = Arc::clone(&told);
            move || told.lock().unwrap().len() >= n
        };
        first.entered();
        watch.expire(STILL);
        until("the first stall was not told", count(1));
        // Seen again, and still told once.
        until("the teller did not wait for a move", || watch.told());
        let second = watch.hold("codex:spare");
        first.release();
        second.entered();
        watch.expire(STILL);
        until("the second stall was not told", count(3));
        second.release();
        pass.join().unwrap();
        watch.close();
        teller.join().unwrap();
        assert_eq!(
            *told.lock().unwrap(),
            ["codex:spare", "read", "codex:spare", "read"]
        );
    }

    /// A watcher waits without a deadline while no mark stands, and parks
    /// again when it returns with nothing changed, as a wait may; a mark
    /// entered wakes it and gives it a deadline, a stall it has told makes
    /// it wait for a move, which wakes it, and a close ends its wait. A read
    /// that answers wakes nothing.
    #[test]
    fn a_watcher_waits_without_a_deadline_while_nothing_is_read() {
        let mut marks = Marks::default();
        let now = Instant::now();
        let park = |marks: &Marks| matches!(marks.look(STILL, now, None), Look::Park);
        assert!(park(&marks), "nothing is read");
        marks.parked = true;
        assert!(park(&marks), "a return with nothing changed parks again");
        assert!(marks.enter(None), "an entered mark wakes it");
        let moved = marks.moved.unwrap().at;
        assert!(matches!(marks.look(STILL, now, None), Look::Until(due) if due == moved + STILL));
        assert!(
            !marks.enter(Some(Subject::Processes)),
            "a read wakes no one"
        );
        assert!(!marks.leave(), "nor does its answer");
        let later = Instant::now() + STILL;
        let Look::Act(stall) = marks.look(STILL, later, None) else {
            panic!("the mark stood still");
        };
        assert!(matches!(
            marks.look(STILL, later, Some(&stall)),
            Look::Moved
        ));
        marks.told = true;
        assert!(marks.leave(), "a move of the told stall wakes it");
        assert!(park(&marks), "nothing is read again");
        marks.closed = true;
        assert!(matches!(marks.look(STILL, now, None), Look::Closed));
    }
}
