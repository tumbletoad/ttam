//! The README stays a page a person reads: detail goes to the documents it
//! links, not into a wall of text on the front page.

use std::path::Path;

/// The longest paragraph or list item, in characters. The README's own
/// longest is about 460.
const LIMIT: usize = 600;

#[test]
fn no_paragraph_of_the_readme_is_a_wall_of_text() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = std::fs::read_to_string(&path).expect("README.md is readable");
    let long: Vec<String> = paragraphs(&readme)
        .into_iter()
        .filter(|text| text.chars().count() > LIMIT)
        .map(|text| {
            let start: String = text.chars().take(60).collect();
            format!("  {} characters: {start}…", text.chars().count())
        })
        .collect();
    assert!(
        long.is_empty(),
        "README.md has a paragraph or list item over {LIMIT} characters. Keep the README short: \
         put the detail in docs/guide.md, docs/account-usage.md or docs/design.md and link to it.\n{}",
        long.join("\n")
    );
}

/// The prose of a Markdown text: each paragraph and each list item, its lines
/// joined. Code blocks, headings and tables are left out.
fn paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("```") {
            in_code = !in_code;
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        if in_code {
            continue;
        }
        let other = line.is_empty() || line.starts_with('#') || line.starts_with('|');
        if (other || starts_item(line)) && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        if !other {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(line);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

#[test]
fn a_fence_ends_the_paragraph_before_it() {
    let text = "First paragraph.
```sh
code
```
Second paragraph.
";
    assert_eq!(paragraphs(text), ["First paragraph.", "Second paragraph."]);
}

fn starts_item(line: &str) -> bool {
    line.starts_with("- ")
        || line.starts_with("* ")
        || line
            .split_once(". ")
            .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}
