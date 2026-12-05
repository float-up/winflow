//! Small shared helpers.

use objc2::msg_send;
use objc2::rc::Retained;
use objc2::ClassType;
use objc2_foundation::NSString;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicUsize, Ordering};

const LOG_LIMIT: u64 = 1024 * 1024;
const LOG_QUEUE_LIMIT: usize = 128;
static LOG_QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LOG_DROPPED: AtomicUsize = AtomicUsize::new(0);
static LOG_FILE: OnceLock<Mutex<LogSink>> = OnceLock::new();

struct LogSink {
    file: std::fs::File,
    path: std::path::PathBuf,
    bytes: u64,
}

impl LogSink {
    fn open(path: std::path::PathBuf) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        let bytes = file.metadata()?.len();
        Ok(Self { file, path, bytes })
    }

    fn write(&mut self, line: &str) -> std::io::Result<()> {
        if self.bytes >= LOG_LIMIT {
            // Keep one previous file, bounding total disk usage to about 2MB.
            std::fs::rename(&self.path, self.path.with_extension("log.previous"))?;
            *self = Self::open(self.path.clone())?;
        }
        writeln!(self.file, "{line}")?;
        self.bytes += line.len() as u64 + 1;
        Ok(())
    }
}

/// Initialize on the main thread. Event callbacks only enqueue; the existing
/// tick thread writes diagnostic records, so no file I/O can delay HID input.
pub fn init_log_file() {
    let path = std::env::var_os("WINFLOW_LOG_FILE").map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Library/Logs/winflow.log")
        });
    match LogSink::open(path) {
        Ok(sink) => { let _ = LOG_FILE.set(Mutex::new(sink)); }
        Err(e) => eprintln!("[winflow] cannot open diagnostic log: {e}"),
    }
}

pub fn log(msg: &str) {
    let Ok(mut queue) = LOG_QUEUE.try_lock() else {
        LOG_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if queue.len() >= LOG_QUEUE_LIMIT {
        LOG_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    queue.push(format!("{}.{:03} pid={} {msg}", at.as_secs(), at.subsec_millis(), std::process::id()));
}

pub fn flush_logs() {
    let Some(sink) = LOG_FILE.get() else { return };
    let Ok(mut sink) = sink.try_lock() else { return };
    let records = {
        let Ok(mut queue) = LOG_QUEUE.try_lock() else { return };
        std::mem::take(&mut *queue)
    };
    for line in records { let _ = sink.write(&line); }
    let dropped = LOG_DROPPED.swap(0, Ordering::Relaxed);
    if dropped != 0 { let _ = sink.write(&format!("diagnostic queue dropped {dropped} records")); }
}

pub fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{}…", head)
    }
}

/// Build an NSString from a Rust &str.
pub fn ns_string(s: &str) -> Retained<NSString> {
    let c = std::ffi::CString::new(s).unwrap_or_default();
    unsafe { msg_send![NSString::class(), stringWithUTF8String: c.as_ptr()] }
}

/// Convert an NSString to a Rust String (via the UTF-8 C string).
pub fn ns_string_to_rust(s: &NSString) -> String {
    unsafe {
        let ptr: *const std::ffi::c_char = msg_send![s, UTF8String];
        if ptr.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

#[cfg(test)]
mod log_tests {
    use super::*;

    #[test]
    fn log_rotates_and_keeps_previous_diagnostics() {
        let path = std::env::temp_dir().join(format!("winflow-log-test-{}.log", std::process::id()));
        let mut sink = LogSink::open(path.clone()).unwrap();
        sink.file.set_len(0).unwrap();
        sink.bytes = 0;
        sink.write("event tap recovery: timeout").unwrap();
        sink.file.set_len(LOG_LIMIT).unwrap();
        sink.bytes = LOG_LIMIT;
        sink.write("event tap enabled").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "event tap enabled\n");
        let previous = path.with_extension("log.previous");
        assert!(std::fs::read(&previous).unwrap().starts_with(b"event tap recovery: timeout"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(previous).unwrap();
    }
}
