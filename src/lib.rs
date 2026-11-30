//! Platform-independent core: when to act, how a purge is sequenced and reported,
//! settings, and leak detection. No Windows imports, so `cargo test` runs on any host.

pub mod cleaner;
pub mod config;
pub mod leaks;
pub mod policy;

use std::sync::{Mutex, MutexGuard};

/// Lock, ignoring poisoning: a panicked worker must not take the UI down with it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// "512 MB" below 1 GB, "1.2 GB" above.
pub fn mb_text(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mb_text_switches_to_gb_at_1024() {
        assert_eq!(super::mb_text(0), "0 MB");
        assert_eq!(super::mb_text(1023), "1023 MB");
        assert_eq!(super::mb_text(1024), "1.0 GB");
        assert_eq!(super::mb_text(16384), "16.0 GB");
    }
}
