//! The web page's own checks: its types, and its Node tests, which drive
//! its modules against this build's `ttam web`. Without Node on PATH they
//! are skipped; with Node, TypeScript must be installed by
//! `npm ci --ignore-scripts`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// Whether `node` runs; a test without it prints why it checked nothing. The
/// test runner must expand `web/test/*.test.js` itself, which Node does from
/// 21 on, and 22 is the oldest Node release still maintained.
fn node() -> bool {
    let Some(version) = Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
    else {
        eprintln!("skipped: no node on PATH, so the web page's checks did not run");
        return false;
    };
    let version = String::from_utf8_lossy(&version.stdout);
    let major = version
        .trim()
        .strip_prefix('v')
        .and_then(|rest| rest.split('.').next())
        .and_then(|major| major.parse::<u32>().ok());
    assert!(
        major.is_some_and(|major| major >= 22),
        "the web page's checks need Node 22 or later; node --version says {}",
        version.trim()
    );
    true
}

fn tsc() -> PathBuf {
    let tsc = root().join("node_modules/typescript/bin/tsc");
    assert!(
        tsc.is_file(),
        "TypeScript is not installed: run `npm ci --ignore-scripts` in {}",
        root().display()
    );
    tsc
}

fn run(command: &mut Command) {
    let out = command.current_dir(root()).output().unwrap();
    assert!(
        out.status.success(),
        "{command:?} failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_web_page_type_checks() {
    if node() {
        run(Command::new("node")
            .arg(tsc())
            .args(["-p", "web/jsconfig.json"]));
    }
}

#[test]
fn the_web_page_passes_its_tests_against_this_build() {
    if node() {
        tsc();
        // The tests start `ttam web`, which inherits this isolation; they
        // need the path that finds `node`.
        let fixture = tempfile::tempdir().unwrap();
        let mut command = Command::new("node");
        ttam_core::test_support::isolated(&mut command, fixture.path())
            .args(["--test", "web/test/*.test.js"])
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        // `ttam web` starts only where it can keep other users out.
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            command.env("TTAM_WEB_BIN", env!("CARGO_BIN_EXE_ttam"));
        }
        run(&mut command);
    }
}
