//! The terminal's title while the live view runs. A tab or a task bar shows
//! it while the view itself is out of sight. The title from before comes back
//! with the terminal.

use crossterm::{execute, terminal::SetTitle};
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

/// The title from before, from [`take`] to [`give_back`].
static BEFORE: Mutex<Option<Before>> = Mutex::new(None);

/// A Unix terminal keeps it on a stack of its own, without telling it.
#[cfg(not(windows))]
struct Before;

/// A Windows console tells it, and has no stack. NUL-terminated UTF-16.
#[cfg(windows)]
struct Before(Vec<u16>);

impl Before {
    #[cfg(not(windows))]
    fn kept(out: &mut impl Write) -> io::Result<Self> {
        write!(out, "\x1b[22;0t")?;
        out.flush()?;
        Ok(Self)
    }

    #[cfg(windows)]
    fn kept(_: &mut impl Write) -> io::Result<Self> {
        let mut title = vec![0u16; 4096];
        // SAFETY: the buffer is valid for the length given with it.
        let length = unsafe {
            windows_sys::Win32::System::Console::GetConsoleTitleW(
                title.as_mut_ptr(),
                title.len() as u32,
            )
        } as usize;
        title.truncate(length.min(title.len() - 1));
        title.push(0);
        Ok(Self(title))
    }

    /// The empty title is for a terminal without the stack, where the view's
    /// would stay.
    #[cfg(not(windows))]
    fn restore(self, out: &mut impl Write) -> io::Result<()> {
        write!(out, "\x1b]0;\x07\x1b[23;0t")?;
        out.flush()
    }

    #[cfg(windows)]
    fn restore(self, _: &mut impl Write) -> io::Result<()> {
        // SAFETY: the title ends with a NUL.
        match unsafe { windows_sys::Win32::System::Console::SetConsoleTitleW(self.0.as_ptr()) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

/// Keep the title for [`give_back`].
pub(super) fn take(out: &mut impl Write) -> io::Result<()> {
    let before = Before::kept(out)?;
    *BEFORE.lock().unwrap_or_else(PoisonError::into_inner) = Some(before);
    Ok(())
}

/// Put `title` in place of the one kept.
pub(super) fn show(out: &mut impl Write, title: &str) -> io::Result<()> {
    execute!(out, SetTitle(title))
}

/// Give the kept title back, once.
pub(super) fn give_back(out: &mut impl Write) -> io::Result<()> {
    let before = BEFORE.lock().unwrap_or_else(PoisonError::into_inner).take();
    before.map_or(Ok(()), |before| before.restore(out))
}

/// The one title of before comes back however often the terminal is given
/// back: after a panic that is twice, and the stack may hold another
/// program's title.
#[cfg(all(test, not(windows)))]
#[test]
fn the_title_from_before_comes_back_once() {
    let mut out = Vec::new();
    take(&mut out).unwrap();
    show(&mut out, "2 waiting · TTAM").unwrap();
    give_back(&mut out).unwrap();
    give_back(&mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "\x1b[22;0t\x1b]0;2 waiting · TTAM\x07\x1b]0;\x07\x1b[23;0t"
    );
}
