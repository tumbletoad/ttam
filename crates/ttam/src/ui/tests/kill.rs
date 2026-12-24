use super::*;

fn shown_since(state: &UiState) -> Instant {
    state
        .visible
        .confirmation
        .as_ref()
        .and_then(|frame| frame.since)
        .expect("dialog on screen")
}

/// Show the open dialog in a frame, then press y once the dwell passed.
fn confirm_kill(state: &mut UiState, s: &Snapshot) -> InputResult {
    render(s, state, 80, 24);
    let at = shown_since(state) + crate::confirm::DWELL;
    send_at(state, s, press(KeyCode::Char('y')), at)
}

#[test]
fn x_opens_the_dialog_and_only_y_confirms() {
    let s = demo();
    let cancels = [
        press(KeyCode::Char('n')),
        press(KeyCode::Esc),
        press(KeyCode::Char('q')),
        press(KeyCode::Char('x')),
        press(KeyCode::Down),
        press(KeyCode::Enter),
        press(KeyCode::Char('/')),
        press(KeyCode::Char('Y')),
        event(KeyCode::Char('y'), KeyModifiers::SHIFT, KeyEventKind::Press),
        event(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        ),
        event(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        ),
        event(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Repeat),
    ];
    for cancel in cancels {
        let mut state = kill_state(&s, "Garden planner");
        let selected = state.selected_id.clone();
        assert_eq!(
            key(&mut state, &s, KeyCode::Char('x')),
            InputResult::Changed
        );
        let dialog = state.kill.as_ref().expect("dialog opens");
        assert_eq!(dialog.target.name, "Garden planner");
        assert_eq!(dialog.stop, Stop::Graceful);
        // A release or a repeat of a non-navigation key leaves it open.
        for ignored in [
            event(
                KeyCode::Char('x'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            event(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat),
        ] {
            assert_eq!(send(&mut state, &s, ignored), InputResult::Ignored);
            assert!(state.kill.is_some());
        }
        // The key closes the dialog and does nothing else: no quit, no
        // movement, no search, no panel, no kill.
        assert_eq!(
            send(&mut state, &s, cancel),
            InputResult::Changed,
            "{cancel:?}"
        );
        assert!(
            state.kill.is_none() && state.kill_request.is_none(),
            "{cancel:?}"
        );
        assert_eq!(state.selected_id, selected, "{cancel:?}");
        assert!(!state.searching && state.panel == Panel::None && !state.help);
        assert_eq!(state.message.as_ref().unwrap().0, "kill cancelled");
    }
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    assert_eq!(confirm_kill(&mut state, &s), InputResult::Changed);
    assert!(state.kill.is_none());
    let request = state.kill_request.take().expect("confirmed");
    assert_eq!(request.target.process.pid, 9001);
    assert_eq!(request.stop, Stop::Graceful);
    assert!(
        state
            .message
            .as_ref()
            .unwrap()
            .0
            .contains("ending pid 9001")
    );
}

#[test]
fn y_confirms_only_after_the_dialog_was_on_screen_for_a_moment() {
    let s = demo();
    let y = press(KeyCode::Char('y'));
    // x and y together, as from a paste: no frame showed the dialog.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    send_at(&mut state, &s, y, Instant::now() + Duration::from_secs(5));
    assert!(state.kill.is_none() && state.kill_request.is_none());
    assert!(state.message.as_ref().unwrap().0.contains("not on screen"));
    // Shown, but y came within the dwell.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    render(&s, &mut state, 80, 24);
    let ready = shown_since(&state) + crate::confirm::DWELL;
    send_at(&mut state, &s, y, ready - Duration::from_millis(1));
    assert!(state.kill.is_none() && state.kill_request.is_none());
    assert!(state.message.as_ref().unwrap().0.contains("too soon"));
    // The dwell counts from the first frame, not from later ones.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    render(&s, &mut state, 80, 24);
    let ready = shown_since(&state) + crate::confirm::DWELL;
    render_with(
        &s,
        &mut state,
        &ctx(Palette::Dark, false),
        80,
        24,
        NOW + 200,
    );
    send_at(&mut state, &s, y, ready);
    assert!(state.kill_request.is_some());
    // A window that shrank below the dialog: the footer says so and y
    // cancels.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    render(&s, &mut state, 80, 24);
    let frame = lines(&render(&s, &mut state, 30, 6));
    assert!(state.visible.confirmation.is_none());
    assert!(!frame.iter().any(|line| line.contains("KILL")), "{frame:?}");
    assert!(frame.last().unwrap().contains("window too"), "{frame:?}");
    send_at(&mut state, &s, y, Instant::now() + Duration::from_secs(5));
    assert!(state.kill.is_none() && state.kill_request.is_none());
}

#[test]
fn a_resize_invalidates_confirmation_even_before_the_next_frame() {
    use ratatui::backend::TestBackend;
    let s = demo();
    let keys = KeyContext {
        view: &export::context(Palette::Dark, LiveUsage::default()),
        refresh: None,
        at_ms: NOW,
    };
    let ctx = ctx(Palette::Dark, false);
    for stop in ['x', 'X'] {
        for resize in [None, Some((30, 6)), Some((80, 24))] {
            for ms in [299, 300] {
                let mut state = kill_state(&s, "Garden planner");
                let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
                key(&mut state, &s, KeyCode::Char(stop));
                draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
                let read = shown_since(&state) + Duration::from_millis(ms);
                match resize {
                    Some((80, 24)) => {
                        // Only the restored size came through.
                        let signal = (Event::Resize(80, 24), read);
                        state.terminal_event(&terminal, signal, &s, &keys).unwrap();
                    }
                    Some((w, h)) => terminal.backend_mut().resize(w, h),
                    None => {}
                }
                // The read outlived a frame. The channel can deliver y
                // before any resize event, and well after it was read.
                let (ask, _asks) = mpsc::channel();
                let (send, events) = mpsc::channel();
                let mut input = Input {
                    ask,
                    events,
                    asked: false,
                };
                assert!(input.next(Duration::ZERO).unwrap().is_none());
                send.send(Ok((Event::Key(press(KeyCode::Char('y'))), read)))
                    .unwrap();
                let event = input.next(Duration::ZERO).unwrap().unwrap();
                assert_eq!(event.1, read);
                state.terminal_event(&terminal, event, &s, &keys).unwrap();
                assert!(state.kill.is_none());
                assert_eq!(state.kill_request.is_some(), resize.is_none() && ms == 300);
            }
        }
    }
}

#[test]
fn a_shrink_and_restore_between_draws_repaints_the_confirmation() {
    use ratatui::backend::TestBackend;
    let s = demo();
    let ctx = ctx(Palette::Dark, false);
    for stop in ['x', 'X'] {
        let mut state = kill_state(&s, "Garden planner");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        key(&mut state, &s, KeyCode::Char(stop));
        draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
        let original = text(terminal.backend().buffer());
        assert!(original.contains("Garden planner") && original.contains("9001"));

        terminal.backend_mut().resize(19, 4);
        terminal.backend_mut().resize(80, 24);
        state.resized();
        draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
        assert_eq!(text(terminal.backend().buffer()), original);
        let ready = shown_since(&state) + crate::confirm::DWELL;
        send_at(&mut state, &s, press(KeyCode::Char('y')), ready);
        assert!(state.kill_request.is_some());
    }
}

#[test]
fn a_new_dialog_gets_its_full_dwell_after_the_terminal_write() {
    use ratatui::backend::TestBackend;
    let s = demo();
    let ctx = ctx(Palette::Dark, false);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    for delay in [None, Some(0), Some(299), Some(300)] {
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        draw_whole(&mut terminal, &s, &mut state, &ctx, NOW).unwrap();
        let earlier = shown_since(&state) + Duration::from_secs(3);

        // A second frame, still large enough, without a resize event.
        let area = Rect::new(0, 0, 90, 25);
        let mut buf = Buffer::empty(area);
        draw(&mut buf, area, &s, &mut state, &ctx, NOW + 60_000);
        let flushed = earlier + Duration::from_secs(1);
        state.presented(flushed);
        let read = delay.map_or(earlier, |ms| flushed + Duration::from_millis(ms));
        send_at(&mut state, &s, press(KeyCode::Char('y')), read);
        assert_eq!(
            state.kill_request.is_some(),
            delay == Some(300),
            "{delay:?}"
        );
    }
}

#[test]
fn shift_x_forces_and_windows_always_forces() {
    let s = demo();
    let mut state = kill_state(&s, "ttam-ui");
    key(&mut state, &s, KeyCode::Char('X'));
    let dialog = state.kill.as_ref().unwrap();
    assert_eq!(dialog.stop, Stop::Forced);
    assert_eq!(dialog.target.ends_with.subagents.len(), 3);
    assert_eq!(dialog.target.ends_with.total(), 3);
    let mut state = kill_state(&s, "ttam-ui");
    state.graceful = false;
    key(&mut state, &s, KeyCode::Char('x'));
    assert_eq!(state.kill.as_ref().unwrap().stop, Stop::Forced);
    let frame = text(&render(&s, &mut state, 80, 24));
    assert!(frame.contains("Windows has only forced"), "{frame}");
}

#[test]
fn the_end_hint_tracks_the_selected_session_but_is_never_permission() {
    let mut s = demo();
    let mut state = kill_state(&s, "Debug Bluetooth pairing");
    let frame = lines(&render(&s, &mut state, 160, 72));
    assert!(frame.last().unwrap().contains("x  check kill"), "{frame:?}");
    assert!(
        frame
            .iter()
            .any(|line| line.contains("7700 · shared by 3 threads · cannot end"))
    );
    key(&mut state, &s, KeyCode::Enter);
    let details = text(&render(&s, &mut state, 100, 24));
    assert!(
        details.contains("7700 · shared by 3 threads · cannot end"),
        "{details}"
    );
    key(&mut state, &s, KeyCode::Esc);

    // A displayed offer cannot bypass the check for other threads on the host.
    let shared = s
        .agents
        .iter_mut()
        .find(|a| a.name == "Debug Bluetooth pairing")
        .unwrap();
    shared.actions = &[ttam_core::model::RowAction::End];
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert!(state.message.unwrap().0.contains("hosts 3 sessions"));

    // Nor does a missing hint prevent checking a session that can now end.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Enter);
    assert!(!text(&render(&s, &mut state, 100, 24)).contains(" · cannot end"));
    key(&mut state, &s, KeyCode::Esc);
    s.agents
        .iter_mut()
        .find(|a| a.name == "Garden planner")
        .unwrap()
        .actions = &[];
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_some());
    key(&mut state, &s, KeyCode::Esc);
    assert!(state.kill.is_none());
}

#[test]
fn the_card_keeps_the_end_warning_when_it_gains_a_column() {
    let s = demo();
    for name in ["Debug Bluetooth pairing", "Audit renderer parity"] {
        let mut state = kill_state(&s, name);
        let pid = s.agents.iter().find(|a| a.name == name).unwrap().owner.pid;
        // Just before and after each change in column count, and at common widths.
        for w in [41, 77, 78, 100, 113, 114, 120, 140, 154, 158, 159, 200] {
            let frame = lines(&render(&s, &mut state, w, 72));
            let line = frame
                .iter()
                .find(|line| line.split_whitespace().any(|word| word == "pid"))
                .unwrap();
            assert!(
                line.contains(&pid.to_string()) && line.contains(" · cannot end"),
                "{name} at {w}: {line}"
            );
            if w == 78 || w == 114 {
                assert!(
                    line.contains(&format!("{pid} · cannot end")),
                    "{name} at {w}: {line}"
                );
            }
        }
    }
}

#[test]
fn rows_that_cannot_be_killed_show_why_instead_of_a_dialog() {
    let s = demo();
    for (name, why) in [
        ("Audit renderer parity", "subagent"),
        ("Map endpoints", "child thread"),
        ("API documentation", "Codex app server"),
        ("Debug Bluetooth pairing", "hosts 3 sessions"),
    ] {
        let mut state = kill_state(&s, name);
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_none(), "{name}");
        let message = &state.message.as_ref().unwrap().0;
        assert!(
            message.starts_with("cannot kill") && message.contains(why),
            "{name}: {message}"
        );
    }
    let cursor = ttam_core::demo::with_providers_at(NOW);
    let mut state = kill_state(&cursor, "Tidy the billing exports");
    key(&mut state, &cursor, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert_eq!(
        state.message.as_ref().unwrap().0,
        "cannot kill: a Cursor CLI may hold other chats"
    );
    // No selection: no dialog.
    let mut state = UiState::new();
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert!(state.message.as_ref().unwrap().0.contains("select"));
    // This monitor's ancestors are not read (yet): no dialog.
    let mut state = kill_state(&s, "Garden planner");
    state.lineage = Arc::default();
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert!(state.message.as_ref().unwrap().0.contains("process tree"));
    // Search mode types the letter.
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('/'));
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert_eq!(state.filter, "x");
}

#[test]
fn a_lineage_whose_thread_cannot_start_leaves_x_refused() {
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    state.lineage = monitor_lineage(false, crate::confirm::tests::cannot_start);
    let frame = lines(&render(&s, &mut state, 160, 44));
    assert!(frame.last().unwrap().contains("x  check kill"), "{frame:?}");
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    assert_eq!(
        state.message.unwrap().0,
        crate::confirm::cannot(&crate::confirm::NO_LINEAGE.brief())
    );
}

/// The hook gives the terminal back only for a panic of the thread that
/// holds it. No real terminal is touched: `restore` only counts.
#[test]
fn a_panic_on_another_thread_leaves_the_terminal_to_the_view() {
    static RESTORED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn restore() {
        RESTORED.fetch_add(1, Ordering::SeqCst);
    }
    let panics = PanicGuard::install(restore);
    let worker = std::thread::Builder::new()
        .name("ttam-synthetic-worker".into())
        .spawn(|| panic!("synthetic worker failure"))
        .unwrap();
    assert!(worker.join().is_err());
    assert_eq!(RESTORED.load(Ordering::SeqCst), 0);
    // Kept for the normal screen, not written over the view.
    let kept = panics.take_kept();
    assert!(
        kept.iter()
            .any(|message| message.contains("ttam-synthetic-worker")
                && message.contains("synthetic worker failure")),
        "{kept:?}"
    );
    // Beyond the bound a message is not kept, and the count says so.
    let mut many = KeptPanics::default();
    for n in 0..KEPT_PANICS + 2 {
        many.keep(format!("synthetic {n}"));
    }
    let lines = many.lines();
    assert_eq!(lines.len(), KEPT_PANICS + 1, "{lines:?}");
    assert!(lines.last().unwrap().starts_with("2 more"), "{lines:?}");
    let own = panic::catch_unwind(|| panic!("synthetic view failure"));
    assert!(own.is_err());
    assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
    drop(panics);
}

/// A kill whose thread panics before it reports would leave the view
/// waiting: every later confirmation would say another kill runs.
#[test]
fn a_kill_whose_thread_panics_says_its_outcome_is_not_known_and_frees_the_view() {
    fn act(_: &ttam_core::kill::Target, _: Stop) -> ttam_core::platform::TerminateReport {
        panic!("synthetic kill failure")
    }
    /// A [`crate::confirm::Spawn`] that waits for the work's thread.
    fn joined(name: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        let thread = std::thread::Builder::new().name(name.into()).spawn(work)?;
        assert!(thread.join().is_err());
        Ok(())
    }
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    confirm_kill(&mut state, &s);
    let (done, results) = std::sync::mpsc::channel();
    assert!(state.start_kill_request(&s, joined, act, &done, NOW));
    assert!(state.kill_running);
    state.kill_finished(results.try_recv().expect("the kill reported"), NOW);
    assert!(!state.kill_running);
    assert_eq!(state.message.unwrap().0, crate::confirm::OUTCOME_UNKNOWN);
}

#[test]
fn a_kill_whose_thread_cannot_start_ends_nothing_and_says_so() {
    static ACTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn act(_: &ttam_core::kill::Target, _: Stop) -> ttam_core::platform::TerminateReport {
        ACTED.fetch_add(1, Ordering::SeqCst);
        ttam_core::platform::TerminateReport {
            outcome: ttam_core::platform::Termination::Ended,
            method: "test",
        }
    }
    /// A [`crate::confirm::Spawn`] that runs the work on the calling thread.
    fn inline(_: &str, work: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        work();
        Ok(())
    }
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    confirm_kill(&mut state, &s);
    let (done, results) = std::sync::mpsc::channel();
    assert!(state.start_kill_request(&s, crate::confirm::tests::cannot_start, act, &done, NOW));
    assert_eq!(ACTED.load(Ordering::SeqCst), 0);
    assert!(results.try_recv().is_err());
    let frame = lines(&render(&s, &mut state, 80, 24));
    assert!(
        frame.last().unwrap().contains(crate::confirm::NOT_STARTED),
        "{frame:?}"
    );
    // No kill runs: x opens the confirmation again, and its y starts one.
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_some(), "{:?}", state.message);
    confirm_kill(&mut state, &s);
    assert!(state.start_kill_request(&s, inline, act, &done, NOW));
    assert_eq!(ACTED.load(Ordering::SeqCst), 1);
    state.kill_finished(results.try_recv().expect("the kill reported"), NOW);
    assert_eq!(state.message.unwrap().0, "ended pid 9001 (Garden planner)");
}

#[test]
fn an_incomplete_scan_cancels_even_a_queued_kill_before_its_worker_starts() {
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    key(&mut state, &s, KeyCode::Char('x'));
    confirm_kill(&mut state, &s);
    let owner = state.kill_request.as_ref().unwrap().target.process;
    let mut partial = s.clone();
    partial.unchecked_owners.insert(owner);
    state.reconcile(&partial, NOW);
    let (done, _) = std::sync::mpsc::channel();
    state.start_kill_request(
        &partial,
        |_, _| panic!("started a worker after the scan lost track of the owner"),
        |_, _| unreachable!(),
        &done,
        NOW,
    );
    assert!(!state.kill_running && state.kill_request.is_none());
    assert_eq!(
        state.message.as_ref().unwrap().0,
        "kill cancelled: incomplete ownership scan"
    );
    key(&mut state, &partial, KeyCode::Char('x'));
    assert!(state.kill.is_none());
    key(&mut state, &s, KeyCode::Char('x'));
    assert!(state.kill.is_some());
}

#[test]
fn a_dialog_cannot_silently_change_which_other_sessions_would_end() {
    let mut s = ttam_core::kill::test_support::snapshot();
    let mut state = kill_state(&s, "name codex");
    key(&mut state, &s, KeyCode::Char('x'));
    render(&s, &mut state, 80, 24);
    let offered = &state.kill.as_ref().unwrap().target;
    let row = s.agents.iter_mut().find(|a| a.id == "codex-child").unwrap();
    row.id.push_str("-replacement");
    let now = ttam_core::kill::check_row(&s, &offered.row_id, &[]).unwrap();
    assert_eq!(now.ends_with.total(), offered.ends_with.total());
    assert_ne!(now.ends_with, offered.ends_with);
    state.reconcile(&s, NOW);
    assert!(state.kill.is_none() && state.visible.confirmation.is_none());
    assert!(state.message.unwrap().0.starts_with("kill cancelled"));
}

#[test]
fn the_dialog_closes_when_its_row_ends_or_changes_process() {
    let s = demo();
    let open = || {
        let mut state = kill_state(&s, "Garden planner");
        key(&mut state, &s, KeyCode::Char('x'));
        assert!(state.kill.is_some());
        state
    };
    // A new snapshot with the same row keeps it open.
    let mut state = open();
    state.reconcile(&s, NOW);
    assert!(state.kill.is_some());
    let mut gone = s.clone();
    gone.agents.retain(|a| a.name != "Garden planner");
    let mut state = open();
    state.reconcile(&gone, NOW);
    assert!(state.kill.is_none());
    assert!(
        state
            .message
            .as_ref()
            .unwrap()
            .0
            .ends_with(ttam_core::kill::UNOBSERVED)
    );
    // A row whose home could not be looked at names that home.
    let mut unknown = gone.clone();
    let planner = s.agents.iter().find(|a| a.name == "Garden planner");
    let home = unknown
        .homes
        .iter_mut()
        .find(|home| home.id == planner.unwrap().home_id)
        .unwrap();
    home.present = None;
    let label = home.label.clone();
    let mut state = open();
    state.reconcile(&unknown, NOW);
    assert_eq!(
        state.message.as_ref().unwrap().0,
        crate::confirm::cancelled(Some(&crate::confirm::unobserved_in(&label)))
    );
    let mut changed = s.clone();
    let agent = changed
        .agents
        .iter_mut()
        .find(|a| a.name == "Garden planner")
        .unwrap();
    agent.owner.started += 1;
    let owner = agent.owner;
    changed
        .owners
        .insert(owner, ttam_core::model::OwnerProcess::cli(Provider::Codex));
    let mut state = open();
    state.reconcile(&changed, NOW);
    assert!(state.kill.is_none());
    assert!(
        state
            .message
            .as_ref()
            .unwrap()
            .0
            .contains("process changed")
    );
}

#[test]
fn demo_confirmation_does_nothing_and_says_so() {
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    state.demo = true;
    key(&mut state, &s, KeyCode::Char('x'));
    let frame = text(&render(&s, &mut state, 80, 24));
    assert!(
        frame.contains("Demo data: confirming does nothing."),
        "{frame}"
    );
    assert_eq!(confirm_kill(&mut state, &s), InputResult::Changed);
    assert!(state.kill.is_none() && state.kill_request.is_none());
    assert!(
        state
            .message
            .as_ref()
            .unwrap()
            .0
            .contains("nothing was killed")
    );
}

#[test]
fn kill_messages_stay_visible_in_small_footers() {
    let s = demo();
    let mut texts: Vec<(String, Role)> = Vec::new();
    for name in [
        "Debug Bluetooth pairing",
        "Audit renderer parity",
        "Map endpoints",
        "API documentation",
        "Old migration plan",
    ] {
        let mut state = kill_state(&s, name);
        key(&mut state, &s, KeyCode::Char('x'));
        let (text, _, role) = state.message.clone().expect("refused");
        texts.push((text, role));
    }
    let target = ttam_core::kill::check_row(&s, "claude-ttam-ui", &[]).unwrap();
    for outcome in [
        ttam_core::platform::Termination::Ended,
        ttam_core::platform::Termination::Sent,
        ttam_core::platform::Termination::AccessDenied,
        ttam_core::platform::Termination::Failed("OS error 1".into()),
    ] {
        let report = ttam_core::platform::TerminateReport {
            outcome,
            method: "pidfd",
        };
        texts.push((
            crate::confirm::outcome_brief(&target, Stop::Graceful, &report),
            Role::Green,
        ));
    }
    for (text, role) in texts {
        for (w, h) in [(60, 20), (80, 24)] {
            let mut state = kill_state(&s, "Garden planner");
            state.message = Some((text.clone(), NOW + 5_000, role));
            let frame = lines(&render(&s, &mut state, w, h));
            let footer = frame.last().unwrap();
            // At least the first words, shortened with an ellipsis.
            let head: String = text.chars().take(16).collect();
            assert!(footer.contains(&head), "{w}x{h}: {text}\n{footer}");
            assert!(footer.contains("quit"), "{w}x{h}: {footer}");
        }
    }
}

#[test]
fn the_footer_and_help_name_the_kill_key() {
    let s = demo();
    let mut state = kill_state(&s, "Garden planner");
    let frame = lines(&render(&s, &mut state, 160, 40));
    assert!(frame.last().unwrap().contains("x  kill"), "{frame:?}");
    key(&mut state, &s, KeyCode::Char('x'));
    let frame = lines(&render(&s, &mut state, 160, 40));
    let footer = frame.last().unwrap();
    assert!(
        footer.contains("kill") && footer.contains("cancel"),
        "{footer}"
    );
    let entries = help_entries(&ctx(Palette::Dark, false));
    assert!(entries.iter().any(|e| matches!(e, HelpEntry::Pair("x", _))));
}

#[test]
fn kill_dialog_fits_every_size_and_never_leaves_the_frame() {
    let s = demo();
    for (w, h) in [(60, 20), (80, 24), (120, 40), (100, 16), (200, 50)] {
        let mut state = kill_state(&s, "ttam-ui");
        key(&mut state, &s, KeyCode::Char('x'));
        assert_kill_frame(&render(&s, &mut state, w, h), &format!("{w}x{h}"));
    }
    // Small windows show every fact or no dialog at all, and then the
    // dialog cannot be confirmed.
    for (w, h) in [
        (40, 12),
        (40, 10),
        (30, 10),
        (30, 6),
        (24, 8),
        (20, 5),
        (10, 3),
    ] {
        for stop in ['x', 'X'] {
            let mut state = kill_state(&s, "ttam-ui");
            key(&mut state, &s, KeyCode::Char(stop));
            let buf = render(&s, &mut state, w, h);
            let label = format!("{w}x{h} {stop}");
            assert_eq!(lines(&buf).len(), h as usize, "{label}");
            if state.visible.confirmation.is_some() {
                assert_kill_frame(&buf, &label);
            } else {
                let frame = text(&buf);
                assert!(!frame.contains("KILL"), "{label}\n{frame}");
                // y does not confirm, and the footer says so as far as it fits.
                if w >= 20 && h >= 4 {
                    let footer = lines(&buf).pop().unwrap();
                    assert!(footer.contains("any key cancel"), "{label}\n{frame}");
                }
            }
        }
        if (w, h) == (40, 12) {
            let mut state = kill_state(&s, "ttam-ui");
            key(&mut state, &s, KeyCode::Char('X'));
            render(&s, &mut state, w, h);
            assert!(
                state.visible.confirmation.is_some(),
                "40x12 shows the dialog"
            );
        }
    }
    // A long name takes two lines at most and leaves room for the rest.
    let mut long = s.clone();
    for agent in &mut long.agents {
        if agent.name == "ttam-ui" {
            agent.name = "word ".repeat(40);
        }
    }
    let mut state = UiState::new();
    state.graceful = true;
    state.lineage = Arc::new(OnceLock::from(vec![]));
    state.selected_id = Some("claude-ttam-ui".into());
    key(&mut state, &long, KeyCode::Char('x'));
    let buf = render(&long, &mut state, 40, 14);
    assert!(state.visible.confirmation.is_some(), "{}", text(&buf));
    assert_kill_frame(&buf, "40x14 long name");
}
