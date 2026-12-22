//! The terminal's title while the live view runs. A tab or a task bar shows
//! it while the view itself is out of sight. The title from before comes back
//! with the terminal, and where TTAM cannot tell that it would, it sets none.

use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

/// The title from before, from [`take`] to [`give_back`].
static BEFORE: Mutex<Option<Before>> = Mutex::new(None);

/// A Unix terminal keeps it on a stack of its own, and tells no program what
/// it is.
#[cfg(not(windows))]
struct Before;

/// A Windows console tells it, and has no stack.
#[cfg(windows)]
struct Before(console::Title);

#[cfg(not(windows))]
impl Before {
    fn kept(out: &mut impl Write, var: impl Var) -> io::Result<Option<Self>> {
        if !has_stack(var) {
            return Ok(None);
        }
        out.write_all(b"\x1b[22;0t")?;
        out.flush()?;
        Ok(Some(Self))
    }

    fn restore(self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(b"\x1b[23;0t")?;
        out.flush()
    }
}

#[cfg(windows)]
impl Before {
    fn kept(_: &mut impl Write, _: impl Var) -> io::Result<Option<Self>> {
        Ok(console::title().map(Self))
    }

    fn restore(self, _: &mut impl Write) -> io::Result<()> {
        console::set_title(&self.0)
    }
}

/// Looks up an environment variable.
pub(super) trait Var: Fn(&str) -> Option<String> {}
impl<F: Fn(&str) -> Option<String>> Var for F {}

/// Whether the terminal brings a title back from its stack, by the variables
/// it sets for the programs in it. Asking the terminal would put its answer
/// among the key presses, and no answer tells of the stack. WezTerm, Konsole,
/// Ghostty and Windows Terminal set a title and ignore the stack. The names
/// and what each does are from their source code, 2026-12-22.
///
/// A variable may be left from the terminal this one was started in. Each
/// terminal sets `TERM`, so that goes first, and what xterm and VTE set counts
/// only where nothing names another terminal.
#[cfg_attr(windows, allow(dead_code))]
fn has_stack(var: impl Var) -> bool {
    let term = var("TERM").unwrap_or_default();
    let named = ["tmux", "xterm-kitty", "foot", "alacritty"];
    if named.iter().any(|known| term.starts_with(known)) {
        return true;
    }
    if var("KONSOLE_VERSION").is_some() {
        return false;
    }
    match var("TERM_PROGRAM").as_deref() {
        Some(program) => ["tmux", "iTerm.app"].contains(&program),
        None => {
            term.starts_with("xterm")
                && ["XTERM_VERSION", "VTE_VERSION"]
                    .iter()
                    .any(|name| var(name).is_some())
        }
    }
}

/// Keep the title for [`give_back`]. False when this terminal may not bring it
/// back: then its title stays as it is.
pub(super) fn take(out: &mut impl Write, var: impl Var) -> io::Result<bool> {
    let before = Before::kept(out, var)?;
    let kept = before.is_some();
    *BEFORE.lock().unwrap_or_else(PoisonError::into_inner) = before;
    Ok(kept)
}

/// Put `title` in place of the one kept.
#[cfg(not(windows))]
pub(super) fn show(out: &mut impl Write, title: &str) -> io::Result<()> {
    write!(out, "\x1b]0;{title}\x07")?;
    out.flush()
}

#[cfg(windows)]
pub(super) fn show(_: &mut impl Write, title: &str) -> io::Result<()> {
    console::set_title(&console::Title::new(title))
}

/// Give the kept title back, once.
pub(super) fn give_back(out: &mut impl Write) -> io::Result<()> {
    let before = BEFORE.lock().unwrap_or_else(PoisonError::into_inner).take();
    before.map_or(Ok(()), |before| before.restore(out))
}

#[cfg(windows)]
mod console {
    use std::io;
    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, SetLastError};
    use windows_sys::Win32::System::Console::{GetConsoleTitleW, SetConsoleTitleW};

    /// The longest title a console keeps, in UTF-16 units.
    const LONGEST: usize = 64 * 1024;

    /// NUL-terminated UTF-16.
    #[derive(Debug, PartialEq)]
    pub(super) struct Title(Vec<u16>);

    impl Title {
        pub(super) fn new(title: &str) -> Self {
            Self(title.encode_utf16().chain([0]).collect())
        }
    }

    /// The console's title in full, or none when it cannot be read.
    pub(super) fn title() -> Option<Title> {
        let mut title = vec![0u16; 1024];
        loop {
            // SAFETY: the buffer is valid for the length given with it.
            let length = unsafe {
                // Zero is the length of an empty title and of a failure.
                SetLastError(ERROR_SUCCESS);
                GetConsoleTitleW(title.as_mut_ptr(), title.len() as u32)
            } as usize;
            // SAFETY: always sound to call.
            if length == 0 && unsafe { GetLastError() } != ERROR_SUCCESS {
                return None;
            }
            // A title that fills the buffer may have been cut to it.
            if length + 1 < title.len() {
                title.truncate(length + 1);
                return Some(Title(title));
            }
            if title.len() > LONGEST {
                return None;
            }
            title.resize(title.len() * 4, 0);
        }
    }

    pub(super) fn set_title(title: &Title) -> io::Result<()> {
        // SAFETY: a title ends with a NUL.
        match unsafe { SetConsoleTitleW(title.0.as_ptr()) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(set: &[(&str, &str)]) -> impl Var {
        let set: Vec<_> = set
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        move |asked: &str| {
            let found = set.iter().find(|(name, _)| name == asked);
            found.map(|(_, value)| value.clone())
        }
    }

    /// The second variable of some is left from the terminal around it.
    #[test]
    fn a_title_is_set_only_in_a_terminal_that_brings_the_old_one_back() {
        const XTERM: (&str, &str) = ("TERM", "xterm-256color");
        const VTE: (&str, &str) = ("VTE_VERSION", "7600");
        for set in [
            &[("TERM", "tmux-256color")][..],
            &[("TERM", "screen-256color"), ("TERM_PROGRAM", "tmux")],
            &[("TERM", "xterm-kitty"), VTE],
            &[("TERM", "foot")],
            &[("TERM", "alacritty"), ("TERM_PROGRAM", "WezTerm")],
            &[XTERM, ("TERM_PROGRAM", "iTerm.app")],
            &[("TERM", "xterm"), ("XTERM_VERSION", "XTerm(390)")],
            &[XTERM, VTE],
        ] {
            assert!(has_stack(vars(set)), "{set:?}");
        }
        for set in [
            &[][..],
            &[XTERM],
            &[XTERM, VTE, ("KONSOLE_VERSION", "250400")],
            &[XTERM, VTE, ("TERM_PROGRAM", "WezTerm")],
            &[("TERM", "xterm-ghostty"), ("TERM_PROGRAM", "ghostty")],
            &[("TERM", "screen"), VTE],
            &[XTERM, ("TERM_PROGRAM", "Apple_Terminal")],
        ] {
            assert!(!has_stack(vars(set)), "{set:?}");
        }
    }

    /// The one title of before comes back however often the terminal is given
    /// back: after a panic that is twice, and the stack may hold another
    /// program's title.
    #[cfg(not(windows))]
    #[test]
    fn the_title_from_before_comes_back_once_where_it_was_kept() {
        let mut out = Vec::new();
        assert!(take(&mut out, vars(&[("TERM", "tmux-256color")])).unwrap());
        show(&mut out, "2 waiting · TTAM").unwrap();
        give_back(&mut out).unwrap();
        give_back(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[22;0t\x1b]0;2 waiting · TTAM\x07\x1b[23;0t"
        );
        let mut out = Vec::new();
        assert!(!take(&mut out, vars(&[])).unwrap());
        give_back(&mut out).unwrap();
        assert!(out.is_empty(), "{out:?}");
    }

    /// In a child, whose console is its own and has no window.
    #[cfg(windows)]
    #[test]
    fn a_console_gets_its_title_back_whole() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ui::title::tests::console_child", "--ignored"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "{said}"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "a child of a_console_gets_its_title_back_whole, which gives it a console of its own"]
    fn console_child() {
        let mut out = io::sink();
        for before in ["", "before", &"é".repeat(1023), &"long ".repeat(2_000)] {
            let before = console::Title::new(before);
            console::set_title(&before).unwrap();
            assert_eq!(console::title().as_ref(), Some(&before));
            assert!(take(&mut out, vars(&[])).unwrap());
            show(&mut out, "2 waiting · TTAM").unwrap();
            let shown = console::title();
            assert_eq!(shown, Some(console::Title::new("2 waiting · TTAM")));
            give_back(&mut out).unwrap();
            assert_eq!(console::title(), Some(before));
        }
    }
}
