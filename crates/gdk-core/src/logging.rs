//! One tracing setup for every binary.
//!
//! Filter with `MACBOX_LOG` (falls back to `RUST_LOG`), e.g.
//! `MACBOX_LOG=gdk_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

#[cfg(windows)]
mod raw_stderr {
    use std::ffi::c_void;
    use std::io;

    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const u8,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    /// Writes directly to `STD_ERROR_HANDLE` via `WriteFile`, avoiding
    /// `std::io::StderrLock`'s `ReentrantLock<RefCell<_>>` which panics with
    /// `BorrowMutError` if a vectored exception handler logs re-entrantly on
    /// the same thread.
    pub(super) struct RawStderr;

    impl io::Write for RawStderr {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            // SAFETY: STD_ERROR_HANDLE queries the process's standard error handle.
            let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
            if handle.is_null() || handle as isize == -1 {
                return Ok(buf.len());
            }
            let len = buf.len().min(u32::MAX as usize) as u32;
            let mut written = 0u32;
            // SAFETY: `buf` is valid for `len` bytes and `written` is a valid out pointer.
            let ok = unsafe {
                WriteFile(handle, buf.as_ptr(), len, &mut written, std::ptr::null_mut())
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn writer() -> RawStderr {
        RawStderr
    }
}

pub fn init(default_level: &str) {
    let filter = std::env::var("MACBOX_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(default_level));
    #[cfg(windows)]
    let layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_writer(raw_stderr::writer);
    #[cfg(not(windows))]
    let layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_writer(std::io::stderr);
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(layer)
        .try_init();
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::Write;

    use super::raw_stderr;

    /// Writing through `RawStderr` must succeed even while `std::io::stderr().lock()`
    /// is already held on the same thread, and across concurrent threads without
    /// hitting `StderrLock`'s internal `RefCell`.
    #[test]
    fn raw_stderr_allows_reentrant_and_concurrent_writes() {
        let _lock = std::io::stderr().lock();
        raw_stderr::writer().write_all(b"").unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..32 {
                        raw_stderr::writer().write_all(b"").unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
}
