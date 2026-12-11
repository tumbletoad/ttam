//! `ttam query`: one pass per `get`, on one collector, for a consumer that
//! talks over standard input and output.

use super::lines::{self, ErrorCode, Get, Received, Refusal, Request};
use super::output::Output;
use super::{EndReason, Ending, Event, OUTPUT_STALL};
use crate::collector::{Collector, DEFAULT_GAP};
use crate::live_usage::Admission;
use crate::model::{Snapshot, UsageMode};
use crate::settings::Settings;
use crate::watch::Watch;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};

/// The requests taken and not yet answered: one served, one waiting.
#[derive(Default)]
struct Outstanding(AtomicUsize);

impl Outstanding {
    const MAX: usize = 2;

    fn take(&self) -> bool {
        self.0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < Self::MAX).then_some(n + 1)
            })
            .is_ok()
    }

    fn answered(&self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve requests until the end, as `program`, which names itself on
/// standard error. `settings` decides whether live usage can be permitted
/// at all; each request decides whether its pass permits it.
pub fn run(settings: Settings, program: &'static str) -> io::Result<Infallible> {
    let stop = Arc::new(AtomicBool::new(false));
    let (events, received) = mpsc::channel();
    let (ending, exit) = Ending::exiting(stop, events.clone());
    super::watch_signals(&ending)?;
    let output = Output::start(io::stdout(), ending.clone(), OUTPUT_STALL);
    let queued = output.clone();
    exit.start(program, move |deadline| queued.drain(deadline));
    output.send(lines::hello());
    let outstanding = Arc::new(Outstanding::default());
    super::spawn("ttam-query-input", &ending, {
        let (output, ending, outstanding) = (output.clone(), ending.clone(), outstanding.clone());
        move || read_requests(io::stdin(), &output, &ending, &events, &outstanding)
    })?;
    let watch = Watch::new();
    let answering = Arc::default();
    super::tell_waiting(&watch, &output, &ending, Arc::clone(&answering))?;
    // A consumer's next pass may come a minute later, or never, so a
    // queue of usage queries would hardly move.
    super::build(settings, Admission::AtOnce, &ending, DEFAULT_GAP, &watch)?;
    let serving = Serving {
        output: &output,
        ending: &ending,
        outstanding: &outstanding,
        answering: &answering,
    };
    serving.serve(&received, &watch, Collector::collect_with);
    super::wait_for_exit()
}

/// What the loop that serves answers with.
struct Serving<'a> {
    output: &'a Output,
    ending: &'a Ending,
    outstanding: &'a Outstanding,
    /// The ID of the request whose pass, or whose wait for the collector,
    /// runs now, for a `waiting` line.
    answering: &'a Mutex<Option<lines::RequestId>>,
}

impl Serving<'_> {
    /// Answer each request taken with a pass that `pass` makes, in the
    /// order taken, once the collector is ready, until the end, with what
    /// the passes read watched by `watch`.
    fn serve(
        &self,
        received: &mpsc::Receiver<Event>,
        watch: &Arc<Watch>,
        mut pass: impl FnMut(&mut Collector, UsageMode) -> Snapshot,
    ) {
        let _watched = watch.install();
        let mut collector: Option<Box<Collector>> = None;
        // Requests taken before the collector was ready, in the order read.
        let mut waiting = VecDeque::new();
        while let Ok(event) = received.recv() {
            match event {
                Event::Ready(built) => collector = Some(built),
                Event::Get(get) => waiting.push_back(get),
                Event::End => break,
            }
            let Some(collector) = collector.as_deref_mut() else {
                // The first request taken waits for the collector.
                self.answer_to(waiting.front().map(|get: &Get| get.id));
                continue;
            };
            while !self.ending.ended()
                && let Some(get) = waiting.pop_front()
            {
                self.answer_to(Some(get.id));
                self.answer(collector, get, &mut pass);
            }
            if self.ending.ended() {
                break;
            }
        }
    }

    fn answer_to(&self, id: Option<lines::RequestId>) {
        *self
            .answering
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = id;
    }

    /// One pass for `get`, and its answer unless the interface ended
    /// during it.
    fn answer(
        &self,
        collector: &mut Collector,
        get: Get,
        pass: &mut impl FnMut(&mut Collector, UsageMode) -> Snapshot,
    ) {
        let Self {
            output,
            ending,
            outstanding,
            ..
        } = *self;
        let usage = match get.usage {
            UsageMode::Live if collector.queries_usage() => UsageMode::Live,
            _ => UsageMode::Cached,
        };
        let snapshot = pass(collector, usage);
        // Before the answer is queued: a consumer that has it may ask again at
        // once, and must not meet `busy` for a request already answered.
        outstanding.answered();
        if !ending.ended() {
            output.send(lines::snapshot(
                Some(get.id),
                collector.settling(),
                usage,
                &snapshot,
            ));
        }
    }
}

/// Read requests apart from the pass, so an end counts as soon as it is
/// read. Errors and `busy` are answered from here, without waiting for the
/// pass, and an answer that waits for room in the output holds the reading
/// back: input is read no faster than the output takes the answers.
fn read_requests(
    input: impl Read,
    output: &Output,
    ending: &Ending,
    events: &mpsc::Sender<Event>,
    outstanding: &Outstanding,
) {
    let mut input = BufReader::new(input);
    let mut first = true;
    loop {
        let line = match next_line(&mut input, lines::REQUEST_MAX_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => return ending.end(EndReason::InputClosed),
            Err(_) => return ending.end(EndReason::InputFailed),
        };
        match received(&line, std::mem::take(&mut first)) {
            Received::Blank => {}
            Received::Request(Request::End) => return ending.end(EndReason::EndRequest),
            Received::Request(Request::Get(get)) if outstanding.take() => {
                let _ = events.send(Event::Get(get));
            }
            Received::Request(Request::Get(get)) => output.send(lines::error(Refusal {
                id: Some(get.id),
                code: ErrorCode::Busy,
            })),
            Received::Refused(refusal) => output.send(lines::error(refusal)),
        }
        if ending.ended() {
            return;
        }
    }
}

/// What one framed line of input says; `first` is whether it is the first.
fn received(line: &Line, first: bool) -> Received {
    let line = match line {
        Line::Text(line) => line.as_slice(),
        Line::TooLong => {
            return Received::Refused(Refusal {
                id: None,
                code: ErrorCode::TooLong,
            });
        }
    };
    // RFC 8259 lets a parser ignore a byte order mark, and some writers,
    // such as .NET's UTF-8 StreamWriter, put one before their first line.
    let line = match line.strip_prefix("\u{feff}".as_bytes()) {
        Some(rest) if first => rest,
        _ => line,
    };
    lines::parse(line)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Line {
    /// A line without its line end.
    Text(Vec<u8>),
    /// A line longer than the bound, read to its end and dropped.
    TooLong,
}

/// The line being read: its bytes so far, as long as they can still be a
/// request with its line end, `max + 1` bytes.
#[derive(Default)]
struct Partial {
    kept: Vec<u8>,
    /// The line has more bytes than that, and none are kept.
    over: bool,
}

impl Partial {
    /// The line these bytes are, ended by `\n` when `newline`, else by the
    /// end of input. A `\r` is part of the line end only directly before
    /// the `\n`, and the line end is not counted against `max`.
    fn close(self, newline: bool, max: usize) -> Line {
        let mut line = self.kept;
        if newline && line.ends_with(b"\r") {
            line.pop();
        }
        if self.over || line.len() > max {
            Line::TooLong
        } else {
            Line::Text(line)
        }
    }
}

/// Frame the input `bytes` that follow what `line` holds: how many of them
/// belong to it, and the line, once its `\n` is among them.
fn frame(line: &mut Partial, bytes: &[u8], max: usize) -> (usize, Option<Line>) {
    let newline = bytes.iter().position(|&byte| byte == b'\n');
    let body = &bytes[..newline.unwrap_or(bytes.len())];
    if line.over || line.kept.len() + body.len() > max + 1 {
        line.over = true;
        line.kept = Vec::new();
    } else {
        line.kept.extend_from_slice(body);
    }
    match newline {
        Some(at) => (at + 1, Some(std::mem::take(line).close(true, max))),
        None => (bytes.len(), None),
    }
}

/// The next line of input, of at most `max` bytes without its line end, or
/// `None` at the end of input. A last line without a line end still counts.
fn next_line(input: &mut impl BufRead, max: usize) -> io::Result<Option<Line>> {
    let mut line = Partial::default();
    loop {
        let bytes = match input.fill_buf() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if bytes.is_empty() {
            let empty = !line.over && line.kept.is_empty();
            return Ok((!empty).then(|| line.close(false, max)));
        }
        let (used, framed) = frame(&mut line, bytes, max);
        input.consume(used);
        if framed.is_some() {
            return Ok(framed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::lines::reference::{self, Written, WrittenId, escaped, quoted};
    use super::super::output::QUEUE_LINES;
    use super::*;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    /// Input that arrives in these pieces, one per read.
    struct Pieces(VecDeque<Vec<u8>>);

    impl Pieces {
        /// `stream` cut at `cuts`.
        fn cut(stream: &[u8], cuts: &[usize]) -> Self {
            let mut cuts: Vec<usize> = cuts.iter().map(|&cut| cut.min(stream.len())).collect();
            cuts.sort_unstable();
            let mut pieces = VecDeque::new();
            let mut from = 0;
            for cut in cuts.into_iter().chain([stream.len()]) {
                if cut > from {
                    pieces.push_back(stream[from..cut].to_vec());
                    from = cut;
                }
            }
            Self(pieces)
        }
    }

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let n = {
                let bytes = self.fill_buf()?;
                let n = bytes.len().min(buffer.len());
                buffer[..n].copy_from_slice(&bytes[..n]);
                n
            };
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for Pieces {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Ok(self.0.front().map_or(&[], Vec::as_slice))
        }
        fn consume(&mut self, n: usize) {
            if let Some(piece) = self.0.front_mut() {
                piece.drain(..n);
                if piece.is_empty() {
                    self.0.pop_front();
                }
            }
        }
    }

    /// The lines of `stream` as the reference says, read in one go: a `\n`
    /// ends each, together with a `\r` directly before it; whatever follows
    /// the last `\n` is a line too; a line over `max` bytes is too long.
    fn framed(stream: &[u8], max: usize) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut rest = stream;
        while !rest.is_empty() {
            let (line, after) = match rest.iter().position(|&byte| byte == b'\n') {
                Some(at) => {
                    let line = &rest[..at];
                    (line.strip_suffix(b"\r").unwrap_or(line), &rest[at + 1..])
                }
                None => (rest, &rest[rest.len()..]),
            };
            lines.push(if line.len() > max {
                Line::TooLong
            } else {
                Line::Text(line.to_vec())
            });
            rest = after;
        }
        lines
    }

    fn read_all(mut input: impl BufRead, max: usize) -> Vec<Line> {
        let mut lines = Vec::new();
        while let Some(line) = next_line(&mut input, max).unwrap() {
            lines.push(line);
        }
        assert_eq!(next_line(&mut input, max).unwrap(), None, "the end stays");
        lines
    }

    /// A request of `size` bytes, padded with spaces as JSON allows.
    fn request(size: usize) -> Vec<u8> {
        let mut line = br#"{"id":7,"type":"x"}"#.to_vec();
        line.resize(size.max(line.len()), b' ');
        line.truncate(size);
        line
    }

    /// Requests of one byte under, at and one over the bound, ended by
    /// `\n`, `\r\n`, a `\r` and more bytes, a `\r` and the end of input, or
    /// the end of input alone, each cut at every point where a rule could
    /// change: all of them for a small bound, the edges for the real one.
    #[test]
    fn every_line_end_at_the_bound_frames_as_the_reference_says() {
        let mut cases = 0;
        for max in [8, lines::REQUEST_MAX_BYTES] {
            for size in [max - 1, max, max + 1] {
                let payload = request(size);
                let fits = |extra: usize| size + extra <= max;
                let text = |extra: &[u8]| Line::Text([&payload[..], extra].concat());
                let next = Line::Text(b"next".to_vec());
                let line = |fits: bool, line: Line| if fits { line } else { Line::TooLong };
                // What the rules say of each case, apart from the model.
                let ends: [(&[u8], Vec<Line>); 5] = [
                    (b"\nnext\n", vec![line(fits(0), text(b"")), next.clone()]),
                    (b"\r\nnext\n", vec![line(fits(0), text(b"")), next.clone()]),
                    (b"\rx\nnext\n", vec![line(fits(2), text(b"\rx")), next]),
                    (b"\r", vec![line(fits(1), text(b"\r"))]),
                    (b"", vec![line(fits(0), text(b""))]),
                ];
                for (end, expected) in ends {
                    let stream = [&payload[..], end].concat();
                    assert_eq!(framed(&stream, max), expected, "the model, {size} {end:?}");
                    let mut points: Vec<usize> = if max < 64 {
                        (0..=stream.len()).collect()
                    } else {
                        [
                            0,
                            1,
                            max - 1,
                            max,
                            max + 1,
                            max + 2,
                            size + 1,
                            size + 2,
                            size + 3,
                        ]
                        .into_iter()
                        .chain([stream.len() - 1, stream.len()])
                        .collect()
                    };
                    points.sort_unstable();
                    points.dedup();
                    let mut cuts: Vec<Vec<usize>> = vec![vec![], (1..stream.len()).collect()];
                    for (i, &a) in points.iter().enumerate() {
                        cuts.push(vec![a]);
                        for &b in &points[i + 1..] {
                            cuts.push(vec![a, b]);
                        }
                    }
                    for cut in cuts {
                        let lines = read_all(Pieces::cut(&stream, &cut), max);
                        assert!(lines == expected, "{size} bytes, {end:?}, cut at {cut:?}");
                        cases += 1;
                    }
                }
            }
        }
        assert!(cases > 1_000, "{cases}");
        // The case a review found: one request of 65,536 bytes and a `\r`
        // the end of input follows is one byte too long.
        let mut stream = request(lines::REQUEST_MAX_BYTES);
        stream.push(b'\r');
        let lines = read_all(Pieces::cut(&stream, &[]), lines::REQUEST_MAX_BYTES);
        assert_eq!(
            lines
                .iter()
                .map(|line| received(line, true))
                .collect::<Vec<_>>(),
            [Received::Refused(Refusal {
                id: None,
                code: ErrorCode::TooLong
            })]
        );
        // The byte order mark that the first line may carry counts against
        // the bound: with it, a request fits only when it leaves room.
        for (size, fits) in [
            (lines::REQUEST_MAX_BYTES - 3, true),
            (lines::REQUEST_MAX_BYTES - 2, false),
        ] {
            let stream = ["\u{feff}".as_bytes(), &request(size), b"\n"].concat();
            let lines = read_all(Pieces::cut(&stream, &[]), lines::REQUEST_MAX_BYTES);
            let answer = received(&lines[0], true);
            let id = match &answer {
                Received::Refused(refusal) => refusal.id,
                other => panic!("{other:?}"),
            };
            assert_eq!(
                id.is_some(),
                fits,
                "{size} bytes after the mark: {answer:?}"
            );
        }
    }

    /// splitmix64: seeded, so a failure names the input that made it.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn one_in(&mut self, n: usize) -> bool {
            self.below(n) == 0
        }
        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len())]
        }
    }

    /// One request line from a small grammar of objects and other JSON,
    /// its bytes without a line end, and the answer the reference gives
    /// it, which a test can know because it wrote the line.
    fn generated(random: &mut Random, max: usize) -> (Vec<u8>, Received) {
        use ErrorCode::*;
        let refused = |code| Received::Refused(Refusal { id: None, code });
        match random.below(8) {
            0 => {
                let blank: String = (0..random.below(4))
                    .map(|_| random.pick(&[' ', '\t', '\r']))
                    .collect();
                return (blank.into_bytes(), Received::Blank);
            }
            1 => {
                let bad: &[&[u8]] = &[
                    b"not json",
                    b"{",
                    br#"{"id":1,"type":"get""#,
                    br#"{"\x":1}"#,
                    b"\x0c",
                    b" \x0b ",
                    b"\xff\xfe",
                    br#"{"id":1}}"#,
                ];
                return (random.pick(bad).to_vec(), refused(BadJson));
            }
            2 => {
                let other: &[&[u8]] = &[
                    b"[1,2]",
                    b"42",
                    br#""get""#,
                    b"null",
                    b"true",
                    br#"[{"id":1,"type":"get"}]"#,
                ];
                return (random.pick(other).to_vec(), refused(BadRequest));
            }
            _ => {}
        }
        let ids: &[(&str, WrittenId)] = &[
            ("7", WrittenId::Id(7)),
            ("-0", WrittenId::Id(0)),
            ("70e-1", WrittenId::Id(7)),
            ("-9007199254740991", WrittenId::Id(-9_007_199_254_740_991)),
            ("1.5", WrittenId::NoId),
            ("9007199254740992", WrittenId::NoId),
            ("1e1000", WrittenId::NoId),
            (r#""7""#, WrittenId::NoId),
            (r#""\ud800""#, WrittenId::NoId),
            ("null", WrittenId::NoId),
            ("[7]", WrittenId::NoId),
        ];
        let kinds: &[(&str, Written)] = &[
            (r#""get""#, Written::Text("get")),
            (r#""end""#, Written::Text("end")),
            (r#""nope""#, Written::Text("nope")),
            ("\"\u{feff}get\"", Written::Text("\u{feff}get")),
            (r#""\ud800""#, Written::NoText),
            ("1", Written::NotString),
            ("null", Written::NotString),
            ("{}", Written::NotString),
        ];
        let usages: &[(&str, Written)] = &[
            (r#""cached""#, Written::Text("cached")),
            (r#""live""#, Written::Text("live")),
            (r#""sometimes""#, Written::Text("sometimes")),
            (r#""\udc00""#, Written::NoText),
            ("null", Written::NotString),
            ("true", Written::NotString),
        ];
        let ignored: &[&str] = &[
            "1",
            "1e1000",
            "-1e-1000",
            "[[[[[[[[]]]]]]]]",
            r#"{"id":1,"type":"end"}"#,
            r#""\ud800""#,
            r#""type""#,
            // A byte order mark inside a string is JSON.
            "\"\u{feff}\"",
        ];
        // A string as written, or with one character as a `\u` escape.
        let spell = |random: &mut Random, text: &str| {
            let text = if text.starts_with('"') {
                serde_json::from_str::<String>(text).ok()
            } else {
                None
            };
            match text {
                Some(text) if !text.is_empty() && random.one_in(3) => {
                    escaped(&text, random.below(text.chars().count()))
                }
                Some(text) => quoted(&text),
                None => String::new(),
            }
        };
        let value = |random: &mut Random, text: &str| match spell(random, text) {
            spelled if spelled.is_empty() => text.to_owned(),
            spelled => spelled,
        };
        let space = |random: &mut Random| random.pick(&["", "", " ", "\t", "\r", " \t"]);
        let (mut id, mut kind, mut usage) = (WrittenId::Absent, Written::Absent, Written::Absent);
        let mut members = Vec::new();
        for _ in 0..random.below(6) {
            let (name, text) = match random.below(5) {
                0 => {
                    let (text, written) = random.pick(ids);
                    id = written;
                    (r#""id""#, text)
                }
                1 | 2 => {
                    let (text, written) = random.pick(kinds);
                    kind = written;
                    (r#""type""#, text)
                }
                3 => {
                    let (text, written) = random.pick(usages);
                    usage = written;
                    (r#""usage""#, text)
                }
                _ => (
                    random.pick(&[
                        r#""extra""#,
                        r#""ID""#,
                        r#""Type""#,
                        r#""\ud800""#,
                        r#""\udc00id""#,
                        r#""""#,
                    ]),
                    random.pick(ignored),
                ),
            };
            let name = match name {
                r#""\ud800""# | r#""\udc00id""# => name.to_owned(),
                name => spell(random, name),
            };
            let value = value(random, text);
            let (a, b, c) = (space(random), space(random), space(random));
            members.push(format!("{a}{name}{b}:{c}{value}"));
        }
        let mut text = format!(
            "{}{{{}}}{}",
            space(random),
            members.join(","),
            space(random)
        );
        // Sometimes near the bound, by a field ttam does not read.
        if random.one_in(24) {
            let target = max - 2 + random.below(5);
            let head = text.len() + r#","pad":"""#.len() - usize::from(members.is_empty());
            if let Some(pad) = target.checked_sub(head) {
                let close = text.rfind('}').unwrap();
                let comma = if members.is_empty() { "" } else { "," };
                text.insert_str(close, &format!(r#"{comma}"pad":"{}""#, "x".repeat(pad)));
                assert_eq!(text.len(), target);
            }
        }
        (text.into_bytes(), reference::answer(id, kind, usage))
    }

    /// Conversations of generated lines, written with random line ends and
    /// byte order marks and read in random pieces, get the answers a slow
    /// model of the reference gives: framing by [`framed`], the byte order
    /// mark of the first line skipped, every other line by
    /// [`reference::answer`].
    #[test]
    fn generated_conversations_get_the_answers_of_a_model_of_the_reference() {
        let max = lines::REQUEST_MAX_BYTES;
        for seed in 0..1_500_u64 {
            let mut random = Random(seed);
            let mut stream = Vec::new();
            let mut expected = Vec::new();
            let count = 1 + random.below(6);
            for n in 0..count {
                let (mut line, mut answer) = generated(&mut random, max);
                if random.one_in(if n == 0 { 3 } else { 12 }) {
                    line.splice(0..0, "\u{feff}".bytes());
                    if n > 0 {
                        answer = Received::Refused(Refusal {
                            id: None,
                            code: ErrorCode::BadJson,
                        });
                    }
                }
                let end: &[u8] = if n + 1 < count {
                    random.pick(&[&b"\n"[..], b"\r\n"])
                } else if line.is_empty() {
                    // Nothing before the end of input is no line.
                    b"\n"
                } else {
                    random.pick(&[&b"\n"[..], b"\r\n", b"", b"\r"])
                };
                stream.extend_from_slice(&line);
                stream.extend_from_slice(end);
                expected.push(answer);
            }
            let lines = framed(&stream, max);
            assert_eq!(lines.len(), expected.len(), "seed {seed}");
            let expected: Vec<Received> = lines
                .iter()
                .zip(expected)
                .map(|(line, answer)| match line {
                    Line::TooLong => Received::Refused(Refusal {
                        id: None,
                        code: ErrorCode::TooLong,
                    }),
                    Line::Text(_) => answer,
                })
                .collect();
            let cuts: Vec<usize> = (0..random.below(5))
                .map(|_| random.below(stream.len() + 1))
                .collect();
            let mut input = Pieces::cut(&stream, &cuts);
            let mut answers = Vec::new();
            while let Some(line) = next_line(&mut input, max).unwrap() {
                answers.push(received(&line, answers.is_empty()));
            }
            assert_eq!(
                answers,
                expected,
                "seed {seed}: {:?}",
                String::from_utf8_lossy(&stream[..stream.len().min(400)])
            );
        }
    }

    /// A sink that takes nothing until `open` is set.
    #[derive(Clone)]
    struct Held(Arc<AtomicBool>);

    impl io::Write for Held {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            while !self.0.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// How the interface ends when `input` is read while the output takes
    /// nothing, and when.
    fn ends_with_output_held(input: Vec<u8>, stall: Duration) -> (EndReason, Duration) {
        let (events, _received) = mpsc::channel();
        let (ending, exit) = Ending::exiting(Arc::new(AtomicBool::new(false)), events.clone());
        let open = Held(Arc::new(AtomicBool::new(false)));
        let output = Output::start(open.clone(), ending.clone(), stall);
        let began = Instant::now();
        std::thread::spawn(move || {
            read_requests(
                &input[..],
                &output,
                &ending,
                &events,
                &Outstanding::default(),
            )
        });
        let reason = exit.0.recv_timeout(Duration::from_secs(30)).unwrap();
        let took = began.elapsed();
        open.0.store(true, Ordering::SeqCst);
        (reason, took)
    }

    /// The end counts once it is read. Errors that fill the queue of a
    /// writer held by output that is not read hold the reading back, so an
    /// end behind them is not read: the stall ends the interface.
    #[test]
    fn an_end_counts_when_read_and_one_behind_a_full_queue_is_seen_at_the_stall() {
        let stall = Duration::from_millis(400);
        let burst = |errors: usize| {
            let mut input = "not json\n".repeat(errors);
            input.push_str("{\"type\":\"end\"}\n");
            input.into_bytes()
        };
        // One error held in a write and a queue full of them.
        let (reason, took) = ends_with_output_held(burst(1 + QUEUE_LINES), stall);
        assert_eq!(reason, EndReason::EndRequest);
        assert!(took < stall, "{took:?}");
        let (reason, took) = ends_with_output_held(burst(2 + QUEUE_LINES), stall);
        assert_eq!(reason, EndReason::OutputStalled);
        assert!(took >= stall, "{took:?}");
    }

    /// A request read from the input whose pass stands still on one read
    /// gets a `waiting` line that names it, and then its answer.
    #[test]
    fn a_waiting_line_names_the_request_whose_pass_stands_still() {
        use crate::model::Provider;
        use crate::watch::{STILL, Subject, reading};
        use std::io::Write as _;
        let (events, received) = mpsc::channel();
        let ending = Ending::new(Arc::new(AtomicBool::new(false)), events.clone());
        let sink = super::super::output::tests::Sink::default();
        let output = Output::start(sink.clone(), ending.clone(), OUTPUT_STALL);
        let outstanding = Arc::new(Outstanding::default());
        // The consumer's input: one request, and open until the end.
        let (input, mut consumer) = std::io::pipe().unwrap();
        consumer
            .write_all(
                b"{\"id\":7,\"type\":\"get\"}
",
            )
            .unwrap();
        let reading_input = {
            let (output, ending, outstanding) =
                (output.clone(), ending.clone(), outstanding.clone());
            std::thread::spawn(move || {
                read_requests(input, &output, &ending, &events, &outstanding)
            })
        };
        let watch = Watch::new();
        let answering = Arc::default();
        super::super::tell_waiting(&watch, &output, &ending, Arc::clone(&answering)).unwrap();
        let hold = watch.hold("codex:spare");
        let settings = Settings {
            homes: Default::default(),
            interval: Duration::from_secs(1),
            diagnostics: vec![],
            live_usage: Some(false),
            keychain: false,
            requests: true,
            programs: true,
            queries: Default::default(),
        };
        let collector = Box::new(Collector::new(settings, Admission::AtOnce));
        let serving = {
            let (output, ending, watch) = (output.clone(), ending.clone(), Arc::clone(&watch));
            std::thread::spawn(move || {
                let serving = Serving {
                    output: &output,
                    ending: &ending,
                    outstanding: &outstanding,
                    answering: &answering,
                };
                serving.serve(&received, &watch, |_, _| {
                    reading(Subject::Home(Provider::Codex, "spare"), Snapshot::empty)
                });
            })
        };
        ending.events.send(Event::Ready(collector)).unwrap();
        let lines = || -> Vec<serde_json::Value> {
            String::from_utf8(sink.written.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let until = |count: usize| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while lines().len() < count {
                assert!(Instant::now() < deadline, "{:?}", lines());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        hold.entered();
        watch.expire(STILL);
        until(1);
        hold.release();
        until(2);
        ending.end(EndReason::EndRequest);
        drop(consumer);
        serving.join().unwrap();
        reading_input.join().unwrap();
        let lines = lines();
        let told: Vec<_> = lines
            .iter()
            .map(|line| (line["type"].clone(), line["id"].clone()))
            .collect();
        assert_eq!(
            told,
            [("waiting".into(), 7.into()), ("snapshot".into(), 7.into())]
        );
        assert_eq!(lines[0]["subject"], "codex:spare");
    }

    /// Output that is not read fills the queue while a pass stands still,
    /// so its `waiting` line waits for room; at the output's deadline the
    /// run still ends, with the exit code of an end.
    #[test]
    fn a_waiting_line_that_waits_for_room_does_not_hold_the_end() {
        let out = crate::watch::test_support::child("machine::query::tests::stalled_child", "held");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert!(
            stderr.contains("ttam: standard output took no line for 10 seconds; ending"),
            "{stderr}"
        );
    }

    #[test]
    #[ignore = "a child of a_waiting_line_that_waits_for_room_does_not_hold_the_end"]
    fn stalled_child() {
        use crate::model::Provider;
        use crate::watch::{STILL, Subject, reading};
        if crate::watch::test_support::child_case().is_none() {
            return;
        }
        let (events, _received) = mpsc::channel();
        let (ending, exit) = Ending::exiting(Arc::new(AtomicBool::new(false)), events);
        let output = Output::start(
            Held(Arc::new(AtomicBool::new(false))),
            ending.clone(),
            OUTPUT_STALL,
        );
        let queued = output.clone();
        exit.start("ttam", move |deadline| queued.drain(deadline));
        // One line held in the write, and a full queue.
        for n in 0..=QUEUE_LINES {
            output.send(format!(
                "{n}
"
            ));
        }
        let waited = output.waited();
        let watch = Watch::new();
        super::super::tell_waiting(&watch, &output, &ending, Arc::default()).unwrap();
        crate::watch::test_support::stand_still(&watch, "codex:spare", STILL, false);
        let pass = Arc::clone(&watch);
        std::thread::spawn(move || {
            let _watched = pass.install();
            reading(Subject::Home(Provider::Codex, "spare"), || {});
        });
        crate::watch::test_support::until("the waiting line never waited for room", || {
            output.waited() > waited
        });
        output.expire(OUTPUT_STALL);
        super::super::wait_for_exit()
    }

    #[test]
    fn one_request_is_served_one_waits_and_a_third_is_busy() {
        let outstanding = Outstanding::default();
        assert!(outstanding.take() && outstanding.take());
        assert!(!outstanding.take());
        outstanding.answered();
        assert!(outstanding.take());
        assert!(!outstanding.take());
    }
}
