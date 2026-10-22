//! Progress logging to STDERR (stdout stays clean for the machine-facing result).
//!
//! A global verbosity level is set once at startup from the CLI flags; the
//! `step!`/`detail!` macros consult it. A global keeps source-handler signatures
//! unchanged (no logger threaded through every function).

use std::cell::RefCell;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

/// Verbosity level, ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    /// `--quiet`: suppress step lines (errors still surface via the process).
    Quiet = 0,
    /// Default: show `==>` step lines, hide noisy dependency logs.
    Normal = 1,
    /// `--verbose`: step lines plus extra detail and dependency (`log`) output.
    Verbose = 2,
}

impl Verbosity {
    fn from_u8(v: u8) -> Verbosity {
        match v {
            0 => Verbosity::Quiet,
            2 => Verbosity::Verbose,
            _ => Verbosity::Normal,
        }
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(Verbosity::Normal as u8);

/// Set the global verbosity (called once from `main`/`App::new`).
pub fn set_verbosity(v: Verbosity) {
    LEVEL.store(v as u8, Ordering::Relaxed);
}

/// Current global verbosity.
pub fn verbosity() -> Verbosity {
    Verbosity::from_u8(LEVEL.load(Ordering::Relaxed))
}

/// Whether step lines should be shown (Normal or Verbose).
pub fn show_steps() -> bool {
    verbosity() >= Verbosity::Normal
}

/// Whether extra detail should be shown (Verbose only).
pub fn show_detail() -> bool {
    verbosity() >= Verbosity::Verbose
}

thread_local! {
    /// Per-thread capture buffer: while set, `step!`/`detail!` lines append here
    /// instead of printing, so a parallel worker's lines come out as one block.
    static CAPTURE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Emit one progress line: into this thread's capture buffer if one is active,
/// else straight to stderr. Backs the `step!`/`detail!` macros.
pub fn emit(mut line: String) {
    line.push('\n');
    emit_raw(&line);
}

/// Append raw text (newlines included) to this thread's capture buffer if one
/// is active, else write it to stderr.
fn emit_raw(text: &str) {
    let direct = CAPTURE.with(|c| match c.borrow_mut().as_mut() {
        Some(buf) => {
            buf.push_str(text);
            false
        }
        None => true,
    });
    if direct {
        flush_block(text);
    }
}

/// Print one line to stderr now, bypassing any capture (a live notice from a
/// worker whose details are being buffered). Shown at Normal+.
pub fn emit_live(line: &str) {
    if show_steps() {
        flush_block(&format!("{line}\n"));
    }
}

/// `env_logger` target: log records (ubi's and ours under `-v`/`RUST_LOG`) go
/// through the same per-thread capture as `step!`, so a parallel worker's log
/// lines land in its own block instead of interleaving on stderr.
pub struct LogSink;

impl Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        emit_raw(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run `f` with this thread's progress lines captured; returns its result and
/// the captured text (empty when nothing was emitted). Nests: an outer capture
/// is restored afterwards.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, String) {
    let outer = CAPTURE.with(|c| c.borrow_mut().replace(String::new()));
    let r = f();
    let buf = CAPTURE.with(|c| std::mem::replace(&mut *c.borrow_mut(), outer));
    (r, buf.unwrap_or_default())
}

/// Write a captured block to stderr in one locked write, so blocks flushed from
/// different threads never interleave.
pub fn flush_block(block: &str) {
    if block.is_empty() {
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(block.as_bytes());
    let _ = err.flush();
}

/// Print a key step line to stderr, prefixed with `==> ` (shown at Normal+).
#[macro_export]
macro_rules! step {
    ($($arg:tt)*) => {{
        if $crate::progress::show_steps() {
            $crate::progress::emit(format!("==> {}", format!($($arg)*)));
        }
    }};
}

/// Print an extra-detail line to stderr, prefixed with `    ` (shown at Verbose).
#[macro_export]
macro_rules! detail {
    ($($arg:tt)*) => {{
        if $crate::progress::show_detail() {
            $crate::progress::emit(format!("    {}", format!($($arg)*)));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Tests mutate the global level; serialize them.
    static LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn quiet_hides_steps_and_detail() {
        let _g = LOCK.lock().unwrap();
        set_verbosity(Verbosity::Quiet);
        assert!(!show_steps());
        assert!(!show_detail());
        set_verbosity(Verbosity::Normal); // restore
    }

    #[test]
    fn normal_shows_steps_not_detail() {
        let _g = LOCK.lock().unwrap();
        set_verbosity(Verbosity::Normal);
        assert!(show_steps());
        assert!(!show_detail());
    }

    #[test]
    fn verbose_shows_both() {
        let _g = LOCK.lock().unwrap();
        set_verbosity(Verbosity::Verbose);
        assert!(show_steps());
        assert!(show_detail());
        set_verbosity(Verbosity::Normal); // restore
    }

    #[test]
    fn capture_buffers_lines_and_restores_direct_output() {
        let ((), outer) = capture(|| {
            emit("==> a".into());
            let ((), inner) = capture(|| emit("==> b".into()));
            assert_eq!(inner, "==> b\n");
            emit("==> c".into());
        });
        assert_eq!(outer, "==> a\n==> c\n");
        assert!(CAPTURE.with(|c| c.borrow().is_none()));
    }

    #[test]
    fn log_sink_writes_into_the_active_capture() {
        let ((), out) = capture(|| {
            writeln!(LogSink, "[INFO ubi] picked asset").unwrap();
            emit("==> next".into());
        });
        assert_eq!(out, "[INFO ubi] picked asset\n==> next\n");
    }

    #[test]
    fn ordering_is_sane() {
        assert!(Verbosity::Quiet < Verbosity::Normal);
        assert!(Verbosity::Normal < Verbosity::Verbose);
    }
}
