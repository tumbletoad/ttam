//! The terminal's title while the live view runs. A tab or the task bar shows
//! it while the view itself is out of sight. Only on Windows: a console tells
//! its title, so the one from before surely comes back. A Unix terminal tells
//! no program its title, and not every one keeps it.

use std::sync::{Mutex, PoisonError};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, SetLastError};
use windows_sys::Win32::System::Console::{GetConsoleTitleW, SetConsoleTitleW};

/// The longest title a console keeps, in UTF-16 units.
const LONGEST: usize = 64 * 1024;

/// NUL-terminated UTF-16.
#[derive(Debug, PartialEq)]
struct Title(Vec<u16>);

impl Title {
    fn new(title: &str) -> Self {
        Self(title.encode_utf16().chain([0]).collect())
    }

    /// The console's title in full, or none when it cannot be read.
    fn read() -> Option<Self> {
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
                return Some(Self(title));
            }
            if title.len() > LONGEST {
                return None;
            }
            title.resize(title.len() * 4, 0);
        }
    }

    /// Whether the console took it.
    fn write(&self) -> bool {
        // SAFETY: a title ends with a NUL.
        unsafe { SetConsoleTitleW(self.0.as_ptr()) != 0 }
    }
}

/// The title from before and TTAM's own, from the first [`show`] to
/// [`give_back`].
static SHOWN: Mutex<Option<(Title, String)>> = Mutex::new(None);

/// Show `title`. A title from before that cannot be read stays.
pub(super) fn show(title: String) {
    let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if shown.is_none() {
        *shown = Title::read().map(|before| (before, String::new()));
    }
    if let Some((_, own)) = shown.as_mut()
        && *own != title
        && Title::new(&title).write()
    {
        *own = title;
    }
}

/// Give back the title from before, once.
pub(super) fn give_back() {
    let shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some((before, _)) = shown {
        before.write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a child of itself, whose console is its own and has no window:
    /// started in any other way, the test leaves its console alone.
    #[test]
    fn a_console_gets_its_title_back_whole() {
        use std::os::windows::process::CommandExt;
        const OWN_CONSOLE: &str = "TTAM_TEST_OWN_CONSOLE";
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if std::env::var_os(OWN_CONSOLE).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ui::title::tests::a_console_gets_its_title_back_whole",
                ])
                .env(OWN_CONSOLE, "1")
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && said.contains("1 passed"),
                "{said}"
            );
            return;
        }
        let own = |title: &str| assert_eq!(Title::read(), Some(Title::new(title)));
        for before in ["", "before", &"é".repeat(1023), &"long ".repeat(2_000)] {
            assert!(Title::new(before).write());
            own(before);
            for count in ["2 waiting · TTAM", "TTAM"] {
                show(count.into());
                own(count);
            }
            give_back();
            own(before);
            // After a panic the terminal is given back twice, and by then the
            // title may be another program's.
            assert!(Title::new("another's").write());
            give_back();
            own("another's");
        }
    }
}
