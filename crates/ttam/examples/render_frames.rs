//! Render TTAM's synthetic review frames through the production renderer.
//!
//! ```text
//! cargo run --example render_frames -- [OUT_DIR]
//! ```
//!
//! Writes `<name>.txt`, `<name>.styles` and `<name>.html` for every scenario in
//! `ttam::ui::export::scenarios()` to OUT_DIR (default
//! `target/ui-review/frames`). Only synthetic demo data is rendered; nothing is
//! read from this machine.

use anyhow::{Context, Result};
use std::path::PathBuf;
use ttam::ui::export;

fn main() -> Result<()> {
    let mut out = PathBuf::from("target/ui-review/frames");
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("usage: render_frames [OUT_DIR]");
                return Ok(());
            }
            other => out = PathBuf::from(other),
        }
    }
    std::fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
    let mut count = 0;
    for scenario in export::scenarios() {
        let buffer = export::render(&scenario);
        let text = export::text(&buffer);
        let styles = export::style_map(&buffer, scenario.palette);
        let html = export::html(
            &buffer,
            scenario.palette,
            &format!("TTAM {}", scenario.name),
        );
        std::fs::write(out.join(format!("{}.txt", scenario.name)), &text)?;
        std::fs::write(out.join(format!("{}.styles", scenario.name)), &styles)?;
        std::fs::write(out.join(format!("{}.html", scenario.name)), &html)?;
        count += 1;
    }
    println!("rendered {count} frames to {}", out.display());
    Ok(())
}
