//! The confirmation every view shows before it ends a session's process:
//! its facts, its texts and outcomes, and the command line's question.
//! What is checked and how the process is ended is [`crate::kill`]'s.

use crate::kill::{Ends, Refusal, Target, UNOBSERVED, shown};
use crate::model::Snapshot;
use crate::platform::{self, Stop, TerminateReport, Termination};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// How long a confirmation must be on screen before it can confirm. A
/// confirmation that comes sooner, for example from a paste or keys typed
/// ahead, cancels.
pub const DWELL: Duration = Duration::from_millis(300);

/// The confirmation's heading, the same in every view.
pub const HEADING: &str = "End this agent's process?";
/// The confirmation's note when the data is the demo's.
pub const DEMO_NOTE: &str = "Demo data: confirming does nothing.";
/// What a confirmation does in the demo.
pub const DEMO_OUTCOME: &str = "demo data: nothing was killed";
/// What a view says when a confirmation comes while another action runs.
pub const BUSY: &str = "another kill is still running";
/// What the live view says when the system gives no thread to run a
/// confirmed kill on.
pub const NOT_STARTED: &str = "could not start the kill, nothing was ended";
/// What the live view says when a kill's thread failed before it reported.
pub const OUTCOME_UNKNOWN: &str =
    "the kill failed inside TTAM, whether the process ended is not known";

/// What a view says when it opens no confirmation, with the refusal's brief.
pub fn cannot(brief: &str) -> String {
    format!("cannot kill: {brief}")
}

/// What a view says when a confirmation closes without acting: why, when
/// the person did not choose it.
pub fn cancelled(why: Option<&str>) -> String {
    match why {
        None => "kill cancelled".into(),
        Some(why) => format!("kill cancelled: {why}"),
    }
}

/// [`UNOBSERVED`] for a row whose home, labelled `label`, the pass could not
/// look at.
pub fn unobserved_in(label: &str) -> String {
    format!("{UNOBSERVED}: home {label:?} could not be looked at")
}

/// Why a confirmation of `target` closes when its row is not in `snapshot`.
pub fn unobserved(snapshot: &Snapshot, target: &Target) -> String {
    match snapshot
        .homes
        .iter()
        .find(|home| home.id == target.home_id && home.present.is_none())
    {
        Some(home) => unobserved_in(&home.label),
        None => UNOBSERVED.into(),
    }
}

/// What a view says while it ends `pid`.
pub fn ending(pid: u32) -> String {
    format!("ending pid {pid}…")
}

/// Why the browser view's server refused a request to end a session, by the
/// refusal's reason, for those that can meet the page's own requests.
pub const PAGE_REFUSALS: [(&str, &str); 5] = [
    ("busy", BUSY),
    ("changed", "the row has changed since it was shown"),
    ("ticket", "the confirmation is no longer valid"),
    ("starting", "ttam web has no fresh snapshot yet"),
    ("shutting_down", "ttam web is stopping"),
];
/// Why the browser view opens no confirmation when no answer of its run
/// came.
pub const PAGE_NO_ANSWER: &str = "no answer from this run";
/// What the browser view says when no answer of its run came to a confirm:
/// the request may or may not have acted.
pub const PAGE_UNKNOWN: &str = "No answer from this run: the outcome is not known.";

/// A view that has not read this monitor's ancestors cannot tell whether a
/// row's process is one of them.
pub const NO_LINEAGE: Refusal = Refusal::Unverified(
    "this monitor's own process tree is not read, so whether the process is this monitor or one of its ancestors is not known",
    "this monitor's own process tree is not read",
);

/// Starts `work` on a thread of its own named `name`, or says why it could
/// not. Tests stand in one that cannot start.
pub(crate) type Spawn = fn(&str, Box<dyn FnOnce() + Send>) -> io::Result<()>;

/// [`Spawn`] on a new thread.
pub(crate) fn spawn(name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(work)
        .map(drop)
}

/// This monitor's ancestors, read once off the calling thread: `read` reads
/// the whole process table. The platform reads them again before it acts.
/// The read is best effort: a thread that cannot start, or a read that
/// fails or panics, leaves them unset, and every offer is refused with
/// [`NO_LINEAGE`].
pub(crate) fn read_lineage(
    spawn: Spawn,
    read: impl FnOnce() -> Option<Vec<u32>> + Send + 'static,
) -> Arc<OnceLock<Vec<u32>>> {
    let lineage = Arc::new(OnceLock::new());
    let set = Arc::clone(&lineage);
    let _ = spawn(
        "ttam-lineage",
        Box::new(move || {
            if let Some(read) = read() {
                let _ = set.set(read);
            }
        }),
    );
    lineage
}

/// The stop a confirmation offers when `asked` is wanted: forced where the
/// platform cannot stop a process gracefully.
pub fn stop(asked: Stop, graceful: bool) -> Stop {
    if graceful { asked } else { Stop::Forced }
}

/// How a stop is delivered, in words. `graceful` is whether the platform
/// can stop a process gracefully at all.
pub fn stop_text(stop: Stop, graceful: bool) -> &'static str {
    match (graceful, stop) {
        (false, _) => "forced (Windows has only forced termination)",
        (true, Stop::Graceful) => "SIGTERM (graceful)",
        (true, Stop::Forced) => "SIGKILL (forced)",
    }
}

/// What else ends with the process: rows that run inside it, by kind.
pub fn ends_text(ends: &Ends) -> String {
    let parts: Vec<String> = [
        (ends.subagents.len(), "subagent", "subagents"),
        (
            ends.workflow_members.len(),
            "workflow member",
            "workflow members",
        ),
        (ends.child_threads.len(), "child thread", "child threads"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect();
    if parts.is_empty() {
        "nothing else".into()
    } else {
        parts.join(", ")
    }
}

/// The facts a confirmation shows, as label and value. A suspended process
/// adds a note before Stop when the stop is graceful.
pub fn facts(
    target: &Target,
    stop: Stop,
    graceful: bool,
    now_ms: u64,
) -> Vec<(&'static str, String)> {
    let mut pid = target.process.pid.to_string();
    if let Some(started) = target.started_at_ms {
        // The UP column's format.
        pid.push_str(&format!(
            ", up {}",
            crate::ui::age(now_ms.saturating_sub(started))
        ));
    }
    let mut facts = vec![
        ("Agent", shown(&target.name)),
        ("Provider", target.provider.label().into()),
        (
            "Project",
            target
                .project
                .as_deref()
                .map_or_else(|| "unknown".into(), shown),
        ),
        ("PID", pid),
        ("Also ends", ends_text(&target.ends_with)),
    ];
    if target.suspended && graceful && stop == Stop::Graceful {
        facts.push((
            "Note",
            "suspended, so SIGTERM waits until it resumes. A forced stop does not wait.".into(),
        ));
    }
    facts.push(("Stop", stop_text(stop, graceful).into()));
    facts
}

/// What was sent, by name.
fn sent_text(stop: Stop) -> &'static str {
    match (platform::GRACEFUL_STOP, stop) {
        (false, _) => "Forced termination",
        (true, Stop::Graceful) => "SIGTERM",
        (true, Stop::Forced) => "SIGKILL",
    }
}

/// The result in a few words, for the live view's footer.
pub fn outcome_brief(target: &Target, stop: Stop, report: &TerminateReport) -> String {
    let pid = target.process.pid;
    match &report.outcome {
        Termination::Ended => format!("ended pid {pid} ({})", shown(&target.name)),
        Termination::Sent => format!("{} sent to pid {pid}, not exited yet", sent_text(stop)),
        Termination::IdentityChanged => {
            format!("pid {pid} is another process now, nothing sent")
        }
        Termination::AlreadyGone => format!("pid {pid} had already ended"),
        Termination::AccessDenied => format!("access denied for pid {pid}, nothing sent"),
        Termination::Refused(reason) => format!("refused: pid {pid} is {reason}"),
        Termination::Unsupported => "unsupported on this system, nothing sent".into(),
        Termination::Failed(error) => format!("could not end pid {pid}: {}", shown(error)),
    }
}

/// The result in one sentence, and whether the process was stopped.
pub fn outcome_text(target: &Target, stop: Stop, report: &TerminateReport) -> (String, bool) {
    let pid = target.process.pid;
    let who = format!("{} · {}", target.provider.label(), shown(&target.name));
    let sent = sent_text(stop);
    let (text, ok) = match &report.outcome {
        Termination::Ended => (format!("Ended pid {pid} ({who})."), true),
        Termination::Sent => (
            format!("Sent {sent} to pid {pid} ({who}); it has not exited yet."),
            true,
        ),
        Termination::IdentityChanged => (
            format!(
                "Refused: pid {pid} is no longer the same process (its creation time changed). Nothing was sent."
            ),
            false,
        ),
        Termination::AlreadyGone => (
            format!("pid {pid} ({who}) had already ended. Nothing was sent."),
            false,
        ),
        Termination::AccessDenied => (
            format!("Access denied for pid {pid} ({who}). Nothing was sent."),
            false,
        ),
        Termination::Refused(reason) => (
            format!("Refused: pid {pid} is {reason}. Nothing was sent."),
            false,
        ),
        Termination::Unsupported => (
            "Ending a process is unsupported on this operating system. Nothing was sent.".into(),
            false,
        ),
        Termination::Failed(error) => {
            (format!("Could not end pid {pid}: {}.", shown(error)), false)
        }
    };
    (text, ok)
}

/// The command line's confirmation: print the facts on `prompt` and,
/// without `--yes`, ask there. Only `y` or `yes` confirms. Returns whether
/// to act; when it does not, `out` says so. Without a terminal for input and
/// the question, and without `--yes`, it refuses.
#[allow(clippy::too_many_arguments)]
pub fn confirm(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    input: &mut dyn BufRead,
    prompt: &mut dyn Write,
    out: &mut dyn Write,
    now_ms: u64,
) -> io::Result<bool> {
    writeln!(prompt, "This ends the agent's process:")?;
    for (label, value) in facts(target, stop, platform::GRACEFUL_STOP, now_ms) {
        writeln!(prompt, "  {label:<10} {value}")?;
    }
    if yes {
        return Ok(true);
    }
    if !interactive {
        writeln!(
            out,
            "Not confirmed: input or standard error is not a terminal. Pass --yes to confirm. Nothing was killed."
        )?;
        return Ok(false);
    }
    write!(prompt, "Kill? [y/N] ")?;
    prompt.flush()?;
    let mut answer = String::new();
    io::Read::take(&mut *input, 64).read_line(&mut answer)?;
    // Only a complete line counts. An answer cut at the limit, or ended
    // without a newline, may hold more than was read.
    let confirmed = answer.ends_with('\n')
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if !confirmed {
        writeln!(out, "Cancelled. Nothing was killed.")?;
    }
    Ok(confirmed)
}

/// Confirm, check through `recheck` that the target still stands (see
/// [`crate::kill::still_stands`]), then act through `act` and print the
/// result on `out`. Returns whether the process was stopped. `act` is
/// [`crate::kill::execute`] outside tests. The facts and the question go to
/// `prompt`, the terminal's standard error, so that `out` carries only the
/// result: a command that gives up in a check has written nothing there.
/// With `yes` the facts are the record of what is ended, on `out` after the
/// act.
#[allow(clippy::too_many_arguments)]
pub fn run(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    input: &mut dyn BufRead,
    prompt: &mut dyn Write,
    out: &mut dyn Write,
    now_ms: u64,
    recheck: impl FnOnce(&Target) -> Result<(), String>,
    act: impl FnOnce(&Target, Stop) -> TerminateReport,
) -> io::Result<bool> {
    let mut held = Vec::new();
    let facts: &mut dyn Write = if yes { &mut held } else { &mut *prompt };
    if !confirm(target, stop, yes, interactive, input, facts, out, now_ms)? {
        return Ok(false);
    }
    if let Err(why) = recheck(target) {
        out.write_all(&held)?;
        writeln!(out, "Cancelled: {}. Nothing was killed.", shown(&why))?;
        return Ok(false);
    }
    let report = act(target, stop);
    let (text, ok) = outcome_text(target, stop, &report);
    // The act is done: an error now still says what it did.
    out.write_all(&held)
        .and_then(|()| writeln!(out, "{text}"))
        .map_err(|error| io::Error::new(error.kind(), format!("{error}; {text}")))?;
    Ok(ok)
}

/// [`run`] on the terminal: the facts and the question on standard error,
/// the result on standard output. Neither stays locked across a check, so
/// that a command that gives up in one can say so.
pub fn on_terminal(
    target: &Target,
    stop: Stop,
    yes: bool,
    interactive: bool,
    recheck: impl FnOnce(&Target) -> Result<(), String>,
    act: impl FnOnce(&Target, Stop) -> TerminateReport,
) -> io::Result<bool> {
    let mut out = io::stdout();
    let stopped = run(
        target,
        stop,
        yes,
        interactive,
        &mut io::stdin().lock(),
        &mut io::stderr(),
        &mut out,
        crate::model::now_ms(),
        recheck,
        act,
    )?;
    out.flush()?;
    Ok(stopped)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::kill;
    use crate::model::{ProcessKey, Provider};
    use std::cell::Cell;

    const NOW: u64 = 1_794_385_800_000;

    /// A Claude session in pid 100, up 2h13, whose subagent and workflow
    /// member end with it.
    fn target() -> Target {
        Target {
            row_id: "solo".into(),
            home_id: "claude-home".into(),
            name: "name solo".into(),
            provider: Provider::Claude,
            project: Some("/synthetic/project".into()),
            process: ProcessKey {
                pid: 100,
                started: 1_100,
            },
            started_at_ms: Some(NOW - 2 * 3_600_000 - 13 * 60_000),
            ends_with: Ends {
                subagents: vec!["solo-sub".into()],
                workflow_members: vec!["solo-wf".into()],
                child_threads: vec![],
            },
            suspended: false,
        }
    }

    /// A [`Spawn`] that can start no thread, as when the system has none to
    /// give.
    pub(crate) fn cannot_start(_: &str, _: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::OutOfMemory))
    }

    #[test]
    fn a_lineage_read_that_panics_leaves_it_unset() {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let lineage = read_lineage(spawn, move || {
            let _done = done;
            panic!("synthetic failure reading the lineage")
        });
        assert!(matches!(
            finished.recv_timeout(Duration::from_secs(10)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(lineage.get().is_none());
    }

    #[test]
    fn a_lineage_read_whose_thread_cannot_start_leaves_it_unset() {
        let lineage = read_lineage(cannot_start, || Some(vec![1]));
        assert!(lineage.get().is_none());
    }

    #[test]
    fn the_confirmation_names_every_fact() {
        let target = target();
        let facts = facts(&target, Stop::Graceful, true, NOW);
        let text: Vec<String> = facts.iter().map(|(l, v)| format!("{l} {v}")).collect();
        assert_eq!(
            text,
            [
                "Agent name solo",
                "Provider Claude",
                "Project /synthetic/project",
                "PID 100, up 2h13",
                "Also ends 1 subagent, 1 workflow member",
                "Stop SIGTERM (graceful)",
            ]
        );
        assert_eq!(
            ends_text(&Ends {
                child_threads: vec!["child".into()],
                ..Ends::default()
            }),
            "1 child thread"
        );
        assert_eq!(ends_text(&Ends::default()), "nothing else");
        assert!(stop_text(Stop::Forced, true).starts_with("SIGKILL"));
        assert!(stop_text(Stop::Graceful, false).contains("Windows has only forced"));
    }

    #[test]
    fn only_y_or_yes_confirms_and_nothing_is_asked_without_a_terminal() {
        let target = target();
        let ask = |answer: &str, yes: bool, interactive: bool| {
            let (mut prompt, mut out) = (Vec::new(), Vec::new());
            let confirmed = confirm(
                &target,
                Stop::Graceful,
                yes,
                interactive,
                &mut answer.as_bytes(),
                &mut prompt,
                &mut out,
                NOW,
            )
            .unwrap();
            let text = |bytes| String::from_utf8(bytes).unwrap();
            (confirmed, text(prompt), text(out))
        };
        for answer in ["y\n", "yes\n", "Y\n", " YES \r\n"] {
            let (confirmed, _, out) = ask(answer, false, true);
            assert!(confirmed, "{answer:?}");
            assert_eq!(out, "", "the facts and the question are the prompt's");
        }
        for answer in ["n\n", "\n", "", "no\n", "yy\n", "kill\n", "x\n"] {
            let (confirmed, prompt, out) = ask(answer, false, true);
            assert!(!confirmed, "{answer:?}");
            assert!(prompt.contains("name solo") && prompt.contains("Kill? [y/N]"));
            assert_eq!(out, "Cancelled. Nothing was killed.\n");
        }
        let (confirmed, prompt, out) = ask("y\n", false, false);
        assert!(!confirmed);
        assert!(out.contains("--yes") && !prompt.contains("Kill?"));
        let (confirmed, prompt, _) = ask("", true, false);
        assert!(confirmed && !prompt.contains("Kill?"));
        assert!(prompt.contains("name solo") && prompt.contains("PID"));
    }

    #[test]
    fn only_a_confirmed_run_acts_and_it_reports_the_result() {
        let target = target();
        let attempt = |answer: &str, yes: bool, interactive: bool| {
            let acted = Cell::new(None);
            let mut out = Vec::new();
            let ok = run(
                &target,
                Stop::Forced,
                yes,
                interactive,
                &mut answer.as_bytes(),
                &mut Vec::new(),
                &mut out,
                NOW,
                |_| Ok(()),
                |t, stop| {
                    acted.set(Some((t.process, stop)));
                    TerminateReport {
                        outcome: Termination::IdentityChanged,
                        method: "synthetic",
                    }
                },
            )
            .unwrap();
            (ok, acted.get(), String::from_utf8(out).unwrap())
        };
        for (answer, yes, interactive) in [("n\n", false, true), ("y\n", false, false)] {
            let (ok, acted, _) = attempt(answer, yes, interactive);
            assert!(!ok && acted.is_none(), "{answer:?}");
        }
        let (ok, acted, text) = attempt("y\n", false, true);
        assert_eq!(acted, Some((target.process, Stop::Forced)));
        // The synthetic action refused, so the run reports a failure.
        assert!(!ok && text.contains("no longer the same process"));
        assert!(
            !text.contains("Kill?") && !text.contains("name solo"),
            "{text}"
        );
        let (_, acted, text) = attempt("", true, false);
        assert!(acted.is_some());
        assert!(text.contains("name solo"), "the record of what --yes ends");
    }

    /// When the result cannot be written after the act, the error still
    /// says what the act did, and to which PID.
    #[test]
    fn a_result_that_cannot_be_written_still_says_what_was_done() {
        struct Gone;
        impl Write for Gone {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let target = target();
        for (outcome, said) in [
            (Termination::Ended, "Ended pid 100"),
            (
                Termination::Sent,
                "to pid 100 (Claude · name solo); it has not",
            ),
        ] {
            let error = run(
                &target,
                Stop::Graceful,
                true,
                false,
                &mut "".as_bytes(),
                &mut Vec::new(),
                &mut Gone,
                NOW,
                |_| Ok(()),
                |_, _| TerminateReport {
                    outcome: outcome.clone(),
                    method: "synthetic",
                },
            )
            .unwrap_err();
            assert!(error.to_string().contains(said), "{error}");
        }
    }

    #[test]
    fn a_truncated_or_unfinished_answer_never_acts() {
        let target = target();
        let padded = |end: &str| format!("y{}{end}", " ".repeat(63));
        for answer in [padded("n\n"), padded("\n"), "y".into(), "yes".into()] {
            let acted = Cell::new(false);
            let mut out = Vec::new();
            let ok = run(
                &target,
                Stop::Forced,
                false,
                true,
                &mut answer.as_bytes(),
                &mut Vec::new(),
                &mut out,
                NOW,
                |_| Ok(()),
                |_, _| {
                    acted.set(true);
                    TerminateReport {
                        outcome: Termination::Ended,
                        method: "synthetic",
                    }
                },
            )
            .unwrap();
            assert!(!ok && !acted.get(), "{answer:?}");
            assert!(String::from_utf8(out).unwrap().contains("Cancelled"));
        }
    }

    #[test]
    fn outcomes_read_as_sentences_and_name_the_fallback() {
        let target = target();
        let text = |outcome, method| {
            outcome_text(
                &target,
                Stop::Graceful,
                &TerminateReport { outcome, method },
            )
        };
        assert_eq!(
            text(Termination::Ended, "pidfd"),
            ("Ended pid 100 (Claude · name solo).".into(), true)
        );
        assert!(text(Termination::Sent, "pidfd").1);
        for outcome in [
            Termination::IdentityChanged,
            Termination::AlreadyGone,
            Termination::AccessDenied,
            Termination::Refused("an ancestor of this monitor"),
            Termination::Unsupported,
            Termination::Failed("OS error 5".into()),
        ] {
            let (line, ok) = text(outcome, "process handle");
            assert!(!ok && line.ends_with('.'), "{line}");
        }
        let brief = |outcome| {
            outcome_brief(
                &target,
                Stop::Graceful,
                &TerminateReport {
                    outcome,
                    method: "pidfd",
                },
            )
        };
        assert_eq!(brief(Termination::Ended), "ended pid 100 (name solo)");
        assert!(brief(Termination::Sent).contains("not exited yet"));
        assert!(brief(Termination::IdentityChanged).contains("nothing sent"));
    }

    /// A kill that stands still past the one-shot limit in any check
    /// before it acts, the collection that checks the target still stands,
    /// the process list or the target's identity, gives up and says so:
    /// nothing is ended, and nothing is written on its output, whether it
    /// asked on the terminal or was confirmed with `--yes`.
    #[test]
    fn a_kill_that_gives_up_in_a_check_ends_nothing_and_says_so() {
        use crate::watch::tests::{after_begin, child_fed};
        for mode in ["interactive", "yes"] {
            for (position, waited) in [
                ("recheck", "codex:spare"),
                ("inventory", "the process list"),
                ("identity", "the process 100"),
            ] {
                let case = format!("{mode} {position}");
                let out = child_fed("confirm::tests::kill_child", &case, b"y\n");
                let (stdout, stderr) = (
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
                assert_eq!(
                    out.status.code(),
                    Some(crate::watch::EXIT_GAVE_UP),
                    "{case}: {stderr}"
                );
                assert!(
                    stderr.contains(&format!("ttam: gave up after 30 s waiting for {waited}\n")),
                    "{case}: {stderr}"
                );
                assert_eq!(after_begin(&stdout), "", "{case}");
                assert_eq!(stderr.contains("Kill? [y/N]"), mode == "interactive");
            }
        }
    }

    #[test]
    #[ignore = "a child of a_kill_that_gives_up_in_a_check_ends_nothing_and_says_so"]
    fn kill_child() {
        use crate::watch::{GIVE_UP, Subject, Watch, collecting, reading};
        let Some(case) = crate::watch::tests::child_case() else {
            return;
        };
        let (mode, position) = case.split_once(' ').unwrap();
        let yes = mode == "yes";
        use crate::kill::tests::{LINEAGE, snapshot};
        let s = snapshot();
        let offered = kill::check_row(&s, "solo", LINEAGE).unwrap();
        let held = match position {
            "recheck" => "codex:spare".to_owned(),
            "inventory" => "the process list".to_owned(),
            _ => Subject::Process(offered.process.pid).to_string(),
        };
        let watch = Watch::new();
        crate::watch::tests::stand_still(&watch, &held, GIVE_UP, false);
        crate::watch::tests::begin();
        crate::watch::one_shot(&watch, GIVE_UP, || {
            on_terminal(
                &offered,
                Stop::Forced,
                yes,
                !yes,
                |offered| {
                    collecting(|| {
                        if position == "recheck" {
                            reading(Subject::Home(Provider::Codex, "spare"), || {});
                        }
                        kill::still_stands(offered, &s, LINEAGE)
                    })
                },
                // The checks before the act, and a synthetic act.
                |target, _| {
                    kill::checked(target)
                        .map(|_| {
                            println!("ACTED");
                            TerminateReport {
                                outcome: Termination::Ended,
                                method: "synthetic",
                            }
                        })
                        .unwrap_or_else(|refused| refused)
                },
            )
            .unwrap();
        });
    }

    /// A confirmation acts only if the target still stands after the
    /// answer, and says why it does not.
    #[test]
    fn a_confirmed_kill_that_no_longer_stands_never_acts() {
        let acted = Cell::new(false);
        let mut out = Vec::new();
        let ok = run(
            &target(),
            Stop::Forced,
            true,
            false,
            &mut "".as_bytes(),
            &mut Vec::new(),
            &mut out,
            NOW,
            |_| Err("the row has changed since it was shown".into()),
            |_, _| {
                acted.set(true);
                TerminateReport {
                    outcome: Termination::Ended,
                    method: "synthetic",
                }
            },
        )
        .unwrap();
        assert!(!ok && !acted.get());
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Cancelled: the row has changed since it was shown. Nothing was killed."),
            "{text}"
        );
    }

    #[test]
    fn hostile_metadata_never_reaches_the_terminal() {
        let hostile = "\u{1b}]0;title\u{7}\r\n\tx\u{1b}[2J";
        let target = Target {
            name: format!("{hostile}solo"),
            project: Some(hostile.into()),
            ..target()
        };
        let clean = |text: &str| {
            !text.contains(['\u{1b}', '\u{7}', '\r', '\t']) && !text.trim_end().contains('\n')
        };
        let mut out = Vec::new();
        confirm(
            &target,
            Stop::Graceful,
            true,
            false,
            &mut "".as_bytes(),
            &mut out,
            &mut Vec::new(),
            NOW,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(['\u{1b}', '\u{7}', '\r', '\t']), "{out:?}");
        assert_eq!(out.lines().count(), 7, "{out:?}");
        for outcome in [Termination::Ended, Termination::AccessDenied] {
            let report = TerminateReport {
                outcome,
                method: "synthetic",
            };
            assert!(clean(&outcome_text(&target, Stop::Graceful, &report).0));
            assert!(clean(&outcome_brief(&target, Stop::Graceful, &report)));
        }
    }

    /// A name or path with a character that draws nothing or reorders its
    /// neighbours could show as another text than it is: every confirmation
    /// and outcome writes each one out.
    #[test]
    fn invisible_and_bidirectional_characters_are_shown_not_obeyed() {
        let hidden = "\u{00AD}\u{061C}\u{200B}\u{200C}\u{200D}\u{200E}\u{200F}\
             \u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2060}\u{2061}\
             \u{2062}\u{2063}\u{2064}\u{2066}\u{2067}\u{2068}\u{2069}\
             \u{FEFF}\u{E0001}\u{E0041}\u{E007F}";
        let controls: Vec<char> = hidden.chars().collect();
        let target = Target {
            name: format!("solo{hidden}gpj.exe"),
            project: Some(format!("/home/a/{hidden}evil")),
            ..target()
        };
        let visible = |text: &str| !text.contains(controls.as_slice());
        let facts = facts(&target, Stop::Graceful, true, NOW);
        assert_eq!(facts[0].1, format!("solo{}gpj.exe", shown(hidden)));
        assert_eq!(facts[2].1, format!("/home/a/{}evil", shown(hidden)));
        for (_, value) in &facts {
            assert!(visible(value), "{value:?}");
        }
        for outcome in [
            Termination::Ended,
            Termination::AccessDenied,
            Termination::Failed(format!("no such file: /home/a/{hidden}x")),
        ] {
            let report = TerminateReport {
                outcome,
                method: "synthetic",
            };
            let (text, _) = outcome_text(&target, Stop::Graceful, &report);
            assert!(visible(&text), "{text:?}");
            let brief = outcome_brief(&target, Stop::Graceful, &report);
            assert!(visible(&brief), "{brief:?}");
        }
    }

    #[test]
    fn a_suspended_process_notes_that_sigterm_waits() {
        let target = Target {
            suspended: true,
            ..target()
        };
        let labels = |stop, graceful| -> Vec<&str> {
            facts(&target, stop, graceful, NOW)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        assert!(labels(Stop::Graceful, true).contains(&"Note"));
        assert!(!labels(Stop::Forced, true).contains(&"Note"));
        assert!(!labels(Stop::Forced, false).contains(&"Note"));
        assert_eq!(labels(Stop::Graceful, true).last(), Some(&"Stop"));
    }
}
