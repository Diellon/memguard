#![windows_subsystem = "windows"]

mod cleaner;
mod ntapi;

use cleaner::MemoryStats;
use ntapi::NtApi;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::OnceLock;
use windows::core::{w, PCWSTR};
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

pub struct AppState {
    pub running: AtomicBool,
    pub timer_on: AtomicBool,
    pub purge_count: AtomicU32,
    pub ntapi: NtApi,
}

static STATE: OnceLock<AppState> = OnceLock::new();

// --- Privileges ---

fn enable_privileges() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)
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
            let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        }
        let _ = CloseHandle(token);
        ok
    }
}

// --- Tray icon ---

fn create_colored_icon(r: u8, g: u8, b: u8) -> HICON {
    unsafe {
        let dc = GetDC(HWND::default());
        let cdc = CreateCompatibleDC(dc);
        let bmp = CreateCompatibleBitmap(dc, 16, 16);
        let old = SelectObject(cdc, bmp);
        let color = COLORREF(u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16);
        let brush = CreateSolidBrush(color);
        FillRect(cdc, &RECT { left: 0, top: 0, right: 16, bottom: 16 }, brush);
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

fn pressure_color(stats: &MemoryStats) -> (u8, u8, u8) {
    match stats.available_pct {
        40..=100 => (0, 180, 0),
        20..=39 => (230, 180, 0),
        10..=19 => (230, 120, 0),
        _ => (200, 0, 0),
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

fn add_tray_icon(hwnd: HWND) {
    let stats = MemoryStats::query();
    let (r, g, b) = pressure_color(&stats);
    let icon = create_colored_icon(r, g, b);
    let mut nid = tray_nid(hwnd);
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = icon;
    set_tooltip(&mut nid, &format_tooltip(&stats, 0));
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        let _ = DestroyIcon(icon);
    }
}

fn update_tray_icon(hwnd: HWND) {
    let state = STATE.get().unwrap();
    let stats = MemoryStats::query();
    let (r, g, b) = pressure_color(&stats);
    let icon = create_colored_icon(r, g, b);
    let mut nid = tray_nid(hwnd);
    nid.uFlags = NIF_ICON | NIF_TIP;
    nid.hIcon = icon;
    set_tooltip(
        &mut nid,
        &format_tooltip(&stats, state.purge_count.load(Relaxed)),
    );
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        let _ = DestroyIcon(icon);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    unsafe { let _ = Shell_NotifyIconW(NIM_DELETE, &tray_nid(hwnd)); }
}

fn format_tooltip(stats: &MemoryStats, purges: u32) -> String {
    format!(
        "MemGuard | {}% used | {} MB free | Purges: {}",
        stats.used_pct, stats.available_mb, purges
    )
}

fn show_context_menu(hwnd: HWND) {
    let state = STATE.get().unwrap();
    unsafe {
        let menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(menu, MF_STRING, IDM_PURGE, w!("Purge Now"));
        let timer_flag = if state.timer_on.load(Relaxed) { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | timer_flag, IDM_TIMER, w!("Timer Resolution (0.5ms)"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("Exit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
}

// --- Window procedure ---

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wp.0 == TIMER_UI => {
            update_tray_icon(hwnd);
            LRESULT(0)
        }
        WM_TRAYICON => {
            match (lp.0 as u32) & 0xFFFF {
                WM_RBUTTONUP => show_context_menu(hwnd),
                WM_LBUTTONDBLCLK => {
                    if let Some(state) = STATE.get() {
                        cleaner::purge_all(&state.ntapi);
                        state.purge_count.fetch_add(1, Relaxed);
                        update_tray_icon(hwnd);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wp.0 & 0xFFFF;
            if let Some(state) = STATE.get() {
                match id {
                    IDM_PURGE => {
                        cleaner::purge_all(&state.ntapi);
                        state.purge_count.fetch_add(1, Relaxed);
                        update_tray_icon(hwnd);
                    }
                    IDM_TIMER => {
                        let on = !state.timer_on.load(Relaxed);
                        state.timer_on.store(on, Relaxed);
                    }
                    IDM_EXIT => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            let _ = KillTimer(hwnd, TIMER_UI);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// --- Entry point ---

fn main() {
    // Load undocumented NT APIs
    let ntapi = match NtApi::load() {
        Some(api) => api,
        None => {
            unsafe {
                MessageBoxW(
                    HWND::default(),
                    w!("Failed to load NT APIs. Run as Administrator."),
                    w!("MemGuard"),
                    MB_ICONERROR,
                );
            }
            return;
        }
    };

    enable_privileges();

    // Set process priority above normal
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
    }

    STATE
        .set(AppState {
            running: AtomicBool::new(true),
            timer_on: AtomicBool::new(true),
            purge_count: AtomicU32::new(0),
            ntapi,
        })
        .ok()
        .expect("STATE already set");

    let state: &'static AppState = STATE.get().unwrap();

    // Enable timer resolution immediately
    let _ = state.ntapi.set_timer_resolution(5000, true);

    // Register window class
    let hinstance = unsafe { GetModuleHandleW(None).unwrap() };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinstance.into(),
        lpszClassName: w!("MemGuardWnd"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc); }

    // Hidden message-only window
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("MemGuardWnd"),
            w!("MemGuard"),
            WS_OVERLAPPEDWINDOW,
            0, 0, 0, 0,
            HWND_MESSAGE, // message-only window — no taskbar entry
            None,
            hinstance,
            None,
        )
        .unwrap()
    };

    add_tray_icon(hwnd);

    // UI update every 2 seconds
    unsafe { SetTimer(hwnd, TIMER_UI, 2000, None); }

    // Spawn monitoring thread
    let monitor = std::thread::spawn(move || cleaner::monitor_loop(state));

    // Message loop
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Shutdown
    state.running.store(false, Relaxed);
    let _ = monitor.join();
}
