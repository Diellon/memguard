//! Win32 queries the app needs, and `WinSys`, the real implementation of the cleaner's
//! `Sys` trait.

use crate::{log, ntapi};
use memguard::cleaner::{Op, Sys, Trimmed};
use memguard::policy::{trim_allowed, MemoryLists, MemoryStats};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
};
use windows::Win32::Security::*;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::ProcessStatus::{
    K32EmptyWorkingSet, K32GetPerformanceInfo, PERFORMANCE_INFORMATION,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_APP, QUNS_BUSY, QUNS_PRESENTATION_MODE,
    QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW,
};

/// Monotonic milliseconds since startup.
pub fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// None when the query fails, so callers keep their last good sample.
pub fn memory_stats() -> Option<MemoryStats> {
    let mut p = PERFORMANCE_INFORMATION::default();
    let cb = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
    if !unsafe { K32GetPerformanceInfo(&mut p, cb) }.as_bool() || p.PhysicalTotal == 0 {
        return None;
    }
    let mb = |pages: usize| (pages as u64 * p.PageSize as u64) >> 20;
    Some(MemoryStats {
        total_mb: mb(p.PhysicalTotal),
        available_mb: mb(p.PhysicalAvailable),
        commit_mb: mb(p.CommitTotal),
        commit_limit_mb: mb(p.CommitLimit),
        commit_peak_mb: mb(p.CommitPeak),
    })
}

/// A fullscreen game, video or presentation owns the screen. Store (UWP) apps report
/// QUNS_APP when fullscreen.
pub fn fullscreen() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| {
        [
            QUNS_BUSY,
            QUNS_RUNNING_D3D_FULL_SCREEN,
            QUNS_PRESENTATION_MODE,
            QUNS_APP,
        ]
        .contains(&s)
    })
}

/// The process whose foreground window covers its whole monitor while Windows reports a
/// fullscreen app. Both must hold: the shell's flag describes the screen, not the window
/// in front, and stays set while a topmost fullscreen window sits behind a normal one.
pub fn fullscreen_pid() -> Option<u32> {
    if !fullscreen() {
        return None;
    }
    unsafe {
        let w = GetForegroundWindow();
        let mut r = RECT::default();
        GetWindowRect(w, &mut r).ok()?;
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONULL), &mut mi).as_bool() {
            return None;
        }
        let m = mi.rcMonitor;
        if r.left > m.left || r.top > m.top || r.right < m.right || r.bottom < m.bottom {
            return None;
        }
        Some(window_pid(w)).filter(|&p| p != 0)
    }
}

pub fn on_battery() -> bool {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
}

pub fn idle_ms() -> u64 {
    let mut li = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if !unsafe { GetLastInputInfo(&mut li) }.as_bool() {
        return 0;
    }
    unsafe { GetTickCount() }.wrapping_sub(li.dwTime) as u64
}

/// The process behind a window; 0 if there is none. The window of a Store (UWP) app belongs
/// to ApplicationFrameHost.exe, and the app itself owns the CoreWindow inside it.
fn window_pid(w: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        let core = FindWindowExW(w, None, w!("Windows.UI.Core.CoreWindow"), PCWSTR::null());
        let w = core
            .ok()
            .filter(|c| !w.is_invalid() && !c.is_invalid())
            .unwrap_or(w);
        GetWindowThreadProcessId(w, Some(&mut pid));
    }
    pid
}

/// The app the user is in. While our own menu or dashboard, or the taskbar, is in front,
/// that is the topmost app window below it.
pub fn front_app_pid() -> u32 {
    /// Stops at the first ordinary app window (EnumWindows goes from top to bottom).
    unsafe extern "system" fn first_app(w: HWND, found: LPARAM) -> BOOL {
        let style = GetWindowLongW(w, GWL_EXSTYLE) as u32;
        let mut cloaked = 0u32; // set for suspended Store apps and other virtual desktops
        let _ = DwmGetWindowAttribute(w, DWMWA_CLOAKED, &mut cloaked as *mut u32 as _, 4);
        let pid = window_pid(w);
        let skip = !IsWindowVisible(w).as_bool()
            || IsIconic(w).as_bool()
            || cloaked != 0
            || style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0
            || pid == std::process::id()
            || pid == window_pid(GetShellWindow());
        if !skip {
            *(found.0 as *mut u32) = pid;
        }
        skip.into()
    }
    unsafe {
        let front = window_pid(GetForegroundWindow());
        if front != 0 && front != std::process::id() && front != window_pid(GetShellWindow()) {
            return front;
        }
        let mut found = 0u32;
        // Stopping early makes this return an error; `found` says what happened.
        let _ = EnumWindows(Some(first_app), LPARAM(&mut found as *mut u32 as isize));
        found
    }
}

/// Executable file name of a process, or "" if it can't be opened.
pub fn process_name(pid: u32) -> String {
    let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(h);
    }
    if !ok {
        return String::new();
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().unwrap_or_default().to_string()
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut e as *mut TOKEN_ELEVATION as _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && e.TokenIsElevated != 0
    }
}

/// Which privileges we could enable. Each one is tried on its own, so a missing one only
/// disables the features that need it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Privs {
    /// Memory list commands: every standby purge and the system-wide trim.
    pub profile: bool,
    /// The file-cache flush in Deep clean.
    pub quota: bool,
    /// Lets a background trim open other users' processes (services).
    pub debug: bool,
}

pub fn enable_privileges() -> Privs {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return Privs::default();
        }
        let enable = |name: PCWSTR| {
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid).is_err() {
                return false;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // The call "succeeds" even when the token lacks the privilege (not elevated).
            AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
                && GetLastError() != ERROR_NOT_ALL_ASSIGNED
        };
        let privs = Privs {
            profile: enable(w!("SeProfileSingleProcessPrivilege")),
            quota: enable(w!("SeIncreaseQuotaPrivilege")),
            debug: enable(w!("SeDebugPrivilege")),
        };
        let _ = CloseHandle(token);
        privs
    }
}

fn trim_process(pid: u32) -> bool {
    unsafe {
        let Ok(h) = OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) else {
            return false;
        };
        let ok = K32EmptyWorkingSet(h).as_bool();
        let _ = CloseHandle(h);
        ok
    }
}

/// Empties the working sets of background apps and returns how much of their private
/// working set was released. Pages go to the standby/modified lists and fault back
/// cheaply if the app touches them again.
pub fn trim_background(skip: &[String]) -> Trimmed {
    let own = std::process::id();
    let fg = front_app_pid();
    let before = ntapi::processes();
    let mut done = HashMap::new();
    let mut denied = 0;
    for p in &before {
        if !trim_allowed(&p.name, p.pid, own, fg, skip) {
            continue;
        }
        if trim_process(p.pid) {
            done.insert(p.pid, p.private_ws);
        } else {
            denied += 1;
        }
    }
    let after: HashMap<u32, u64> = ntapi::processes()
        .into_iter()
        .map(|p| (p.pid, p.private_ws))
        .collect();
    let moved: u64 = done
        .iter()
        .map(|(pid, ws)| ws.saturating_sub(after.get(pid).copied().unwrap_or(*ws)))
        .sum();
    Trimmed {
        processes: done.len() as u32,
        mb: moved >> 20,
        denied,
    }
}

pub struct WinSys<'a>(pub &'a ntapi::NtApi);

impl Sys for WinSys<'_> {
    fn stats(&self) -> Option<MemoryStats> {
        memory_stats()
    }
    fn lists(&self) -> Option<MemoryLists> {
        ntapi::memory_lists()
    }
    fn op(&self, op: Op) -> Result<(), i32> {
        let start = Instant::now();
        let r = self.0.op(op);
        let ms = start.elapsed().as_millis();
        match r {
            Ok(()) => log::info(format!("op {op:?} ok ({ms} ms)")),
            Err(s) => log::error(format!("op {op:?} failed: NTSTATUS 0x{s:08X} ({ms} ms)")),
        }
        r
    }
    fn trim_background(&self, skip: &[String]) -> Trimmed {
        trim_background(skip)
    }
}
