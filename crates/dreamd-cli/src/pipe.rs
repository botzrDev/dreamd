//! Quiet broken pipes on the CLI's stdout and stderr (DMD-96, T131-15).
//!
//! `dreamd status | head -1` closes the read end of the pipe after one line.
//! Rust ignores `SIGPIPE`, so the next write to stdout fails with `EPIPE`.
//! Before this module the error rose to the command, which printed
//! `dreamd: error — Broken pipe` and exited 1. With stderr on the same pipe
//! (`2>&1 | head -1`) the `eprintln!` of that message panicked, exit 101.
//!
//! [`stdout`] and [`stderr`] wrap the standard handles. The first `EPIPE` on a
//! handle marks it closed, and every write to it from then on is dropped as if
//! it succeeded. The command runs to its end and keeps its own exit code: a
//! closed reader is not an error of the command's. [`install_panic_hook`]
//! covers the `println!` and `eprintln!` calls that do not go through a
//! wrapper: their panic on a closed pipe becomes a silent exit 0.

use std::io::{self, Stderr, StderrLock, Stdout, StdoutLock, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);
static STDERR_CLOSED: AtomicBool = AtomicBool::new(false);

/// A writer that drops its output once the reader has gone (`EPIPE`).
pub struct PipeSafe<W> {
    inner: W,
    closed: &'static AtomicBool,
}

impl<W> PipeSafe<W> {
    /// Wrap `inner`, recording a broken pipe in `closed`.
    fn new(inner: W, closed: &'static AtomicBool) -> Self {
        Self { inner, closed }
    }

    /// True once a write to this handle hit `EPIPE`.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl<W: Write> Write for PipeSafe<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.is_closed() {
            return Ok(buf.len());
        }
        match self.inner.write(buf) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.closed.store(true, Ordering::Relaxed);
                Ok(buf.len())
            }
            other => other,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        match self.inner.flush() {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.closed.store(true, Ordering::Relaxed);
                Ok(())
            }
            other => other,
        }
    }
}

/// The process's stdout, quiet on a broken pipe.
pub fn stdout() -> PipeSafe<Stdout> {
    PipeSafe::new(io::stdout(), &STDOUT_CLOSED)
}

/// The process's stderr, quiet on a broken pipe.
pub fn stderr() -> PipeSafe<Stderr> {
    PipeSafe::new(io::stderr(), &STDERR_CLOSED)
}

impl PipeSafe<Stdout> {
    /// Lock stdout, keeping the broken-pipe handling.
    pub fn lock(&self) -> PipeSafe<StdoutLock<'static>> {
        PipeSafe::new(self.inner.lock(), self.closed)
    }
}

impl PipeSafe<Stderr> {
    /// Lock stderr, keeping the broken-pipe handling.
    pub fn lock(&self) -> PipeSafe<StderrLock<'static>> {
        PipeSafe::new(self.inner.lock(), self.closed)
    }
}

/// True when a panic message is the standard library's report of a print
/// macro that failed on a broken pipe.
fn is_print_on_closed_pipe(message: &str) -> bool {
    (message.starts_with("failed printing to stdout")
        || message.starts_with("failed printing to stderr"))
        && message.contains("Broken pipe")
}

/// Turn a `println!` or `eprintln!` panic on a closed pipe into a silent
/// exit 0. Every other panic goes to the hook that was installed before.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        if is_print_on_closed_pipe(message) {
            std::process::exit(0);
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer whose reader has gone.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    /// A writer that fails with some other error.
    struct Full;

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::StorageFull))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_broken_pipe_is_dropped_and_remembered() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let mut w = PipeSafe::new(Closed, &FLAG);
        writeln!(w, "first").unwrap();
        assert!(w.is_closed());
        writeln!(w, "second").unwrap();
        w.flush().unwrap();
    }

    #[test]
    fn other_write_errors_still_rise() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let mut w = PipeSafe::new(Full, &FLAG);
        let e = writeln!(w, "line").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(!w.is_closed());
    }

    #[test]
    fn only_print_failures_on_a_closed_pipe_are_recognised() {
        assert!(is_print_on_closed_pipe(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(is_print_on_closed_pipe(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(!is_print_on_closed_pipe(
            "failed printing to stdout: No space left on device"
        ));
        assert!(!is_print_on_closed_pipe("index poisoned: Broken pipe"));
    }
}
