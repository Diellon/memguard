#![windows_subsystem = "windows"]

mod cleaner;
mod ntapi;
mod policy;

use ntapi::NtApi;
use policy::MemoryStats;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::OnceLock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Security::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAYICON: u32 = WM_USER + 1;
const IDM_PURGE: usize = 1001;
const IDM_TIMER: usize = 1002;
const IDM_EXIT: usize = 1003;
const TIMER_UI: usize = 1;
const NO_PURGE_YET: u32 = u32::MAX;

pub struct AppState {
    pub timer_on: AtomicBool,
    pub purging: AtomicBool,
    /// MB gained by the most recent purge, or NO_PURGE_YET.
    pub last_freed_mb: AtomicU32,
    icon_color: AtomicU32,
    /// Message Explorer broadcasts when the taskbar is (re)created.
    taskbar_created: u32,
    pub ntapi: NtApi,
}

static STATE: OnceLock<AppState> = OnceLock::new();

// --- Privileges ---

fn enable_privileges() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }
        let names = [
            w!("SeProfileSingleProcessPrivilege"),
            w!("SeIncreaseQuotaPrivilege"),
        ];
        let mut ok = true;
        for name in &names {
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(PCWSTR::null(), *name, &mut luid).is_err() {
                ok = false;
                continue;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // The call "succeeds" even when the token lacks the privilege (not elevated).
            ok &= AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
                && GetLastError() != ERROR_NOT_ALL_ASSIGNED;
        }
        let _ = CloseHandle(token);
        ok
    }
}

// --- Tray icon ---

fn create_colored_icon(color: u32) -> HICON {
    unsafe {
        let dc = GetDC(HWND::default());
        let cdc = CreateCompatibleDC(dc);
        let bmp = CreateCompatibleBitmap(dc, 16, 16);
        let old = SelectObject(cdc, bmp);
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(
            cdc,
            &RECT {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16,
            },
            brush,
        );
        SelectObject(cdc, old);
        let _ = DeleteObject(brush);

        let mask_bits = [0u8; 32]; // 16x16 monochrome, all opaque
        let mask = CreateBitmap(16, 16, 1, 1, Some(mask_bits.as_ptr() as _));

        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: BOOL(1),
            hbmMask: mask,
            hbmColor: bmp,
            ..Default::default()
        })
        .unwrap_or_default();

        let _ = DeleteObject(bmp);
        let _ = DeleteObject(mask);
        let _ = DeleteDC(cdc);
        ReleaseDC(HWND::default(), dc);
        icon
    }
}

fn pressure_color(stats: &MemoryStats) -> u32 {
    const fn rgb(r: u32, g: u32, b: u32) -> u32 {
        r | g << 8 | b << 16
    }
    match stats.available_pct {
        p if p < policy::CRITICAL_AVAIL_PCT => rgb(200, 0, 0), // auto-trim zone
        p if p < 20 => rgb(230, 120, 0),
        p if p < 40 => rgb(230, 180, 0),
        _ => rgb(0, 180, 0),
    }
}

fn set_tooltip(nid: &mut NOTIFYICONDATAW, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let len = wide.len().min(127);
    nid.szTip[..len].copy_from_slice(&wide[..len]);
    nid.szTip[len] = 0;
}

fn tray_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

/// Updates the tooltip and, when needed, the icon. `add` (re)creates the tray entry.
fn refresh_tray(hwnd: HWND, add: bool) {
    let state = STATE.get().unwrap();
    let stats = MemoryStats::query();
    let color = pressure_color(&stats);
    let mut nid = tray_nid(hwnd);
    nid.uFlags = NIF_TIP;
    set_tooltip(
        &mut nid,
        &format_tooltip(&stats, state.last_freed_mb.load(Relaxed)),
    );
    // Rebuild the icon only when its colour changes.
    if (state.icon_color.swap(color, Relaxed) != color) | add {
        nid.uFlags |= NIF_ICON;
        nid.hIcon = create_colored_icon(color);
    }
    if add {
        nid.uFlags |= NIF_MESSAGE;
        nid.uCallbackMessage = WM_TRAYICON;
    }
    let ok = unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid).as_bool() };
    if !nid.hIcon.is_invalid() {
        unsafe {
            let _ = DestroyIcon(nid.hIcon);
        }
    }
    // No icon to modify: the first add failed or Explorer restarted unseen. Retry the add.
    if !ok && !add {
        refresh_tray(hwnd, true);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_nid(hwnd));
    }
}

fn format_tooltip(stats: &MemoryStats, last_freed_mb: u32) -> String {
    let mut tip = format!(
        "MemGuard | {}% used | {} MB available",
        stats.used_pct, stats.available_mb
    );
    if last_freed_mb != NO_PURGE_YET {
        tip += &format!(" | last purge +{last_freed_mb} MB");
    }
    tip
}

fn show_context_menu(hwnd: HWND, state: &AppState) {
    unsafe {
        let menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(menu, MF_STRING, IDM_PURGE, w!("Purge Now"));
        let timer_flag = if state.timer_on.load(Relaxed) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
        let _ = AppendMenuW(
            menu,
            MF_STRING | timer_flag,
            IDM_TIMER,
            w!("Timer Resolution (0.5ms)"),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("Exit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
}

/// Purges on a worker thread (it can take seconds); the next UI tick shows the result.
fn manual_purge(state: &'static AppState) {
    if state.purging.swap(true, Relaxed) {
        return; // one at a time
    }
    std::thread::spawn(move || {
        if let Some(freed) = cleaner::purge_all(&state.ntapi) {
            state.last_freed_mb.store(freed, Relaxed);
        }
        state.purging.store(false, Relaxed);
    });
}

// --- Window procedure ---

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(state) = STATE.get() else {
        return DefWindowProcW(hwnd, msg, wp, lp);
    };
    match msg {
        WM_TIMER if wp.0 == TIMER_UI => refresh_tray(hwnd, false),
        // Explorer restarted and dropped every tray icon: put ours back.
        m if m == state.taskbar_created => refresh_tray(hwnd, true),
        WM_TRAYICON => match (lp.0 as u32) & 0xFFFF {
            WM_RBUTTONUP => show_context_menu(hwnd, state),
            WM_LBUTTONDBLCLK => manual_purge(state),
            _ => {}
        },
        WM_COMMAND => match wp.0 & 0xFFFF {
            IDM_PURGE => manual_purge(state),
            IDM_TIMER => {
                // Flip the checkmark only if Windows accepted the change.
                let on = !state.timer_on.load(Relaxed);
                if state.ntapi.set_timer_resolution(5000, on).is_ok() {
                    state.timer_on.store(on, Relaxed); // 0.5ms
                }
            }
            IDM_EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        },
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            let _ = KillTimer(hwnd, TIMER_UI);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

// --- Entry point ---

fn fatal(text: PCWSTR) {
    unsafe {
        MessageBoxW(HWND::default(), text, w!("MemGuard"), MB_ICONERROR);
    }
}

fn main() {
    // No console in a GUI-subsystem app: without this a panic just makes it vanish.
    std::panic::set_hook(Box::new(|info| unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(format!("MemGuard crashed:\n{info}")),
            w!("MemGuard"),
            MB_ICONERROR,
        );
    }));

    // Single instance. The mutex is held until exit; Err means it belongs to an
    // elevated instance this process may not open.
    let mutex = unsafe { CreateMutexW(None, true, w!("MemGuardSingleInstance")) };
    if mutex.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }

    let Some(ntapi) = NtApi::load() else {
        return fatal(w!("This Windows version lacks the NT APIs MemGuard needs."));
    };

    // Without these privileges every purge call fails silently.
    if !enable_privileges() {
        return fatal(w!("MemGuard needs administrator rights.\nRight-click it and choose \"Run as administrator\"."));
    }

    let state: &'static AppState = STATE.get_or_init(|| AppState {
        timer_on: AtomicBool::new(false),
        purging: AtomicBool::new(false),
        last_freed_mb: AtomicU32::new(NO_PURGE_YET),
        icon_color: AtomicU32::new(u32::MAX),
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        ntapi,
    });

    // Register window class
    let hinstance = unsafe { GetModuleHandleW(None).unwrap() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance.into(),
        lpszClassName: w!("MemGuardWnd"),
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    // Hidden top-level window. Not message-only: those never receive the
    // TaskbarCreated broadcast. Never shown, so it gets no taskbar entry.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("MemGuardWnd"),
            w!("MemGuard"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .unwrap()
    };

    // Explorer runs unelevated; UIPI drops its TaskbarCreated broadcast to us unless allowed.
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, state.taskbar_created, MSGFLT_ALLOW, None);
    }

    refresh_tray(hwnd, true);

    // UI update every 2 seconds
    unsafe {
        SetTimer(hwnd, TIMER_UI, 2000, None);
    }

    // Not joined: process exit ends it and releases the timer-resolution request.
    std::thread::spawn(move || cleaner::monitor_loop(state));

    // Message loop
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
