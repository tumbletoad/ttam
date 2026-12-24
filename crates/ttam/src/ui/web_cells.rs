//! The web page's oracle: what the terminal view writes in the top bar, in
//! every cell of the agents table, in PLAN's blocks, and in DETAILS, TIMELINE,
//! PAUSES, PROJECTS, RESOURCES, EVENTS, HELPERS and COVERAGE, and around its confirmation to end a
//! session, for the demo and for invented variants, drawn by the terminal's own functions
//! at a width where nothing is cut, and CONTEXT and LAST in their narrowest
//! forms. The page's tests format the same snapshots and must write the same
//! text in the same roles. Refresh with `TTAM_BLESS=1 cargo test web_cells`.

mod formats;
mod render;
mod samples;

use super::{columns::COLUMN_ORDER, text::gw};
use formats::{filters, formats, paths, widths};
use render::{case_value, col_id};
use samples::snapshots;
use serde_json::{Value, json};
use std::collections::HashMap;
use ttam_core::demo::{FROZEN_NOW_MS as NOW, snapshot_at};
use ttam_core::model::{Activity, Snapshot};

const FIXTURE: &str = "crates/ttam/tests/fixtures/web/cells.json";

struct Case {
    name: &'static str,
    /// The snapshot's name in the fixture's `snapshots`, or the JSON sample.
    snapshot: &'static str,
    at_ms: u64,
    utc_offset_s: i32,
    /// What the pass waits for, and since when.
    waiting: Option<(&'static str, u64)>,
    filter: &'static str,
}

const DEMO: &str = "json/snapshot-demo.json";

/// Rows whose activity the wire carries as a value no build of TTAM writes
/// today, by snapshot.
fn unfamiliar(snapshot: &str) -> &'static [(&'static str, &'static str)] {
    match snapshot {
        "edges" => &[("edge-thinking", "thinking")],
        _ => &[],
    }
}

fn cases() -> Vec<Case> {
    let case = |name, snapshot, at_ms, utc_offset_s| Case {
        name,
        snapshot,
        at_ms,
        utc_offset_s,
        waiting: None,
        filter: "",
    };
    let waiting = |name, snapshot, subject| Case {
        waiting: Some((subject, NOW - 12_400)),
        ..case(name, snapshot, NOW, 0)
    };
    let filtered = |name, filter| Case {
        filter,
        ..case(name, DEMO, NOW, 0)
    };
    vec![
        case("demo", DEMO, NOW, 0),
        case("demo, 16 minutes later", DEMO, NOW + 16 * 60_000, 0),
        case("wide", "wide", NOW, 0),
        case(
            "unknowns, an hour east of UTC",
            "unknowns",
            NOW + 1_500,
            3_600,
        ),
        case("bare", "bare", NOW, 0),
        case("empty", "empty", NOW, 0),
        case("collecting", "collecting", NOW, 0),
        waiting("waiting", DEMO, "codex:spare"),
        waiting(
            "collecting, waiting",
            "collecting",
            "the folder /srv/share/a-home-with-a-long-name/.codex",
        ),
        case("edges", "edges", NOW, 0),
        case("two homes", "two homes", NOW, 0),
        case("two homes one label", "two homes one label", NOW, 0),
        case("one label", "one label", NOW, 0),
        case("shared without a window", "shared without a window", NOW, 0),
        case("lone", "lone", NOW, 0),
        case("output only", "output only", NOW, 0),
        case("output without capacity", "output without capacity", NOW, 0),
        case("cli row", "cli row", NOW, 0),
        case("more providers", "more providers", NOW, 0),
        case("pauses", "pauses", NOW, 0),
        case("projects", "projects", NOW, 0),
        case("providers", "providers", NOW, 0),
        case("usage states", "usage states", NOW, 0),
        case("resolved", "resolved", NOW, 0),
        case("every provider", "every provider", NOW, 0),
        case("hosts", "hosts", NOW, 0),
        case("written", "written", NOW, 0),
        case("helpers alone", "helpers alone", NOW, 0),
        filtered("a filter that finds sessions and subagents", "gpt WORKING"),
        filtered("a filter that finds subagents alone", "haiku low scout"),
        filtered("a filter that finds nothing", "zz"),
        Case {
            filter: "cu\u{2069}t",
            ..case("a filter that finds a name as shown", "written", NOW, 0)
        },
    ]
}

/// A snapshot as the page receives it. `to_value` would widen each f32 to
/// its f64 digits, which the wire never writes.
fn wire(snapshot: &Snapshot) -> Value {
    serde_json::from_str(&serde_json::to_string(snapshot).unwrap()).unwrap()
}

/// The wire of a named snapshot, with its unfamiliar values written in.
fn patched(name: &str, snapshot: &Snapshot) -> Value {
    let mut value = wire(snapshot);
    for (id, activity) in unfamiliar(name) {
        let rows = value["agents"].as_array_mut().unwrap();
        let row = rows.iter_mut().find(|row| row["row_id"] == *id).unwrap();
        row["activity"] = json!(activity);
    }
    value
}

fn fixture() -> String {
    let mut named = serde_json::Map::new();
    let mut by_name = HashMap::new();
    for (name, mut snapshot) in snapshots() {
        // Several cases change the demo's owners or liveness.
        ttam_core::kill::list_actions(&mut snapshot, &[]);
        for agent in &snapshot.agents {
            let state = agent.activity;
            let asks = agent.waiting_for.is_none() || state == Activity::Waiting;
            let failed = agent.failure.is_none() || state == Activity::Failed;
            assert!(asks && failed, "{name}: {} is {state:?}", agent.id);
        }
        named.insert(name.into(), patched(name, &snapshot));
        by_name.insert(name, snapshot);
    }
    by_name.insert(DEMO, snapshot_at(NOW));
    let cases: Vec<Value> = cases()
        .iter()
        .map(|case| case_value(case, &by_name[case.snapshot], unfamiliar(case.snapshot)))
        .collect();
    let value = json!({
        "column_order": COLUMN_ORDER.map(col_id),
        "cases": cases,
        "filters": filters(),
        "paths": paths(),
        "formats": formats(),
        "widths": widths(),
        "end": end(),
        "snapshots": named,
    });
    let mut out = String::new();
    write_value(&mut out, &value, 0);
    out + "\n"
}

/// What the terminal says around its confirmation to end a session, and the
/// browser view's own words for what only it meets, which the page writes.
fn end() -> Value {
    use crate::confirm;
    use ttam_core::kill;
    let why = kill::UNOBSERVED;
    json!({
        "heading": confirm::HEADING,
        "demo_note": confirm::DEMO_NOTE,
        "demo_outcome": confirm::DEMO_OUTCOME,
        "dwell_ms": confirm::DWELL.as_millis() as u64,
        "cannot": [[why, confirm::cannot(why)]],
        "cancelled": [[null, confirm::cancelled(None)], [why, confirm::cancelled(Some(why))]],
        "ending": [[4242, confirm::ending(4242)]],
        "gone": kill::Refusal::NoMatch(String::new()).brief(),
        "gone_from": [["work", confirm::unobserved_in("work")]],
        "nothing_else": confirm::ends_text(&kill::Ends::default()),
        "refusals": confirm::PAGE_REFUSALS.into_iter().map(|(reason, why)| (reason.to_owned(), json!(why))).collect::<serde_json::Map<_, _>>(),
        "no_answer": confirm::PAGE_NO_ANSWER,
        "unknown": confirm::PAGE_UNKNOWN,
    })
}

/// `value` indented down to the depth of a table row or a snapshot's agent,
/// each deeper value on one line, so a changed cell shows as one changed row.
fn write_value(out: &mut String, value: &Value, depth: usize) {
    const OPEN: usize = 4;
    let indent = |depth: usize| "  ".repeat(depth);
    let mut list = |open: char, close: char, items: Vec<(Option<&String>, &Value)>| {
        out.push(open);
        out.push('\n');
        let count = items.len();
        for (index, (name, item)) in items.into_iter().enumerate() {
            out.push_str(&indent(depth + 1));
            if let Some(name) = name {
                out.push_str(&Value::String(name.clone()).to_string());
                out.push_str(": ");
            }
            write_value(out, item, depth + 1);
            out.push_str(if index + 1 < count { ",\n" } else { "\n" });
        }
        out.push_str(&indent(depth));
        out.push(close);
    };
    match value {
        Value::Array(items) if depth < OPEN && !items.is_empty() => {
            list('[', ']', items.iter().map(|item| (None, item)).collect());
        }
        Value::Object(fields) if depth < OPEN && !fields.is_empty() => {
            list('{', '}', fields.iter().map(|(k, v)| (Some(k), v)).collect());
        }
        _ => out.push_str(&value.to_string()),
    }
}

const WIDTHS: &str = "web/widths.js";

/// What the terminal's width rule says of each code point, found by asking
/// `gw` itself: unicode-width's own width of the character alone, and how it
/// joins the characters around it in one cluster. The bits are those of
/// web/cells.js.
fn width_class(c: char) -> u8 {
    let gw = |text: String| gw(&text);
    let sound_mark = u8::from(matches!(c, '\u{ff9e}' | '\u{ff9f}'));
    let alone = gw(c.to_string()) as u8 - sound_mark;
    let after = |tail: &str| gw(format!("{c}{tail}"));
    let woman = "\u{200d}\u{1f469}";
    let presentation = if alone == 0 {
        after("\u{fe0f}") == 2
    } else {
        after(&format!("\u{fe0f}{woman}")) == 2
    };
    let modifier_base = alone > 0 && after("\u{1f3fb}") == 2;
    let text_presentation = alone != 1 && after("\u{fe0e}") == 1;
    let emoji = alone == 2 && after(woman) == 2 && !matches!(c, '\u{1f3fb}'..='\u{1f3ff}');
    alone
        | u8::from(emoji) << 2
        | u8::from(presentation) << 3
        | u8::from(modifier_base) << 4
        | u8::from(text_presentation) << 5
}

/// web/widths.js: each run of code points with one class, as the distance
/// from the previous run's start and the class.
fn widths_module() -> String {
    let (mut starts, mut classes) = (Vec::new(), Vec::new());
    let mut at = 0u32;
    let mut current = None;
    for cp in 0..=0x10_ffffu32 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        let class = width_class(c);
        if current != Some(class) {
            starts.push((cp - at).to_string());
            classes.push(class.to_string());
            at = cp;
            current = Some(class);
        }
    }
    let list = |items: Vec<String>| {
        let mut out = String::new();
        for line in items.chunks(40) {
            out.push_str("  ");
            out.push_str(&line.join(", "));
            out.push_str(",\n");
        }
        out
    };
    format!(
        "// Generated by crates/ttam/src/ui/web_cells.rs from the terminal's own width rule, which is the\n\
         // unicode-width crate's (MIT OR Apache-2.0, https://github.com/unicode-rs/unicode-width).\n\
         // Refresh with `TTAM_BLESS=1 cargo test web_cells`.\n\n\
         /** How far each run of code points starts after the one before. */\n\
         export const STARTS = [\n{}];\n\n\
         /** Each run's class: its width alone and how it joins a cluster, as web/cells.js reads it. */\n\
         export const CLASSES = [\n{}];\n",
        list(starts),
        list(classes)
    )
}

/// `text` as the committed `file`, a path from the repository's root, holds
/// it, or the file written anew under `TTAM_BLESS`.
fn assert_committed(file: &str, text: &str) {
    let path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join(file);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
        assert!(
            std::env::var_os("TTAM_BLESS").is_some(),
            "{file} changed; review and refresh with TTAM_BLESS=1 cargo test web_cells"
        );
        std::fs::write(&path, text).unwrap();
    }
}

#[test]
fn web_widths_match_the_committed_module() {
    assert_committed(WIDTHS, &widths_module());
}

#[test]
fn web_cells_match_the_committed_fixture() {
    use ttam_core::wire::schema_check::{SNAPSHOT, Schemas};
    let (strict, published) = (Schemas::load(), Schemas::published());
    for (name, snapshot) in snapshots() {
        strict.assert_valid(SNAPSHOT, None, &wire(&snapshot));
        // An unfamiliar value is one the published contract allows.
        published.assert_valid(SNAPSHOT, None, &patched(name, &snapshot));
    }
    assert_committed(FIXTURE, &fixture());
}
