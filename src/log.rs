//! Logging: a friendly progress channel plus leveled diagnostics, built on
//! `tracing`, formatted in Android logcat's `threadtime` style.
//!
//! Two kinds of event share one pipeline:
//! - **Progress** — the `say!` / `say_err!` lines (🔄 Connecting…, ✅ Done), on the
//!   dedicated [`PROGRESS_TARGET`] target, tagged `emdx` unless `--quiet`.
//! - **Diagnostics** — `tracing::{error,warn,info,debug,trace}!` from anywhere, shown
//!   at a verbosity set by `-v` / `--quiet` or the `EMDX_LOG` environment variable.
//!
//! Both go to stderr (so a command's real output on stdout stays clean). With
//! `--log-file <path>` (or `EMDX_LOG_FILE`) everything is also appended to that file
//! at `debug` (or `trace` with `-vv`), for a user to attach to a bug report. Call
//! [`init`] once at start-up.
//!
//! Every line uses logcat's `threadtime` layout (`MM-DD HH:MM:SS.mmm  PID   TID L tag:
//! message`), with the level letter coloured the way `adb logcat -v color` colours it
//! on a terminal (V dim, D cyan, I green, W yellow, E red):
//!
//! ```text
//! 11-23 12:25:19.938  1234     1 I emdx: 🔄 Connecting to "em32dx-743d"…
//! 11-23 12:25:20.033  1234     1 V mdc: MDC → command=11 frame=AA 11 00 00 11
//! 11-23 12:25:20.037  1234     1 D mdc: MDC command failed command=11 error=NAK …
//! ```

use std::{
    cell::Cell,
    fs::OpenOptions,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tracing_subscriber::{
    filter::{EnvFilter, LevelFilter},
    fmt::{self, format::Writer, FmtContext, FormatEvent, FormatFields},
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
    Layer,
};

/// Events the user sees as progress rather than diagnostics (the `say!` macros).
pub const PROGRESS_TARGET: &str = "emdx::progress";

/// `say!` — a friendly progress line (🔄/✅/…), shown on the console and, when a log
/// file is set, recorded there too. A no-op until [`init`] runs.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {
        ::tracing::info!(target: $crate::log::PROGRESS_TARGET, "{}", format_args!($($arg)*))
    };
}

/// `say_err!` — a progress line for something that went wrong but isn't fatal (⚠️ …).
#[macro_export]
macro_rules! say_err {
    ($($arg:tt)*) => {
        ::tracing::warn!(target: $crate::log::PROGRESS_TARGET, "{}", format_args!($($arg)*))
    };
}

/// How to set up logging (from the CLI flags).
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// `-v` count: 0 = warnings, 1 = info, 2 = debug, 3+ = trace (diagnostics).
    pub verbose: u8,
    /// `--quiet`: hide progress lines and all but error diagnostics.
    pub quiet: bool,
    /// `--log-file`: also append everything to this file at debug/trace.
    pub file: Option<PathBuf>,
    /// Also print the `beginning of emdx log` line on the console (for the
    /// long-running `emdx serve`; the log file always gets it).
    pub console_banner: bool,
    /// Write to the console from a thread of its own, so a console that stops taking
    /// output can't block the caller (for `emdx serve`; see [`flush_console`]).
    pub console_thread: bool,
}

/// logcat opens a fresh buffer with a `--------- beginning of main ---------` line. We
/// do the same, which also separates one run from the next in a log file opened in
/// append mode.
fn banner() -> String {
    format!(
        "--------- beginning of emdx log {} (pid {}) ---------",
        chrono::Local::now().format("%m-%d %H:%M:%S%.3f"),
        std::process::id(),
    )
}

/// logcat's one-letter level, with the colour `adb logcat -v color` gives it.
fn logcat_level(level: &tracing::Level) -> (char, &'static str) {
    match LevelFilter::from(*level) {
        LevelFilter::TRACE => ('V', "\x1b[90m"),
        LevelFilter::DEBUG => ('D', "\x1b[36m"),
        LevelFilter::INFO => ('I', "\x1b[32m"),
        LevelFilter::WARN => ('W', "\x1b[33m"),
        _ => ('E', "\x1b[31m"),
    }
}

/// logcat's tag: our own crate prefix is noise to the user, so it goes; progress lines
/// are tagged `emdx`, and everything else keeps its target.
fn tag_of(target: &str) -> &str {
    if target == PROGRESS_TARGET {
        return "emdx";
    }
    ["emdx_controller::", "emdx::"]
        .into_iter()
        .filter_map(|prefix| target.strip_prefix(prefix))
        .find(|tag| !tag.is_empty())
        .unwrap_or(target)
}

/// Stand-in for logcat's TID column: a small number per thread, counted from 1 in the
/// order the threads first log something (`std` has no OS thread id).
fn thread_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    thread_local! { static TID: Cell<u32> = const { Cell::new(0) } }
    TID.with(|tid| {
        let id = tid.get();
        if id != 0 {
            return id;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        tid.set(id);
        id
    })
}

/// Diagnostic level the console shows, from the `-v` count (or `--quiet`).
fn console_level(opts: &Options) -> LevelFilter {
    if opts.quiet {
        return LevelFilter::ERROR;
    }
    match opts.verbose {
        0 => LevelFilter::WARN,
        1 => LevelFilter::INFO,
        2 => LevelFilter::DEBUG,
        _ => LevelFilter::TRACE,
    }
}

/// Base filter directives: `EMDX_LOG` if set, otherwise everything at `warn` with
/// the emdx crates raised to `level` (so third-party crates stay quiet).
fn base_directives(level: LevelFilter) -> String {
    match std::env::var("EMDX_LOG") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => format!("warn,emdx={level},emdx_controller={level}"),
    }
}

/// Set up logging for the process. Call once, before any `say!`.
pub fn init(opts: Options) -> Result<()> {
    // Console: progress always visible (unless --quiet), diagnostics at the chosen
    // level.
    let progress = if opts.quiet { "off" } else { "info" };
    let console_filter = EnvFilter::new(format!(
        "{},{PROGRESS_TARGET}={progress}",
        base_directives(console_level(&opts))
    ));
    // The animation of waits, on an interactive terminal only (never in the
    // long-running server, where requests overlap)
    SPINNER_ON.store(
        !opts.quiet && !opts.console_banner && io::stderr().is_terminal(),
        Ordering::Relaxed,
    );
    let console = fmt::layer()
        .event_format(EmdxFormat)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(|| ConsoleWriter)
        .with_filter(console_filter);

    let file = match &opts.file {
        Some(path) => Some(file_layer(path, &opts)?),
        None => None,
    };

    tracing_subscriber::registry()
        .with(console)
        .with(file)
        .try_init()
        .map_err(|e| anyhow::anyhow!("logging is already set up: {e}"))?;
    if opts.console_banner && !opts.quiet {
        eprintln!("{}", banner());
    }
    if opts.console_thread {
        CONSOLE.get_or_init(|| BackgroundWriter::new(io::stderr(), CONSOLE_QUEUE));
    }
    Ok(())
}

// ─── Console thread ──────────────────────────────────────────────────────────

/// Lines kept for a console that takes no output, before the next ones are dropped
const CONSOLE_QUEUE: usize = 4096;
/// The console's thread, when [`Options::console_thread`] asked for one
static CONSOLE: OnceLock<BackgroundWriter> = OnceLock::new();

enum ToWrite {
    Line(Vec<u8>),
    /// Answered once everything queued before it is written
    Flush(SyncSender<()>),
}

/// Writes lines from its own thread. A terminal can stop taking output for as long as
/// the user likes (text being selected in the Windows console, Ctrl+S on Linux), and
/// the write blocks meanwhile: on the server's threads, that froze every request.
struct BackgroundWriter {
    queue: SyncSender<ToWrite>,
    dropped: AtomicUsize,
}

impl BackgroundWriter {
    fn new(out: impl Write + Send + 'static, capacity: usize) -> Self {
        let (queue, lines) = sync_channel(capacity);
        std::thread::spawn(move || Self::run(out, lines));
        BackgroundWriter { queue, dropped: AtomicUsize::new(0) }
    }

    fn run(mut out: impl Write, lines: Receiver<ToWrite>) {
        for next in lines {
            match next {
                ToWrite::Line(line) => {
                    let _ = out.write_all(&line);
                }
                ToWrite::Flush(done) => {
                    let _ = out.flush();
                    let _ = done.try_send(());
                }
            }
        }
    }

    /// Queue a line, never waiting: with the queue full it is dropped, and the next
    /// line that fits says how many were
    fn line(&self, line: &[u8]) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        let mut text = Vec::with_capacity(line.len());
        if dropped > 0 {
            text.extend_from_slice(
                format!("--------- {dropped} log lines not shown (the console was paused) ---------\n")
                    .as_bytes(),
            );
        }
        text.extend_from_slice(line);
        if self.queue.try_send(ToWrite::Line(text)).is_err() {
            self.dropped.fetch_add(dropped + 1, Ordering::Relaxed);
        }
    }

    /// Wait for the lines queued so far to be written, at most `patience`
    fn flush(&self, patience: Duration) {
        let deadline = Instant::now() + patience;
        let (done, written) = sync_channel(1);
        while self.queue.try_send(ToWrite::Flush(done.clone())).is_err() {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = written.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

/// Before the process ends: let the console thread, if there is one, write what it
/// still has (for a moment only, as the console may be taking no output)
pub fn flush_console() {
    if let Some(console) = CONSOLE.get() {
        console.flush(Duration::from_millis(500));
    }
}

// ─── Waiting animation ───────────────────────────────────────────────────────

/// Whether [`wait_spinner`] animates (set by [`init`])
static SPINNER_ON: AtomicBool = AtomicBool::new(false);
/// The wait being shown, if any
static SPINNER: Mutex<Option<Spinning>> = Mutex::new(None);
/// Whether a spinner frame is on screen now (it must be erased before other output)
static SPINNER_DRAWN: AtomicBool = AtomicBool::new(false);
static SPINNER_IDS: AtomicU32 = AtomicU32::new(1);

struct Spinning {
    id: u32,
    since: std::time::Instant,
    expected: Option<std::time::Duration>,
}

/// Shows that a wait is normal: an animated line under the last progress line, a
/// progress bar (`████░░░░ 3/8 s`) when `expected` is known, else a spinner (`⠹ 3 s`), until the returned guard is dropped.
/// Progress and log lines printed meanwhile appear above it. Only on an
/// interactive terminal, without `--quiet`, and not in `emdx serve`.
#[must_use = "the animation stops when the guard is dropped"]
pub fn wait_spinner(expected: Option<std::time::Duration>) -> SpinnerGuard {
    if !SPINNER_ON.load(Ordering::Relaxed) {
        return SpinnerGuard(0);
    }
    let id = SPINNER_IDS.fetch_add(1, Ordering::Relaxed);
    *SPINNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Spinning {
        id,
        since: std::time::Instant::now(),
        expected,
    });
    static TICKER: std::sync::Once = std::sync::Once::new();
    TICKER.call_once(|| {
        std::thread::spawn(|| {
            const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let mut frame = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let spinning = SPINNER.lock().unwrap_or_else(|e| e.into_inner());
                let Some(s) = spinning.as_ref() else { continue };
                let line = wait_line(s.since.elapsed(), s.expected, FRAMES[frame]);
                frame = (frame + 1) % FRAMES.len();
                let mut err = io::stderr().lock();
                let _ = write!(err, "\r\x1b[2K\x1b[2m{line}\x1b[0m");
                let _ = err.flush();
                SPINNER_DRAWN.store(true, Ordering::Relaxed);
            }
        });
    });
    SpinnerGuard(id)
}

/// The animated line: a progress bar when the wait has a known length, a spinner
/// otherwise. Past the expected length (it is often a limit), the bar stays full.
fn wait_line(
    elapsed: std::time::Duration,
    expected: Option<std::time::Duration>,
    frame: char,
) -> String {
    const WIDTH: usize = 24;
    let secs = elapsed.as_secs();
    match expected.filter(|e| !e.is_zero()) {
        Some(e) => {
            let done = (elapsed.as_secs_f64() / e.as_secs_f64()).min(1.0);
            let filled = (done * WIDTH as f64).round() as usize;
            format!(
                "   {}{} {secs}/{} s",
                "█".repeat(filled),
                "░".repeat(WIDTH - filled),
                e.as_secs()
            )
        }
        None => format!("   {frame} {secs} s"),
    }
}

/// Stops its [`wait_spinner`] animation and erases it when dropped
pub struct SpinnerGuard(u32);

impl Drop for SpinnerGuard {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        let mut spinning = SPINNER.lock().unwrap_or_else(|e| e.into_inner());
        if spinning.as_ref().is_some_and(|s| s.id == self.0) {
            *spinning = None;
            erase_spinner();
        }
    }
}

/// Erase the spinner's line, if one is drawn, so other output starts on a clean line
pub fn erase_spinner() {
    if SPINNER_DRAWN.swap(false, Ordering::Relaxed) {
        let mut err = io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
    }
}

/// stderr, with the spinner erased before each line (it is redrawn below it)
struct ConsoleWriter;

impl Write for ConsoleWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(console) = CONSOLE.get() {
            console.line(buf);
            return Ok(buf.len());
        }
        // Under the lock: the ticker can't draw in the middle of this line
        let _spinning = SPINNER.lock().unwrap_or_else(|e| e.into_inner());
        erase_spinner();
        io::stderr().lock().write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if let Some(console) = CONSOLE.get() {
            console.line(buf);
            return Ok(());
        }
        let _spinning = SPINNER.lock().unwrap_or_else(|e| e.into_inner());
        erase_spinner();
        io::stderr().lock().write_all(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if CONSOLE.get().is_some() {
            return Ok(());
        }
        io::stderr().flush()
    }
}

/// The file layer: append, no colour, everything (progress + diagnostics) at debug
/// (trace with `-vv`), or whatever `EMDX_LOG` says.
fn file_layer<S>(path: &PathBuf, opts: &Options) -> Result<Box<dyn Layer<S> + Send + Sync>>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating the log directory {}", dir.display()))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    // Readable by you only, like the settings: at -vv it holds every MDC exchange
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options
        .open(path)
        .with_context(|| format!("opening the log file {}", path.display()))?;
    let level = if opts.verbose >= 2 {
        LevelFilter::TRACE
    } else {
        LevelFilter::DEBUG
    };
    writeln!(f, "{}", banner())
        .with_context(|| format!("writing to the log file {}", path.display()))?;
    // Keep progress in the file whatever the base level says.
    let filter = EnvFilter::new(format!(
        "{},{PROGRESS_TARGET}=trace",
        base_directives(level)
    ));
    Ok(fmt::layer()
        .event_format(EmdxFormat)
        .with_ansi(false)
        .with_writer(FileWriter(Mutex::new(f).into()))
        .with_filter(filter)
        .boxed())
}

/// Android logcat `threadtime` formatter for both progress and diagnostic events.
struct EmdxFormat;

impl<S, N> FormatEvent<S, N> for EmdxFormat
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        // `MM-DD HH:MM:SS.mmm  PID   TID L tag: message`
        let (letter, colour) = logcat_level(meta.level());
        let (paint, reset) = ansi(&writer, colour);
        write!(
            writer,
            "{} {:>5} {:>5} {}{}{} {}: ",
            chrono::Local::now().format("%m-%d %H:%M:%S%.3f"),
            std::process::id(),
            thread_id(),
            paint,
            letter,
            reset,
            tag_of(meta.target()),
        )?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Colour only where the writer accepts ANSI escapes (never in a log file).
fn ansi(writer: &Writer<'_>, colour: &'static str) -> (&'static str, &'static str) {
    if writer.has_ansi_escapes() {
        (colour, "\x1b[0m")
    } else {
        ("", "")
    }
}

/// A `MakeWriter` over a shared file handle (so all writes serialise).
struct FileWriter(std::sync::Arc<Mutex<std::fs::File>>);

impl<'a> fmt::MakeWriter<'a> for FileWriter {
    type Writer = FileHandle;
    fn make_writer(&'a self) -> Self::Writer {
        FileHandle(self.0.clone())
    }
}

struct FileHandle(std::sync::Arc<Mutex<std::fs::File>>);

impl Write for FileHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().map_or(Ok(buf.len()), |mut f| f.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().map_or(Ok(()), |mut f| f.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A console that takes no output while the test holds `paused`
    #[derive(Clone, Default)]
    struct Console {
        paused: std::sync::Arc<Mutex<()>>,
        shown: std::sync::Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Console {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _paused = self.paused.lock().unwrap();
            self.shown.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_paused_console_does_not_block_logging() {
        let console = Console::default();
        let writer = BackgroundWriter::new(console.clone(), 4);
        let paused = console.paused.lock().unwrap();
        // Returns although nothing can be written (this test would hang otherwise)
        for i in 0..20 {
            writer.line(format!("line {i}\n").as_bytes());
        }
        writer.flush(Duration::from_millis(20));
        assert!(console.shown.lock().unwrap().is_empty());

        drop(paused);
        writer.flush(Duration::from_secs(10));
        writer.line(b"after\n");
        writer.flush(Duration::from_secs(10));
        let shown = String::from_utf8(console.shown.lock().unwrap().clone()).unwrap();
        assert!(shown.starts_with("line 0\nline 1\n"), "{shown}");
        assert!(shown.contains("log lines not shown"), "{shown}");
        assert!(shown.ends_with("---------\nafter\n"), "{shown}");
    }

    #[test]
    fn formats_events_in_logcat_style() {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<Mutex<Vec<u8>>>);

        impl<'a> fmt::MakeWriter<'a> for Buf {
            type Writer = BufWriter;
            fn make_writer(&'a self) -> Self::Writer {
                BufWriter(self.0.clone())
            }
        }

        struct BufWriter(std::sync::Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let buf = Buf::default();
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .event_format(EmdxFormat)
                .with_ansi(false)
                .with_writer(buf.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: PROGRESS_TARGET, "Connecting...");
            tracing::debug!(target: "emdx_controller::mdc", command = 11, "failed");
        });

        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);

        let pid = format!("{:>5}", std::process::id());
        let tid = format!("{:>5}", thread_id());
        assert!(lines[0].ends_with(&format!(" {pid} {tid} I emdx: Connecting...")));
        assert!(lines[1].ends_with(&format!(" {pid} {tid} D mdc: failed command=11")));
    }

    #[test]
    fn a_known_wait_is_a_bar_an_open_one_a_spinner() {
        use std::time::Duration;
        let bar = wait_line(Duration::from_secs(2), Some(Duration::from_secs(8)), '⠋');
        assert_eq!(bar, format!("   {}{} 2/8 s", "█".repeat(6), "░".repeat(18)));
        // Past its length (a limit, often): full, still counting
        let over = wait_line(Duration::from_secs(10), Some(Duration::from_secs(8)), '⠋');
        assert_eq!(over, format!("   {} 10/8 s", "█".repeat(24)));
        assert_eq!(wait_line(Duration::from_secs(3), None, '⠹'), "   ⠹ 3 s");
    }

    #[test]
    fn tags_are_logcat_short() {
        assert_eq!(tag_of(PROGRESS_TARGET), "emdx");
        assert_eq!(tag_of("emdx_controller::cms"), "cms");
        assert_eq!(tag_of("emdx_controller::ble::bluez"), "ble::bluez");
        assert_eq!(tag_of("emdx"), "emdx");
        assert_eq!(tag_of("rustls::stream"), "rustls::stream");
    }

    #[test]
    fn levels_are_logcat_letters() {
        for (level, letter) in [
            (tracing::Level::TRACE, 'V'),
            (tracing::Level::DEBUG, 'D'),
            (tracing::Level::INFO, 'I'),
            (tracing::Level::WARN, 'W'),
            (tracing::Level::ERROR, 'E'),
        ] {
            assert_eq!(logcat_level(&level).0, letter);
        }
    }

    #[test]
    fn every_thread_gets_its_own_id() {
        let main = thread_id();
        let other = std::thread::spawn(thread_id).join().unwrap();
        assert_eq!(thread_id(), main);
        assert_ne!(main, other);
    }
}
