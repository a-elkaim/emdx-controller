//! A list to pick from with the arrow keys, in the terminal: ↑/↓ (or k/j) move,
//! Enter picks, Ctrl+C cancels. Raw mode through termios on Linux, through the
//! console API on Windows; without a terminal, callers ask in another way.
//!
//! The terminal is always put back as it was: on every return, and also when the
//! process panics or is stopped by a signal (terminate, hang-up, quit, interrupt)
//! while the list is shown.

use std::io::{IsTerminal, Read, Write};

use anyhow::{bail, Result};

/// What a key press does
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    Home,
    End,
    Pick,
    Cancel,
    Other,
}

/// The key at the start of `bytes` (what one read gives: an arrow is 3 bytes)
pub(crate) fn key(bytes: &[u8]) -> Key {
    match bytes {
        [0x1b, b'[' | b'O', b'A', ..] | [b'k', ..] => Key::Up,
        [0x1b, b'[' | b'O', b'B', ..] | [b'j', ..] => Key::Down,
        [0x1b, b'[' | b'O', b'H', ..] | [0x1b, b'[', b'1', b'~', ..] => Key::Home,
        [0x1b, b'[' | b'O', b'F', ..] | [0x1b, b'[', b'4', b'~', ..] => Key::End,
        [b'\r' | b'\n', ..] => Key::Pick,
        // Ctrl+C, Ctrl+D, q
        [0x03 | 0x04 | b'q', ..] => Key::Cancel,
        _ => Key::Other,
    }
}

/// The selection after `key`, in a list of `len` (wrapping around at the ends)
pub(crate) fn moved(selected: usize, key: Key, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    match key {
        Key::Up => (selected + len - 1) % len,
        Key::Down => (selected + 1) % len,
        Key::Home => 0,
        Key::End => len - 1,
        _ => selected,
    }
}

/// Text safe to print: control characters (escape sequences a Wi-Fi network name
/// could carry, to rewrite the screen or set the clipboard) shown as `?`
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// At most `width` characters, `…` when cut
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The first item shown, so that `selected` is in view in a window of `rows`
pub(crate) fn scrolled(top: usize, selected: usize, rows: usize, len: usize) -> usize {
    let rows = rows.max(1);
    let top = if selected < top {
        selected
    } else if selected >= top + rows {
        selected + 1 - rows
    } else {
        top
    };
    top.min(len.saturating_sub(rows))
}

/// The list as shown, `rows` items from `top`, each cut to `width`: the selected
/// one marked and highlighted, then a help line (always `rows + 1` lines)
pub(crate) fn render(items: &[String], selected: usize, top: usize, rows: usize, width: usize) -> String {
    let mut out = String::new();
    let shown = rows.min(items.len());
    let full_width = width.max(10);
    let width = width.saturating_sub(7).max(10);
    for (i, item) in items.iter().enumerate().skip(top).take(shown) {
        let item = fit(&printable(item), width);
        if i == selected {
            out.push_str(&format!("\x1b[2K  \x1b[1;36m❯ \x1b[7m {item} \x1b[0m\r\n"));
        } else {
            out.push_str(&format!("\x1b[2K     {item}\r\n"));
        }
    }
    let more = match (top > 0, top + shown < items.len()) {
        (true, true) => "  (↑↓ more)",
        (true, false) => "  (↑ more)",
        (false, true) => "  (↓ more)",
        (false, false) => "",
    };
    let hint_budget = full_width.saturating_sub(more.chars().count());
    let help = if hint_budget >= 4 {
        format!(
            "{}{more}",
            fit("  ↑/↓ to choose, Enter to pick, Ctrl+C to cancel", hint_budget)
        )
    } else {
        fit(more.trim_start(), full_width)
    };
    out.push_str(&format!("\x1b[2K\x1b[2m{help}\x1b[0m\r\n"));
    out
}

/// A panic puts the terminal back too (release builds abort on panic, after the
/// hook runs)
fn restore_on_panic() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            sys::restore_terminal();
            previous(info);
        }));
    });
}

/// Raw mode through termios, put back from signal handlers too
#[cfg(unix)]
mod sys {
    use std::{
        io::Write as _,
        sync::atomic::{AtomicBool, Ordering},
    };

    use anyhow::{bail, Result};

    /// The terminal's size: (rows, columns), or a safe guess
    pub(super) fn terminal_size() -> (usize, usize) {
        // SAFETY: TIOCGWINSZ fills a winsize for a terminal descriptor
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
        if ok && size.ws_row > 0 && size.ws_col > 0 {
            (usize::from(size.ws_row), usize::from(size.ws_col))
        } else {
            (24, 80)
        }
    }

    /// The terminal's settings before raw mode, while it is on (for the panic hook and
    /// the signal handlers, which can't take a lock)
    static RAW_ON: AtomicBool = AtomicBool::new(false);
    static mut SAVED: libc::termios = unsafe { std::mem::zeroed() };

    /// Put the terminal back, once: from the normal path, a panic or a signal (only
    /// async-signal-safe calls)
    pub(super) fn restore_terminal() {
        if RAW_ON.swap(false, Ordering::SeqCst) {
            // SAFETY: SAVED was written before RAW_ON was set, and isn't written again
            // until RAW_ON is false
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, std::ptr::addr_of!(SAVED));
                let show = b"\x1b[?25h";
                libc::write(libc::STDOUT_FILENO, show.as_ptr().cast(), show.len());
            }
        }
    }

    /// The signals that stop the process while the list is shown
    const STOPPING: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGINT];

    extern "C" fn on_signal(signal: libc::c_int) {
        restore_terminal();
        // SAFETY: back to the default action, then the signal again: the process
        // stops as it would have, with the terminal restored
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }

    /// The terminal as it was, put back when dropped (also on an error, a panic or a
    /// signal)
    pub(super) struct RawMode {
        previous: [libc::sighandler_t; 4],
    }

    impl RawMode {
        /// No echo, a key at a time, Ctrl+C read as a key (so the terminal is always
        /// restored before stopping)
        pub(super) fn on() -> Result<RawMode> {
            let fd = libc::STDIN_FILENO;
            let mut saved: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: tcgetattr fills `saved` for a valid descriptor
            if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
                bail!("the terminal can't be read: {}", std::io::Error::last_os_error());
            }
            let mut raw = saved;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            super::restore_on_panic();
            // SAFETY: nothing reads SAVED while RAW_ON is false
            unsafe { *std::ptr::addr_of_mut!(SAVED) = saved };
            RAW_ON.store(true, Ordering::SeqCst);
            let mut previous = [libc::SIG_DFL; 4];
            for (slot, signal) in previous.iter_mut().zip(STOPPING) {
                // SAFETY: installs a handler that only makes async-signal-safe calls
                *slot = unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
            }
            // SAFETY: applies a copy of the current settings, changed above
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
                let e = std::io::Error::last_os_error();
                drop(RawMode { previous });
                bail!("the terminal can't be set: {e}");
            }
            Ok(RawMode { previous })
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            restore_terminal();
            for (handler, signal) in self.previous.iter().zip(STOPPING) {
                // SAFETY: puts back the handlers found in `on`
                unsafe { libc::signal(signal, *handler) };
            }
            let _ = std::io::stdout().flush();
        }
    }
}

/// Raw mode through the console API: no line editing, no echo, Ctrl+C read as a
/// key, and keys sent as VT sequences (an arrow is `ESC [ A`, as on Linux), so the
/// same [`key`](super::key) reads them. Output understands the same escape codes.
#[cfg(windows)]
mod sys {
    use std::{
        io::Write as _,
        sync::atomic::{AtomicBool, AtomicU32, Ordering},
    };

    use anyhow::{bail, Result};
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::Console::{
            GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, SetConsoleCtrlHandler,
            SetConsoleMode, WriteConsoleW, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT,
            ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        },
    };

    fn handle(which: u32) -> Option<HANDLE> {
        // SAFETY: GetStdHandle only reads the process's standard handles
        let h = unsafe { GetStdHandle(which) };
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
    }

    /// The console window's size: (rows, columns), or a safe guess
    pub(super) fn terminal_size() -> (usize, usize) {
        let Some(out) = handle(STD_OUTPUT_HANDLE) else {
            return (24, 80);
        };
        // SAFETY: fills a CONSOLE_SCREEN_BUFFER_INFO for a console handle
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
        if unsafe { GetConsoleScreenBufferInfo(out, &mut info) } == 0 {
            return (24, 80);
        }
        let w = info.srWindow;
        let rows = i32::from(w.Bottom) - i32::from(w.Top) + 1;
        let cols = i32::from(w.Right) - i32::from(w.Left) + 1;
        if rows > 0 && cols > 0 {
            (rows as usize, cols as usize)
        } else {
            (24, 80)
        }
    }

    /// The console's modes before raw mode, while it is on (for the panic hook and
    /// the console control handler, which can't take a lock)
    static RAW_ON: AtomicBool = AtomicBool::new(false);
    static SAVED_IN: AtomicU32 = AtomicU32::new(0);
    static SAVED_OUT: AtomicU32 = AtomicU32::new(0);

    /// Put the console back, once: from the normal path, a panic or a control event
    pub(super) fn restore_terminal() {
        if RAW_ON.swap(false, Ordering::SeqCst) {
            if let (Some(input), Some(out)) = (handle(STD_INPUT_HANDLE), handle(STD_OUTPUT_HANDLE)) {
                // SAFETY: sets the modes read in `on` back, on the process's console
                unsafe {
                    SetConsoleMode(input, SAVED_IN.load(Ordering::SeqCst));
                    let show: Vec<u16> = "\x1b[?25h".encode_utf16().collect();
                    WriteConsoleW(out, show.as_ptr(), show.len() as u32, std::ptr::null_mut(), std::ptr::null());
                    SetConsoleMode(out, SAVED_OUT.load(Ordering::SeqCst));
                }
            }
        }
    }

    /// Ctrl+Break, the console closing, log-off, shutdown: put the console back,
    /// then let Windows go on as it would have (FALSE: not handled here)
    unsafe extern "system" fn on_control(_event: u32) -> i32 {
        restore_terminal();
        0
    }

    /// The console as it was, put back when dropped (also on an error, a panic or a
    /// control event)
    pub(super) struct RawMode;

    impl RawMode {
        pub(super) fn on() -> Result<RawMode> {
            let (Some(input), Some(out)) = (handle(STD_INPUT_HANDLE), handle(STD_OUTPUT_HANDLE))
            else {
                bail!("no console");
            };
            let (mut in_mode, mut out_mode) = (0u32, 0u32);
            // SAFETY: GetConsoleMode writes one u32 for a console handle
            if unsafe { GetConsoleMode(input, &mut in_mode) } == 0
                || unsafe { GetConsoleMode(out, &mut out_mode) } == 0
            {
                bail!("the console can't be read: {}", std::io::Error::last_os_error());
            }
            super::restore_on_panic();
            SAVED_IN.store(in_mode, Ordering::SeqCst);
            SAVED_OUT.store(out_mode, Ordering::SeqCst);
            RAW_ON.store(true, Ordering::SeqCst);
            // SAFETY: registers a handler that only restores the console modes
            unsafe { SetConsoleCtrlHandler(Some(on_control), 1) };
            let raw_in = (in_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            // SAFETY: sets modes on the process's console handles
            if unsafe { SetConsoleMode(input, raw_in) } == 0
                || unsafe { SetConsoleMode(out, out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) } == 0
            {
                let e = std::io::Error::last_os_error();
                drop(RawMode);
                bail!("the console can't be set: {e}");
            }
            Ok(RawMode)
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = std::io::stdout().flush();
            restore_terminal();
            // SAFETY: removes the handler added in `on`
            unsafe { SetConsoleCtrlHandler(Some(on_control), 0) };
        }
    }
}

/// Whether the arrow-key list can be shown here (an interactive terminal)
pub(crate) fn available() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Pick one of `items` with the arrow keys, starting at `selected`: its index, or an
/// error when cancelled. The list scrolls to fit the terminal; it is erased
/// afterwards, and `title` stays, with the choice after it.
pub(crate) fn pick(title: &str, items: &[String], mut selected: usize) -> Result<usize> {
    if items.is_empty() {
        bail!("nothing to pick from");
    }
    selected = selected.min(items.len() - 1);
    let (rows, width) = sys::terminal_size();
    // The title, the help line and a spare line stay on screen with the list
    let window = rows.saturating_sub(3).clamp(1, items.len());
    let mut top = scrolled(0, selected, window, items.len());
    let lines = window + 1;
    let mut out = std::io::stdout();
    let raw = sys::RawMode::on()?;
    let title = printable(title);
    // Hide the cursor while the list is shown
    write!(
        out,
        "{}\r\n\x1b[?25l{}",
        fit(&title, width),
        render(items, selected, top, window, width)
    )?;
    out.flush()?;
    let mut input = std::io::stdin().lock();
    // Large enough for a whole escape sequence in one read: Rust reads a Windows
    // console at most `len / 3` UTF-16 units at a time (8 bytes would split `ESC [ A`)
    let mut buf = [0u8; 64];
    let picked = loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break None;
        }
        match key(&buf[..n]) {
            Key::Pick => break Some(selected),
            Key::Cancel => break None,
            k => {
                selected = moved(selected, k, items.len());
                top = scrolled(top, selected, window, items.len());
            }
        }
        // Back to the top of the list, and draw it again
        write!(out, "\x1b[{lines}A{}", render(items, selected, top, window, width))?;
        out.flush()?;
    };
    // Erase the list, and say what was picked after the title
    write!(out, "\x1b[{lines}A\x1b[J\x1b[1A\x1b[2K")?;
    match picked {
        Some(i) => write!(out, "{} {}\r\n", fit(&title, width / 2), fit(&printable(&items[i]), width / 2))?,
        None => write!(out, "{}\r\n", fit(&format!("{title} (cancelled)"), width))?,
    }
    out.flush()?;
    drop(raw);
    picked.ok_or_else(|| anyhow::anyhow!("cancelled"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_and_keys_are_read() {
        assert_eq!(key(b"\x1b[A"), Key::Up);
        assert_eq!(key(b"\x1bOB"), Key::Down);
        assert_eq!(key(b"k"), Key::Up);
        assert_eq!(key(b"j"), Key::Down);
        assert_eq!(key(b"\x1b[H"), Key::Home);
        assert_eq!(key(b"\x1b[4~"), Key::End);
        assert_eq!(key(b"\r"), Key::Pick);
        assert_eq!(key(b"\n"), Key::Pick);
        assert_eq!(key(&[0x03]), Key::Cancel);
        assert_eq!(key(b"x"), Key::Other);
        assert_eq!(key(b"\x1b"), Key::Other);
    }

    #[test]
    fn the_selection_moves_and_wraps_around() {
        assert_eq!(moved(0, Key::Down, 3), 1);
        assert_eq!(moved(2, Key::Down, 3), 0, "past the end: the first");
        assert_eq!(moved(0, Key::Up, 3), 2, "before the first: the last");
        assert_eq!(moved(1, Key::Home, 3), 0);
        assert_eq!(moved(1, Key::End, 3), 2);
        assert_eq!(moved(1, Key::Other, 3), 1);
        assert_eq!(moved(0, Key::Down, 0), 0);
    }

    #[test]
    fn the_selected_line_is_marked() {
        let items = vec!["Office".to_string(), "Guest".to_string()];
        let shown = render(&items, 1, 0, 10, 80);
        let lines: Vec<&str> = shown.split("\r\n").collect();
        assert!(!lines[0].contains('❯') && lines[0].contains("Office"));
        assert!(lines[1].contains('❯') && lines[1].contains("Guest"));
        assert!(lines[2].contains("Enter to pick"));
    }

    #[test]
    fn names_can_t_drive_the_terminal() {
        // A network named with escape sequences: clear screen, set the clipboard
        let evil = "Free\x1b[2J\x1b]52;c;ZXZpbA==\x07Wi-Fi\r\n";
        let shown = render(&[evil.to_string()], 0, 0, 5, 80);
        assert!(!shown.contains("\x1b[2J") && !shown.contains("\x1b]52"));
        assert!(shown.contains("Free?[2J?]52;c;ZXZpbA==?Wi-Fi??"));
    }

    #[test]
    fn a_long_list_scrolls_and_long_lines_are_cut() {
        let items: Vec<String> = (0..50).map(|i| format!("Network {i:02} {}", "x".repeat(200))).collect();
        // Always the same number of lines (the redraw counts on it): the window + help
        let shown = render(&items, 0, 0, 10, 40);
        assert_eq!(shown.matches("\r\n").count(), 11);
        assert!(shown.contains("(↓ more)"));
        assert!(shown.lines().all(|l| l.chars().count() < 80), "cut to the width");
        // The window follows the selection, both ways
        assert_eq!(scrolled(0, 9, 10, 50), 0);
        assert_eq!(scrolled(0, 10, 10, 50), 1);
        assert_eq!(scrolled(30, 5, 10, 50), 5);
        assert_eq!(scrolled(0, 49, 10, 50), 40);
        let shown = render(&items, 25, 20, 10, 40);
        assert!(shown.contains("(↑↓ more)") && shown.contains("Network 25"));
        assert!(!shown.contains("Network 19") && !shown.contains("Network 30"));
        // Even on a narrow terminal, the help line is cut so it doesn't wrap
        let narrow = render(&items, 0, 0, 5, 30);
        let help = narrow.lines().last().unwrap();
        // Strip ANSI escapes before measuring visible characters
        let visible: String = help
            .replace("\x1b[2K", "")
            .replace("\x1b[2m", "")
            .replace("\x1b[0m", "");
        assert!(visible.chars().count() <= 30, "{visible:?}");
    }
}
