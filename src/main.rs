#![windows_subsystem = "windows"]
//! MemGuard: game-session memory manager for the Windows tray. The decisions live in the
//! library (src/lib.rs); everything here is Windows plumbing, cfg-gated so that
//! `cargo test` builds on any host.

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod autostart;
#[cfg(windows)]
mod dashboard;
#[cfg(windows)]
mod log;
#[cfg(windows)]
mod ntapi;
#[cfg(windows)]
mod sys;
#[cfg(windows)]
mod tray;

fn main() {
    #[cfg(windows)]
    app::run();
    #[cfg(not(windows))]
    eprintln!("MemGuard runs on Windows only; `cargo test` covers the shared logic.");
}
