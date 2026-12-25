//! The footer: the keys on the left, and a message or the coverage on the
//! right.

use super::{
    ViewContext,
    session::offers_end,
    state::{Panel, UiState},
    summary::bar_margin,
    text::{Align, Seg, clean, cut_middle, plural, put, seg, truncate, tw, width_of},
    theme::{Role, Theme},
    view::View,
};
use ratatui::{buffer::Buffer, layout::Rect, style::Style};
use ttam_core::model::{Severity, Snapshot};

pub(super) fn draw_footer(
    buf: &mut Buffer,
    rect: Rect,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    compact: bool,
    settings_action: Option<String>,
) {
    let t = ctx.theme;
    let width = rect.width as usize;
    let place = Place::of(state, settings_action.is_some());
    let message = Message::of(place, view, state, settings_action);
    let saving = message.save.is_some();
    let mut keys = keys(place, view, state, ctx, width, compact, saving);
    let line = Line {
        width,
        margin: bar_margin(width, compact),
        t,
    };
    let messaged = message.any();
    let (full, short) = if messaged {
        let said = message.fitted(line, &mut keys, state);
        (said.clone(), said)
    } else if place == Place::Filter {
        let count = vec![seg(view.filter_count(width, width), t.s(Role::Dim))];
        (count.clone(), count)
    } else {
        coverage(view.s, place == Place::Dashboard, t)
    };
    let status = Status {
        forms: [full, short, vec![]],
        messaged,
    };
    // Inside a project or a host, Esc goes up one level.
    let inside = match state.panel {
        Panel::Projects(_) => state.projects.sessions(),
        Panel::Resources(_) => state.resources.inside(),
        _ => false,
    };
    let fit = line.settle(&mut keys, &status, inside);
    let mut right = status.forms[fit.form].clone();
    if !right.is_empty() {
        let after = line.insets(fit.squeeze).2;
        right.push(seg(" ".repeat(after), Style::default()));
    }
    let taken = width_of(&right).min(width);
    let left = line.left(&keys, fit);
    put(buf, rect.x, rect.y, width - taken, left, Align::Left);
    let x = rect.x + (width - taken) as u16;
    put(buf, x, rect.y, taken, right, Align::Right);
}

/// What the keys go to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The question before a kill.
    Kill,
    /// The same without room for it.
    HiddenKill,
    /// A save that a quit waits for.
    Quitting,
    Help,
    /// A setting that names its own keys.
    Setting,
    Settings,
    Filter,
    Panel,
    Dashboard,
}

impl Place {
    fn of(state: &UiState, settings_action: bool) -> Self {
        if state.kill.is_some() {
            match state.visible.confirmation {
                Some(_) => Self::Kill,
                None => Self::HiddenKill,
            }
        } else if state.settings.quitting() {
            Self::Quitting
        } else if state.help {
            Self::Help
        } else if settings_action && state.message.is_none() {
            Self::Setting
        } else if state.settings.open {
            Self::Settings
        } else if state.searching {
            Self::Filter
        } else if state.panel != Panel::None {
            Self::Panel
        } else {
            Self::Dashboard
        }
    }
}

struct Key {
    cap: &'static str,
    label: String,
    /// The key with the lowest rank goes first where the line is too short,
    /// of equals the first one. [`EXIT`] and [`KEEP`] stay.
    rank: u8,
}

const KEEP: u8 = u8::MAX;
/// Stays, but gives up its label before a key of [`AHEAD`] or more goes.
const EXIT: u8 = KEEP - 1;
/// A key of this rank or more goes only after the coverage.
const AHEAD: u8 = 9;

fn key(cap: &'static str, label: impl Into<String>, rank: u8) -> Key {
    let label = label.into();
    Key { cap, label, rank }
}

fn keys(
    place: Place,
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    width: usize,
    compact: bool,
    saving: bool,
) -> Vec<Key> {
    match place {
        // The dialog is not on screen, so y cannot confirm.
        Place::HiddenKill => vec![key("any key", "cancel", KEEP)],
        Place::Kill => vec![key("y", "kill", KEEP), key("any other key", "cancel", KEEP)],
        Place::Quitting => vec![key("q", "quit now", KEEP)],
        Place::Help => {
            let scroll = state.help_scroll.overflows;
            let scroll = scroll.then(|| key("↑↓", "scroll", 5));
            let exits = [key("any key", "close", KEEP), key("q", "quit", KEEP)];
            scroll.into_iter().chain(exits).collect()
        }
        Place::Setting => {
            let quit = !state.settings.typing();
            let quit = quit.then(|| key("q", "quit", AHEAD));
            [key("Esc", "", KEEP)].into_iter().chain(quit).collect()
        }
        Place::Settings => settings_keys(state),
        Place::Filter => {
            let query = format!("{}▏", clean(&state.filter));
            vec![
                key("/", cut_middle(&query, width.saturating_sub(3)), KEEP),
                key("Enter", "keep", 4),
                key("Esc", "clear", 5),
                key("↑↓", "select", 3),
            ]
        }
        Place::Panel => panel_keys(view, state, ctx, width),
        Place::Dashboard => dashboard_keys(view, state, ctx, compact, saving),
    }
}

fn settings_keys(state: &UiState) -> Vec<Key> {
    let mut keys = Vec::new();
    if !state.settings.typing() {
        keys.push(key("q", "quit", KEEP));
    }
    if state.settings.saving() {
        keys.push(key("Esc", "back", KEEP));
        keys.push(key("?", "help", 5));
    } else if state.settings.editing() {
        keys.push(key("Esc", "cancel", KEEP));
    } else {
        keys.push(key("s Esc", "close", KEEP));
        keys.push(key("?", "help", AHEAD));
    }
    keys
}

fn panel_keys(view: &View<'_>, state: &UiState, ctx: &ViewContext, width: usize) -> Vec<Key> {
    let s = view.s;
    // Whether a row can be picked, and what Enter opens for the one that is.
    let (picking, opens) = match state.panel {
        Panel::Events => (
            !s.events.is_empty(),
            state.events.session(view, state.demo).map(|_| "agent"),
        ),
        Panel::Pauses => (
            state.pauses.has_rows,
            state.pauses.session().map(|_| "agent"),
        ),
        Panel::Resources(_) => (
            !(s.resources.is_empty() && s.helpers.is_empty()),
            if state.resources.can_open(view) {
                Some("agents")
            } else {
                state.resources.agent(view).map(|_| "agent")
            },
        ),
        Panel::Projects(_) => (
            state.projects.has_rows,
            if state.projects.folder_picked() {
                Some("sessions")
            } else {
                state.projects.agent(view).map(|_| "agent")
            },
        ),
        _ => (false, None),
    };
    let exit = if picking { EXIT } else { KEEP };
    let mut keys = vec![key("q", "quit", exit)];
    if picking {
        keys.push(key("↑↓", "pick", AHEAD));
        if let Some(opens) = opens {
            let short = width < 24 && opens != "agent";
            keys.push(key("Enter", if short { "open" } else { opens }, AHEAD + 1));
        }
    } else if state.panel_scroll.overflows {
        keys.push(key("↑↓", "scroll", 6));
    }
    if picking || state.panel_scroll.overflows {
        keys.push(key("PgUp PgDn", "page", 3));
    }
    keys.push(key("Esc", "back", exit));
    if state.panel == Panel::Usage && ctx.live_usage.any() {
        keys.push(key("u", "refresh", 2));
    }
    let sorts = match state.panel {
        Panel::Resources(order) if !state.resources.inside() => Some((order.other().label(), None)),
        Panel::Projects(order) => Some((order.next().label(), Some(order.previous().label()))),
        _ => None,
    };
    if let Some((next, previous)) = sorts {
        keys.push(key("Tab", format!("by {next}"), 7));
        keys.extend(previous.map(|label| key("Shift+Tab", format!("by {label}"), 1)));
    }
    let help = match state.panel {
        _ if picking || sorts.is_some() => 8,
        Panel::Events | Panel::Pauses => AHEAD,
        _ => KEEP,
    };
    keys.push(key("?", "help", help));
    keys
}

/// The panes name the keys that show more of what they hold.
fn dashboard_keys(
    view: &View<'_>,
    state: &UiState,
    ctx: &ViewContext,
    compact: bool,
    saving: bool,
) -> Vec<Key> {
    let mut keys = vec![key("q", "quit", KEEP)];
    if view.agent_rows > 0 {
        keys.push(key("↑↓", "select", AHEAD));
    }
    if let Some(shown) = view.calling() {
        // Before `E events`, which ranks the same, and shorter than the keys
        // that go before it: where it does not fit, none of them would have.
        keys.push(key("w", shown.label(), 6));
    }
    keys.push(key("/", "filter", 8));
    if !state.filter.is_empty() || state.selected_id.is_some() {
        keys.push(key("Esc", "clear", 7));
    }
    if let Some(id) = &state.selected_id {
        keys.push(key("Enter", "open", 2));
        let mut agents = view.s.agents.iter();
        let offered =
            state.lineage.get().is_some() && agents.find(|a| &a.id == id).is_some_and(offers_end);
        keys.push(key("x", if offered { "kill" } else { "check kill" }, 1));
    }
    if !compact {
        keys.push(key("p e r h c", "panes", 3));
    }
    keys.push(key("E", "events", 6));
    if ctx.live_usage.any() {
        keys.push(key("u", "refresh usage", 4));
    }
    keys.push(key("s", "settings", 5));
    keys.push(key("?", "help", if saving { AHEAD + 1 } else { KEEP }));
    keys
}

/// What the footer says for a moment in place of the coverage.
struct Message {
    /// What TTAM did or refused to do.
    done: Option<(String, Role)>,
    /// How saving a setting goes, and that in a word.
    save: Option<(String, Role, &'static str)>,
    /// A routine hint, the longest form first.
    hint: Vec<String>,
}

impl Message {
    fn of(place: Place, view: &View<'_>, state: &UiState, settings_action: Option<String>) -> Self {
        let done = match place {
            Place::HiddenKill => Some(("window too small to confirm a kill".into(), Role::Yellow)),
            _ => state
                .message
                .as_ref()
                .map(|(text, _, role)| (clean(text), *role)),
        };
        let settings = state.settings.open && !state.help;
        let save = if state.kill.is_some() || state.searching || settings {
            None
        } else {
            let dashboard = !state.help && state.panel == Panel::None;
            state.settings.footer_notice(view.at_ms, dashboard)
        };
        let hint = if state.none_calls.is_some() {
            let what = match state.filter.trim() {
                "" => "session",
                _ => "match",
            };
            // Not every provider records that it waits.
            vec![
                format!("no {what} is shown waiting or failed"),
                format!("no {what} waiting"),
                "◆0".into(),
            ]
        } else {
            let usage = state.usage_hint.as_ref();
            let usage = usage.filter(|(_, until)| *until > view.at_ms);
            settings_action
                .or_else(|| usage.map(|(text, _)| text.clone()))
                .map(|text| vec![text])
                .or_else(|| {
                    state
                        .pane_hint
                        .as_ref()
                        .filter(|_| state.on_dashboard())
                        .map(|(_, forms, _)| forms.clone())
                })
                .unwrap_or_default()
        };
        Self { done, save, hint }
    }

    fn any(&self) -> bool {
        self.done.is_some() || self.save.is_some() || !self.hint.is_empty()
    }

    /// As much of it as fits beside the keys that stay: what was done first,
    /// then the whole result of a save with the way back, then a hint.
    fn fitted(self, line: Line, keys: &mut Vec<Key>, state: &UiState) -> Vec<Seg> {
        let t = line.t;
        let quitting = state.settings.quitting();
        let kept = line.left(keys.iter().filter(|k| k.rank >= EXIT), LAST);
        let (_, before, after) = line.insets(LAST.squeeze);
        let mut room = line.width.saturating_sub(width_of(&kept) + before + after);
        // Even a 20-column panel can keep both exit keys and a complete save
        // label. What was done still comes first.
        if (state.help || state.panel != Panel::None)
            && self.done.is_none()
            && let Some((_, _, label)) = &self.save
            && room < tw(label)
        {
            *keys = vec![key("Esc", "", KEEP), key("q", "", KEEP)];
            room = tw(label);
        }
        let mut said = Vec::new();
        if let Some((text, role)) = self.done {
            said.push(seg(truncate(&text, room), t.s(role)));
            if let Some((_, role, label)) = self.save
                && tw(&text) + 3 + tw(label) <= room
            {
                said.push(seg(format!(" · {label}"), t.s(role)));
            }
        } else if let Some((text, role, label)) = self.save {
            let spare = room.saturating_sub(tw(&text) + 3);
            let full = tw(&text) <= room;
            said.push(seg(if full { text } else { label.to_owned() }, t.s(role)));
            let forms = self.hint.iter().map(String::as_str);
            let start = self.hint.first().and_then(|hint| hint.split(" · ").next());
            if !quitting && let Some(hint) = forms.chain(start).find(|hint| tw(hint) <= spare) {
                said.push(seg(format!(" · {hint}"), t.s(Role::Subtle)));
            }
        } else {
            let whole = self.hint.iter().find(|text| tw(text) <= room);
            let text = whole.map_or_else(|| truncate(&self.hint[0], room), Clone::clone);
            said.push(seg(text, t.s(Role::Subtle)));
        }
        said
    }
}

/// The coverage and how long the scan took, and that in short. On the
/// dashboard the key that lists the gaps stands before their number.
fn coverage(s: &Snapshot, dashboard: bool, t: Theme) -> (Vec<Seg>, Vec<Seg>) {
    if s.generation == 0 {
        return (vec![], vec![]);
    }
    let notes = s.diagnostics.iter();
    let gaps = notes.filter(|d| d.severity != Severity::Info).count();
    let (mut full, short) = if gaps > 0 {
        let counted = |one, many| {
            let mark = match dashboard {
                true => seg("C", t.bold(Role::Bright)),
                false => seg("◐", t.s(Role::Yellow)),
            };
            let count = format!(" {}", plural(gaps, one, many));
            vec![mark, seg(count, t.s(Role::Yellow))]
        };
        (
            counted("coverage gap", "coverage gaps"),
            counted("gap", "gaps"),
        )
    } else {
        let mark = seg("✓", t.s(Role::Green));
        (
            vec![mark.clone(), seg(" coverage", t.s(Role::Faint))],
            vec![mark],
        )
    };
    let scan = format!(" · scan {} ms", s.collection_ms);
    full.push(seg(scan, t.s(Role::Faint)));
    (full, short)
}

/// What stands right of the keys.
struct Status {
    /// All of it, in short, and nothing.
    forms: [Vec<Seg>; 3],
    /// A message stays longer than any key that can go.
    messaged: bool,
}

/// How the keys and the status share the line.
#[derive(Clone, Copy)]
struct Fit {
    /// Cells between two keys.
    gap: usize,
    /// Key caps carry their own padding; ANSI and mono show bold keys
    /// instead, and so does a truecolor footer that would otherwise lose a
    /// key.
    capped: bool,
    /// Which of [`Status::forms`].
    form: usize,
    /// How far [`Line::insets`] are given up.
    squeeze: u8,
}

/// The tightest one.
const LAST: Fit = Fit {
    gap: 2,
    capped: false,
    form: 2,
    squeeze: 2,
};

#[derive(Clone, Copy)]
struct Line {
    width: usize,
    margin: usize,
    t: Theme,
}

impl Line {
    /// Cells left of the keys, before the status and after it. 0 keeps the
    /// bar's inset; 1 and then 2, flush, are the last steps before anything
    /// is dropped.
    fn insets(self, squeeze: u8) -> (usize, usize, usize) {
        match squeeze {
            0 => (self.margin, 3, self.margin),
            1 => (self.margin, 2, 1),
            _ => (1, 2, 1),
        }
    }

    fn left<'k>(self, keys: impl IntoIterator<Item = &'k Key>, fit: Fit) -> Vec<Seg> {
        let t = self.t;
        let mut segs = Vec::new();
        for key in keys {
            let before = match segs.is_empty() {
                true => self.insets(fit.squeeze).0,
                false => fit.gap,
            };
            segs.push(seg(" ".repeat(before), Style::default()));
            segs.push(match fit.capped {
                true => seg(format!(" {} ", key.cap), t.keycap()),
                false => seg(key.cap, t.bold(Role::Bright)),
            });
            if !key.label.is_empty() {
                segs.push(seg(format!(" {}", key.label), t.s(Role::Subtle)));
            }
        }
        segs
    }

    fn fits(self, keys: &[Key], status: &Status, fit: Fit) -> bool {
        let (_, before, after) = self.insets(fit.squeeze);
        let right = match status.forms[fit.form].as_slice() {
            [] => 0,
            segs => before + width_of(segs) + after,
        };
        width_of(&self.left(keys, fit)) + right <= self.width
    }

    /// Spacing and the long status go first, with key caps and then with
    /// plain bold keys, so the plain footer keeps every key the caps would
    /// lose. Once a key or the status has to go anyway, caps return if they
    /// fit. `inside` says that Esc goes up one level and not back.
    fn settle(self, keys: &mut Vec<Key>, status: &Status, inside: bool) -> Fit {
        let caps: &[bool] = match self.t.keycap_bg() {
            Some(_) => &[true, false],
            None => &[false],
        };
        let find = |keys: &[Key], tries: &[(usize, usize, u8)]| {
            caps.iter().find_map(|&capped| {
                let fits = tries.iter().map(|&(gap, form, squeeze)| Fit {
                    gap,
                    capped,
                    form,
                    squeeze,
                });
                fits.into_iter().find(|&fit| self.fits(keys, status, fit))
            })
        };
        let whole = [(3, 0, 0), (2, 0, 0), (2, 1, 0), (2, 1, 1), (2, 1, 2)];
        if let Some(fit) = find(keys, &whole) {
            return fit;
        }
        let mut form = 1;
        loop {
            if let Some(fit) = find(keys, &[(2, form, 0), (2, form, 1), (2, form, 2)]) {
                return fit;
            }
            let ranks = keys.iter().map(|key| key.rank).enumerate();
            let lowest = ranks.filter(|r| r.1 < EXIT).min_by_key(|r| r.1);
            let named = |key: &Key| key.rank == EXIT && !key.label.is_empty();
            match lowest {
                Some((_, AHEAD..)) if form == 1 && !status.messaged => form = 2,
                // Even at 20 columns, " q  Enter agent  Esc" fits.
                Some((_, AHEAD..)) if keys.iter().any(named) => {
                    // Keep what Esc does even on a one-row page.
                    if inside {
                        for key in keys.iter_mut().filter(|key| key.cap == "q") {
                            key.label.clear();
                        }
                        let tight = [2, 1].map(|gap| Fit { gap, form, ..LAST });
                        if let Some(&fit) = tight.iter().find(|&&f| self.fits(keys, status, f)) {
                            return fit;
                        }
                    }
                    for key in keys.iter_mut().filter(|key| key.rank == EXIT) {
                        key.label.clear();
                    }
                }
                Some((index, _)) => {
                    keys.remove(index);
                }
                None if form == 1 => form = 2,
                None => return LAST,
            }
        }
    }
}
