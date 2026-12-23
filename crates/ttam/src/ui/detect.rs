//! Which palette fits the terminal, asked once at the start.

use super::{
    ViewContext,
    theme::{Palette, Theme},
};
#[cfg(unix)]
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Detected {
    pub(super) palette: Palette,
    pub(super) reason: &'static str,
}

pub(super) fn detect_palette(requested: &str, probe: bool) -> Detected {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return Detected {
            palette: Palette::Mono,
            reason: "NO_COLOR",
        };
    }
    match requested {
        "dark" => Detected {
            palette: Palette::Dark,
            reason: "configured",
        },
        "light" => Detected {
            palette: Palette::Light,
            reason: "configured",
        },
        "ansi" => Detected {
            palette: Palette::Ansi,
            reason: "configured",
        },
        _ => auto_palette(probe),
    }
}

/// Apply a theme the settings page chose. `auto` reuses the detection made at
/// start, or detects again without querying the terminal, so the view never
/// waits for a reply.
pub(super) fn apply_theme(ctx: &mut ViewContext, theme: &str, auto: &mut Option<Detected>) {
    let detected = if theme == "auto" {
        *auto.get_or_insert_with(|| detect_palette("auto", false))
    } else {
        detect_palette(theme, false)
    };
    ctx.theme = Theme::new(detected.palette);
    ctx.theme_reason = detected.reason;
}

fn auto_palette(probe: bool) -> Detected {
    let truecolor = supports_truecolor();
    let pick = |dark: bool, reason: &'static str| Detected {
        palette: match (truecolor, dark) {
            (false, _) => Palette::Ansi,
            (true, true) => Palette::Dark,
            (true, false) => Palette::Light,
        },
        reason,
    };
    #[cfg(unix)]
    if probe && let Some(dark) = query_background(Duration::from_millis(100)) {
        return pick(dark, "terminal background (OSC 11)");
    }
    #[cfg(not(unix))]
    let _ = probe;
    if let Some(dark) = colorfgbg_is_dark(std::env::var("COLORFGBG").ok().as_deref()) {
        return pick(dark, "COLORFGBG");
    }
    #[cfg(windows)]
    if let Some(light) = windows::apps_use_light_theme() {
        return pick(!light, "Windows app theme");
    }
    Detected {
        palette: Palette::Ansi,
        reason: "background unknown, terminal colors",
    }
}

fn supports_truecolor() -> bool {
    if cfg!(windows) || std::env::var_os("WT_SESSION").is_some() {
        return true;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default().to_lowercase();
    matches!(var("COLORTERM").as_str(), "truecolor" | "24bit")
        || matches!(
            var("TERM_PROGRAM").as_str(),
            "ghostty" | "wezterm" | "iterm.app" | "vscode" | "tabby" | "hyper"
        )
        || var("TERM").contains("direct")
        || var("TERM").contains("ghostty")
        || var("TERM").contains("kitty")
}

/// `COLORFGBG` is `fg;bg` or `fg;default;bg`. Background 0–6 and 8 are dark.
pub(super) fn colorfgbg_is_dark(value: Option<&str>) -> Option<bool> {
    let background: u8 = value?.rsplit(';').next()?.trim().parse().ok()?;
    match background {
        0..=6 | 8 => Some(true),
        7 | 9..=15 => Some(false),
        _ => None,
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
/// Parse an OSC 11 reply such as `ESC ] 11 ; rgb:1919/1919/1c1c ESC \`.
pub(super) fn parse_osc11(bytes: &[u8]) -> Option<bool> {
    let text = String::from_utf8_lossy(bytes);
    let start = text.find("]11;")? + 4;
    let rest = &text[start..];
    let rest = rest
        .strip_prefix("rgba:")
        .or_else(|| rest.strip_prefix("rgb:"))?;
    let end = rest.find(['\u{7}', '\u{1b}'])?;
    let mut channels = rest[..end].split('/').map(|part| {
        let digits = part.len().clamp(1, 4) as u32;
        let value = u32::from_str_radix(part.get(..digits as usize)?, 16).ok()?;
        Some(value as f64 / f64::from(16u32.pow(digits) - 1))
    });
    let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b < 0.5)
}

#[cfg_attr(not(unix), allow(dead_code))]
/// True once a primary device attributes reply (`ESC [ ? … c`) arrived.
pub(super) fn has_da1_reply(bytes: &[u8]) -> bool {
    bytes.windows(3).enumerate().any(|(index, window)| {
        window == b"\x1b[?"
            && bytes[index + 3..]
                .iter()
                .find(|byte| !(byte.is_ascii_digit() || **byte == b';'))
                == Some(&b'c')
    })
}

/// Ask the terminal for its background, bounded by `timeout`. A DA1 query sent
/// right after lets terminals without OSC 11 support answer immediately, so no
/// late reply leaks into key input.
#[cfg(unix)]
fn query_background(timeout: Duration) -> Option<bool> {
    let mut out = io::stdout();
    out.write_all(b"\x1b]11;?\x1b\\\x1b[c").ok()?;
    out.flush().ok()?;
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::with_capacity(128);
    let mut result = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut poll = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = left.as_millis().clamp(1, 1000) as libc::c_int;
        // SAFETY: one valid pollfd for the duration of the call.
        if unsafe { libc::poll(&mut poll, 1, millis) } <= 0 {
            break;
        }
        let mut chunk = [0u8; 256];
        // SAFETY: the buffer is valid for its full length.
        let read = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read <= 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read as usize]);
        if result.is_none() {
            result = parse_osc11(&bytes);
        }
        if has_da1_reply(&bytes) || bytes.len() > 4096 {
            break;
        }
    }
    result
}

/// The local UTC offset at an instant, in seconds.
pub(super) fn local_offset_seconds(at_ms: u64) -> i32 {
    #[cfg(unix)]
    {
        let time = (at_ms / 1000) as libc::time_t;
        // SAFETY: zeroed `tm` is a valid output buffer for localtime_r.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the call.
        if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
            return 0;
        }
        tm.tm_gmtoff as i32
    }
    #[cfg(windows)]
    {
        windows::utc_offset_seconds(at_ms).unwrap_or(0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = at_ms;
        0
    }
}

#[cfg(windows)]
mod windows {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime([u16; 8]);
    /// 100 ns since 1601: the low half, then the high one.
    #[repr(C)]
    #[derive(Default)]
    struct FileTime([u32; 2]);
    impl FileTime {
        fn new(ticks: u64) -> Self {
            Self([ticks as u32, (ticks >> 32) as u32])
        }
        fn ticks(&self) -> i64 {
            (u64::from(self.0[1]) << 32 | u64::from(self.0[0])) as i64
        }
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file: *const FileTime, system: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTimeEx(
            zone: *const core::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
        ) -> i32;
        fn SystemTimeToFileTime(system: *const SystemTime, file: *mut FileTime) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut core::ffi::c_void,
            size: *mut u32,
        ) -> i32;
    }

    /// By the rules of the user's time zone in the year of `at_ms`.
    pub fn utc_offset_seconds(at_ms: u64) -> Option<i32> {
        const SECOND: u64 = 10_000_000;
        const EPOCH: u64 = 11_644_473_600 * SECOND;
        let at = FileTime::new((at_ms / 1000).checked_mul(SECOND)?.checked_add(EPOCH)?);
        let (mut utc, mut local) = (SystemTime::default(), SystemTime::default());
        let mut shifted = FileTime::default();
        // SAFETY: the pointers are valid for the calls; no zone means the
        // user's own.
        let converted = unsafe {
            FileTimeToSystemTime(&at, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) != 0
                && SystemTimeToFileTime(&local, &mut shifted) != 0
        };
        converted.then(|| ((shifted.ticks() - at.ticks()) / SECOND as i64) as i32)
    }

    /// The per-user Windows app theme, which Windows Terminal can follow.
    pub fn apps_use_light_theme() -> Option<bool> {
        const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
        const RRF_RT_REG_DWORD: u32 = 0x10;
        let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
            .encode_utf16()
            .collect();
        let value: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut data = 0u32;
        let mut size = 4u32;
        // SAFETY: valid NUL-terminated strings and a 4-byte output buffer.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut data as *mut u32).cast(),
                &mut size,
            )
        };
        (status == 0).then_some(data != 0)
    }
}
