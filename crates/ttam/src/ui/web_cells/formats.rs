use crate::ui::{
    plan::credit_balance,
    text::{age, bytes, cpu_text, out_tokens, percent, short_path, tokens, truncate, tw},
    view::View,
};
use serde_json::{Value, json};
use ttam_core::demo::{FROZEN_NOW_MS as NOW, HOME, snapshot_at};

/// The demo's rows that match each filter: one for each thing it reads, in
/// the words of the record and in those of the row.
pub(super) fn filters() -> Vec<Value> {
    let demo = snapshot_at(NOW);
    let filters = [
        " \u{2003}",
        "dev-72",
        "ANTIGRAVITY",
        "codex-work",
        "bec52882d4eb",
        "~/dev/api",
        "pairing-timeout",
        "projects/ttam",
        "claude-opus",
        "opus-5.5·high",
        "6.1-sol medium",
        "explore",
        "t3-code",
        "mcp__playwright",
        "playwright…",
        "quiet",
        "verified shell",
        "reported",
        "3812",
        "codex\u{2003}idle",
        "codex idle zz",
        "failed usage limit",
        "waiting approve",
    ];
    let found = |filter: &str| {
        let view = View::build(&demo, filter, NOW);
        view.selectable().map(|(_, id)| id).collect::<Vec<_>>()
    };
    filters.map(|filter| json!([filter, found(filter)])).into()
}

/// Paths as PROJECT shortens them by the home.
pub(super) fn paths() -> Vec<Value> {
    let windows = r"C:\Users\Demo";
    [
        ("/home/demo", HOME),
        ("/home/demo/Projects/ttam", HOME),
        ("/home/demo/", "/home/demo/"),
        ("/home/demox/notes", HOME),
        ("/srv/home/demo/notes", HOME),
        (r"c:\users\demo\src\app", windows),
        (r"C:\Users\Demo", r"C:\Users\Demo\"),
    ]
    .into_iter()
    .map(|(path, home)| {
        json!({ "path": path, "home": home, "text": short_path(path, Some(home), usize::MAX) })
    })
    .collect()
}

/// What each formatter writes at both sides of each of its rounding and unit
/// edges.
pub(super) fn formats() -> Value {
    const DAY: u64 = 86_400_000;
    let tokens_at = [
        0,
        999,
        1_000,
        1_049,
        1_050,
        1_051,
        1_150,
        9_949,
        9_950,
        9_951,
        10_499,
        10_500,
        999_499,
        999_500,
        999_999,
        1_000_000,
        1_005_000,
        1_015_000,
        9_994_999,
        9_995_000,
        9_995_001,
        10_050_000,
        99_949_999,
        99_950_000,
        100_500_000,
        9_007_199_254_740_991,
    ];
    let bytes_at = [
        0,
        1,
        1_023,
        1_024,
        (1 << 20) - 1,
        1 << 20,
        (1 << 20) + (1 << 19) - 1,
        (1 << 20) + (1 << 19),
        (5 << 20) / 2,
        1_048_051_712,
        (1_000 << 20) - 1,
        1_000 << 20,
        (1_075 << 20) - 1,
        1_075 << 20,
        1_127_428_915,
        9_007_199_254_740_991,
    ];
    let percent_at: [f32; 15] = [
        0.0, 0.04, 0.05, 0.15, 0.25, 0.95, 0.99, 1.0, 9.95, 99.94, 99.95, 99.96, 100.0, 100.5,
        101.5,
    ];
    let age_at = [
        0,
        999,
        1_000,
        59_999,
        60_000,
        3_599_999,
        3_600_000,
        3_660_000,
        35_999_999,
        36_000_000,
        DAY - 1,
        DAY,
        DAY + 3_599_999,
        DAY + 3_600_000,
        10 * DAY - 1,
        10 * DAY,
        999 * DAY,
        1_000 * DAY,
    ];
    json!({
        "tokens": tokens_at.map(|n| json!([n, tokens(n)])),
        "out_tokens": tokens_at.map(|n| json!([n, out_tokens(n)])),
        "bytes": bytes_at.map(|n| json!([n, bytes(n)])),
        "percent": percent_at.map(|v| json!([v, percent(v)])),
        "cpu": percent_at.map(|v| json!([v, cpu_text(Some(v))])),
        "age": age_at.map(|ms| json!([ms, age(ms)])),
        "credits": credits_at().iter().map(|&text| json!([text, credit_balance(text)])).collect::<Vec<_>>(),
    })
}

/// Credit balances at the edges of how a number can be written: exponents
/// with leading zeros, at and past the bounds kept and past the integers the
/// terminal parses, negative zero, a fraction that rounds up into one more
/// digit or one more group, and text that is no number.
fn credits_at() -> Vec<&'static str> {
    vec![
        "53137.25257",
        "1200.5",
        "-12345.5",
        "2.5e16",
        "0.5e-1",
        "1e00000000000000000002",
        "1e+00000000000000000002",
        "1e-00000000000000000001",
        "5e-0001",
        "1e0000000000000000000000000000001000",
        "1e0000000000000000000000000000001001",
        "1e1000",
        "1e1001",
        "1e-1000",
        "1e-1001",
        "1e9223372036854775807",
        "1e9223372036854775808",
        "1e-9223372036854775808",
        "1e-9223372036854775809",
        "1e-0",
        "1e+0",
        "-0",
        "-0.0",
        "-0e5",
        "-0.4",
        "-0.5",
        "+0",
        "0.5",
        "0.49",
        ".5",
        "5.",
        "999.5",
        "9999.4",
        "9999.5",
        "99999.5",
        "999999.5",
        "-9999.5",
        "9.9995e3",
        "0.00099995e7",
        "00012345",
        "123456789012345678901.5",
        " 42 ",
        "\t7\n",
        "1,200",
        "1e",
        "1e+",
        "1e+-1",
        "1e--1",
        "e5",
        ".",
        "-",
        "+",
        "",
        "1.2.3",
        "0x10",
        "inf",
        "NaN",
    ]
}

/// Text in each class of cluster the terminal measures: wide, fullwidth and
/// halfwidth, zero-width, combining and emoji sequences, with its width and
/// how `truncate` cuts it at each width up to one past it.
pub(super) fn widths() -> Vec<Value> {
    [
        "plain ascii",
        "\u{ff76}\u{ff9e}\u{ff77}\u{ff9e}\u{ff78}\u{ff9e}\u{ff79}\u{ff9e}\u{ff7a}\u{ff9e}\u{ff7b}\u{ff9e}\u{ff7c}\u{ff9e}",
        "\u{ff76}\u{3099}\u{ff77}\u{3099}\u{ff78}\u{3099}",
        "\u{30ab}\u{3099}\u{30ad}\u{3099}",
        "日本語テキスト",
        "ｈｅｌｌｏ",
        "한국어 \u{1100}\u{1161}\u{11a8}",
        "e\u{301}le\u{300}ve Z\u{351}\u{352}\u{353}",
        "a\u{200b}b\u{ad}c\u{feff}d\u{200d}e",
        "a\u{7}b\u{1b}c",
        "👩\u{200d}👩\u{200d}👧\u{200d}👦 family",
        "👍🏽 ok ☝🏽",
        "❤\u{fe0f} ❤ ❤\u{fe0f}\u{200d}🔥 ❤\u{200d}🔥",
        "⌚\u{fe0e} ⌚ ⌚\u{fe0f}",
        "1\u{fe0f}\u{20e3} #\u{fe0f}\u{20e3} 1\u{20e3}",
        "🇳🇱🇧🇪 🇳",
        "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f} flag",
        "🧑🏽\u{200d}💻 dev",
        "नमस्ते क्षत्रिय",
        "กำ ไทย",
        "لا عربي",
        "葛\u{e0100} 漢\u{fe00}",
        "abc日本😀x",
        "↳ ▍━╌▁█ ·…",
    ]
    .into_iter()
    .map(|text| {
        let width = tw(text);
        let cuts: Vec<String> = (0..=width + 1).map(|cells| truncate(text, cells)).collect();
        json!({ "text": text, "width": width, "cuts": cuts })
    })
    .collect()
}
