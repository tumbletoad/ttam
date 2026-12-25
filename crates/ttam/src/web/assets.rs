//! The files of web/ that the page is made of, each at its own path. They
//! carry no data: the setup and the snapshots come from `/api/`.

pub(crate) struct Asset {
    pub(crate) path: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) body: &'static [u8],
}

pub(crate) const CSS: &str = "text/css; charset=utf-8";
pub(crate) const JSON: &str = "application/json";

/// The Content-Type of a file of web/ by its extension. A file of another
/// kind fails the build.
const fn content_type(file: &str) -> &'static str {
    if ends_with(file, ".html") {
        "text/html; charset=utf-8"
    } else if ends_with(file, ".js") {
        "text/javascript; charset=utf-8"
    } else if ends_with(file, ".css") {
        CSS
    } else if ends_with(file, ".svg") {
        "image/svg+xml"
    } else {
        panic!("web/ serves no file of this kind")
    }
}

const fn ends_with(text: &str, end: &str) -> bool {
    let (text, end) = (text.as_bytes(), end.as_bytes());
    if end.len() > text.len() {
        return false;
    }
    let start = text.len() - end.len();
    let mut at = 0;
    while at < end.len() {
        if text[start + at] != end[at] {
            return false;
        }
        at += 1;
    }
    true
}

/// A file of web/, at `/` and its name unless a path is given.
macro_rules! asset {
    ($file:literal) => {
        asset!(concat!("/", $file), $file)
    };
    ($path:expr, $file:literal) => {
        Asset {
            path: $path,
            content_type: content_type($file),
            body: include_bytes!(concat!("../../../../web/", $file)),
        }
    };
}

pub(crate) const FILES: &[Asset] = &[
    asset!("/", "index.html"),
    asset!("base.css"),
    asset!("app.css"),
    asset!("icon.svg"),
    asset!("app.js"),
    asset!("page.js"),
    asset!("view.js"),
    asset!("dom.js"),
    asset!("elements.js"),
    asset!("draw-agents.js"),
    asset!("draw-plan.js"),
    asset!("draw-details.js"),
    asset!("draw-timeline.js"),
    asset!("draw-pauses.js"),
    asset!("draw-lists.js"),
    asset!("draw-cards.js"),
    asset!("agents.js"),
    asset!("bar.js"),
    asset!("plan.js"),
    asset!("details.js"),
    asset!("cards.js"),
    asset!("timeline.js"),
    asset!("pauses.js"),
    asset!("projects.js"),
    asset!("resources.js"),
    asset!("help.js"),
    asset!("end.js"),
    asset!("selection.js"),
    asset!("cells.js"),
    asset!("widths.js"),
    asset!("client.js"),
    asset!("token.js"),
    asset!("reader.js"),
    asset!("wire-schema.js"),
];
