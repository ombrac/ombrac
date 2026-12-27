use std::ffi::c_char;
use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use arc_swap::{ArcSwap, ArcSwapOption};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::fmt::writer::{MakeWriter, OptionalWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry, reload};

use crate::config::LoggingConfig;

/// A type alias for the C-style callback function pointer.
/// Changed to pass (buf, len) instead of a null-terminated string for better performance.
pub type LogCallback = extern "C" fn(buf: *const c_char, len: usize);

// A global, thread-safe, and lock-free handle to the registered log callback.
static LOG_CALLBACK: OnceLock<ArcSwap<Option<LogCallback>>> = OnceLock::new();

// A global guard for the tracing appender to prevent memory leaks.
// The guard must be kept alive for the lifetime of the logging system.
static LOG_GUARD: Mutex<Option<WorkerGuard>> = Mutex::new(None);

// The thread that passes messages to the callback. Each start has its own.
static LOG_THREAD: ArcSwapOption<NonBlocking> = ArcSwapOption::const_empty();

// Changes the log level of the subscriber, once that is installed.
static LOG_FILTER: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

/// Returns a reference to the global `ArcSwap<Option<LogCallback>>`.
/// Initializes it on first access.
fn get_log_callback_handle() -> &'static ArcSwap<Option<LogCallback>> {
    LOG_CALLBACK.get_or_init(|| ArcSwap::from(Arc::new(None)))
}

/// A custom writer that forwards formatted log messages to the FFI callback.
struct FfiWriter;

impl Write for FfiWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let callback_handle = get_log_callback_handle();
        let callback_arc = callback_handle.load();
        if let Some(callback) = **callback_arc {
            // Trim trailing newline, as the callback consumer might add its own.
            let message_bytes = if buf.last() == Some(&b'\n') {
                &buf[..buf.len() - 1]
            } else {
                buf
            };

            // Directly pass the buffer pointer and length to avoid CString allocation.
            // The callback must not modify the buffer and should copy it if needed.
            // Safety: The buffer is valid for the duration of the callback call.
            callback(message_bytes.as_ptr() as *const c_char, message_bytes.len());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Hands log messages to the thread that calls the callback, while there is one.
struct LogWriter;

impl MakeWriter<'_> for LogWriter {
    type Writer = OptionalWriter<NonBlocking>;

    fn make_writer(&self) -> Self::Writer {
        match LOG_THREAD.load().as_deref() {
            Some(thread) => OptionalWriter::some(thread.clone()),
            None => OptionalWriter::none(),
        }
    }
}

/// Initializes logging for FFI consumers.
///
/// This setup directs logs to the registered FFI callback until
/// `shutdown_logging` is called. It can be called again, for every start of the
/// service, and then applies the new log level.
pub fn init_for_ffi(config: &LoggingConfig) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(config.log_level.as_deref().unwrap_or("info")));

    let (writer, guard) = tracing_appender::non_blocking(FfiWriter);
    LOG_THREAD.store(Some(Arc::new(writer)));
    // Ends the thread of an earlier call, after its last messages.
    drop(lock_guard().replace(guard));

    // A process has one subscriber for its whole life.
    let mut filter = Some(filter);
    let handle = LOG_FILTER.get_or_init(|| {
        let (filter, handle) = reload::Layer::new(filter.take().unwrap_or_default());
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(LogWriter)
            .with_ansi(false) // ANSI codes are not expected by FFI consumers.
            .with_target(true)
            .with_thread_ids(true)
            .with_level(true);

        // Fails if the application has a subscriber already, which then gets
        // the messages.
        let _ = Registry::default().with(filter).with(layer).try_init();
        handle
    });
    if let Some(filter) = filter {
        let _ = handle.reload(filter);
    }
}

/// Shuts down the logging system and releases the guard.
///
/// This function should be called during service shutdown to ensure all logs
/// are flushed and resources are properly released.
pub fn shutdown_logging() {
    LOG_THREAD.store(None);
    // Dropping the guard will flush the buffer and stop the background thread.
    drop(lock_guard().take());
}

fn lock_guard() -> MutexGuard<'static, Option<WorkerGuard>> {
    LOG_GUARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sets or clears the global log callback for FFI.
///
/// It applies to all later messages.
pub fn set_log_callback(callback: Option<LogCallback>) {
    let callback_handle = get_log_callback_handle();
    callback_handle.store(Arc::new(callback));
}

#[cfg(test)]
mod tests {
    use super::*;

    static RECEIVED: Mutex<String> = Mutex::new(String::new());

    extern "C" fn receive(buf: *const c_char, len: usize) {
        let message = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
        let message = std::str::from_utf8(message).unwrap();
        RECEIVED.lock().unwrap().push_str(message);
    }

    /// An application starts and stops the service many times in one process.
    #[test]
    fn logging_can_be_started_again() {
        let config = |level: &str| LoggingConfig {
            log_level: Some(level.to_string()),
        };
        set_log_callback(Some(receive));

        init_for_ffi(&config("info"));
        tracing::info!("first");
        tracing::debug!("too much detail");
        shutdown_logging();
        tracing::info!("in between");
        init_for_ffi(&config("debug"));
        tracing::debug!("second");
        shutdown_logging();

        let received = RECEIVED.lock().unwrap();
        assert!(received.contains("first") && received.contains("second"));
        assert!(!received.contains("detail") && !received.contains("between"));
    }
}
