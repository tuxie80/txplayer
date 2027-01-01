//! Lightweight thread-safe in-memory Admin / Debug Console ring buffer.
//!
//! Captures timestamped startup, CLI/IPC, audio engine, DSD/DAC negotiation,
//! and error diagnostics so users can inspect or copy a full report via `F12`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_ENTRIES: usize = 600;
const MAX_MESSAGE_BYTES: usize = 2048;

static LOG_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Audio,
    Ipc,
    Warn,
    Error,
}

impl LogLevel {
    pub fn tag(self) -> &'static str {
        match self {
            LogLevel::Info => "INFO",
            LogLevel::Audio => "AUDIO",
            LogLevel::Ipc => "IPC",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
}

fn store() -> &'static Mutex<VecDeque<LogEntry>> {
    static LOGS: OnceLock<Mutex<VecDeque<LogEntry>>> = OnceLock::new();
    LOGS.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES)))
}

fn format_hms_ms() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let h = (total_secs / 3600) % 24;
    let m = (total_secs / 60) % 60;
    let s = total_secs % 60;
    let ms = dur.subsec_millis();
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn truncate_utf8(mut msg: String, max_bytes: usize) -> String {
    if msg.len() <= max_bytes {
        return msg;
    }
    const SUFFIX: &str = "…";
    let budget = max_bytes.saturating_sub(SUFFIX.len());
    let mut end = budget.min(msg.len());
    while end > 0 && !msg.is_char_boundary(end) {
        end -= 1;
    }
    msg.truncate(end);
    msg.push_str(SUFFIX);
    msg
}

pub fn push(level: LogLevel, message: impl Into<String>) {
    let entry = LogEntry {
        timestamp: format_hms_ms(),
        level,
        message: truncate_utf8(message.into(), MAX_MESSAGE_BYTES),
    };
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_LOG_ENTRIES {
        guard.pop_front();
    }
    guard.push_back(entry);
    LOG_GENERATION.fetch_add(1, Ordering::Release);
}

pub fn generation() -> u64 {
    LOG_GENERATION.load(Ordering::Acquire)
}

pub fn info(msg: impl Into<String>) {
    push(LogLevel::Info, msg);
}

pub fn audio(msg: impl Into<String>) {
    push(LogLevel::Audio, msg);
}

pub fn ipc(msg: impl Into<String>) {
    push(LogLevel::Ipc, msg);
}

pub fn warn(msg: impl Into<String>) {
    push(LogLevel::Warn, msg);
}

pub fn error(msg: impl Into<String>) {
    push(LogLevel::Error, msg);
}

pub fn snapshot() -> Vec<LogEntry> {
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.iter().cloned().collect()
}

pub fn clear() {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.clear();
    LOG_GENERATION.fetch_add(1, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_message_to_2kib_and_increments_generation() {
        let gen_before = generation();
        let marker = "CAP_TEST_MARKER:";
        let huge = format!("{marker}{}", "♪".repeat(1200)); // > 3600 UTF-8 bytes
        push(LogLevel::Info, huge);
        let gen_after = generation();
        assert!(gen_after > gen_before);

        let entries = snapshot();
        let entry = entries
            .iter()
            .rev()
            .find(|e| e.message.starts_with(marker))
            .expect("pushed log entry should exist");
        assert!(entry.message.len() <= MAX_MESSAGE_BYTES);
        assert!(entry.message.ends_with('…'));
    }
}
