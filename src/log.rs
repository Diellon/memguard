//! Append-only log in %LOCALAPPDATA%\MemGuard\memguard.log; rotated once at startup.

use memguard::lock;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use windows::Win32::System::SystemInformation::GetLocalTime;

static FILE: Mutex<Option<File>> = Mutex::new(None);
const ROTATE_AT_BYTES: u64 = 1 << 20;

/// %LOCALAPPDATA%\MemGuard (logs) or %APPDATA%\MemGuard (settings).
pub fn data_dir(var: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("MemGuard")
}

pub fn path() -> PathBuf {
    data_dir("LOCALAPPDATA").join("memguard.log")
}

pub fn init() {
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if p.metadata().is_ok_and(|m| m.len() > ROTATE_AT_BYTES) {
        let _ = std::fs::rename(&p, p.with_extension("log.1"));
    }
    *lock(&FILE) = OpenOptions::new().create(true).append(true).open(p).ok();
}

/// Local wall-clock time, "YYYY-MM-DD HH:MM:SS".
pub fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

fn write(level: &str, msg: &str) {
    if let Some(f) = lock(&FILE).as_mut() {
        let _ = write!(f, "{} {level} {msg}\r\n", timestamp());
    }
}

pub fn info(msg: impl AsRef<str>) {
    write("INFO ", msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    write("WARN ", msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    write("ERROR", msg.as_ref());
}
