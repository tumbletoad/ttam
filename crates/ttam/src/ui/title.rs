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
    fn kept(out: &mut impl Write, terminal: Option<&str>) -> io::Result<Option<Self>> {
        if !terminal.is_some_and(has_stack) {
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
    fn kept(_: &mut impl Write, _: Option<&str>) -> io::Result<Option<Self>> {
        Ok(console::title().map(Self))
    }

    fn restore(self, _: &mut impl Write) -> io::Result<()> {
        console::set_title(&self.0)
    }
}

/// Whether the terminal that gives `name` for itself brings a title back from
/// its stack. No answer says so, and one without a stack stays silent:
/// WezTerm, Konsole, Ghostty and Windows Terminal set a title and ignore the
/// stack (their source code, 2026-12-22).
#[cfg_attr(windows, allow(dead_code))]
fn has_stack(name: &str) -> bool {
    ["XTerm(", "VTE(", "kitty(", "foot(", "iTerm2 ", "tmux "]
        .iter()
        .any(|known| name.starts_with(known))
}

/// Keep the title for [`give_back`]. False when this terminal, by the name it
/// gives for itself, may not bring it back: then its title stays as it is.
pub(super) fn take(out: &mut impl Write, terminal: Option<&str>) -> io::Result<bool> {
    let before = Before::kept(out, terminal)?;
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

    #[test]
    fn only_a_terminal_with_a_title_stack_is_named_for_one() {
        for name in ["XTerm(390)", "VTE(7600)", "kitty(0.42.1)", "tmux 3.4"] {
            assert!(has_stack(name), "{name}");
        }
        for name in ["WezTerm 20240203", "Konsole 25.04.0", "ghostty 1.2.0", ""] {
            assert!(!has_stack(name), "{name}");
        }
    }

    /// The one title of before comes back however often the terminal is given
    /// back: after a panic that is twice, and the stack may hold another
    /// program's title.
    #[cfg(not(windows))]
    #[test]
    fn the_title_from_before_comes_back_once_where_it_was_kept() {
        let mut out = Vec::new();
        assert!(take(&mut out, Some("tmux 3.4")).unwrap());
        show(&mut out, "2 waiting · TTAM").unwrap();
        give_back(&mut out).unwrap();
        give_back(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\x1b[22;0t\x1b]0;2 waiting · TTAM\x07\x1b[23;0t"
        );
        let mut out = Vec::new();
        assert!(!take(&mut out, Some("WezTerm 20240203")).unwrap());
        assert!(!take(&mut out, None).unwrap());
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
            assert!(take(&mut out, None).unwrap());
            show(&mut out, "2 waiting · TTAM").unwrap();
            let shown = console::title();
            assert_eq!(shown, Some(console::Title::new("2 waiting · TTAM")));
            give_back(&mut out).unwrap();
            assert_eq!(console::title(), Some(before));
        }
    }
}
