//! The hidden window: tray icon, menu, balloons, hotkey, settings-file watching, and the
//! power and session events.

use crate::app::{self, Notice, Sample};
use crate::{dashboard, log, ntapi, sys};
use memguard::cleaner::{self, Kind, Trigger};
use memguard::config::{self, Config};
use memguard::lock;
use memguard::policy::{pressure, Pressure};
use std::cell::RefCell;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::time::SystemTime;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const CLASS: PCWSTR = w!("MemGuardWnd");
const WM_TRAYICON: u32 = WM_APP + 1;
/// Worker threads post this after queueing a notice or finishing a purge.
pub const WM_APP_NOTICE: u32 = WM_APP + 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const TIMER_UI: usize = 1;
const HOTKEY_ID: i32 = 1;
const PAUSE_MS: u64 = 3_600_000;

// Commands shared by the menu and the dashboard buttons.
pub const IDM_OPEN: usize = 1001;
pub const IDM_GENTLE: usize = 1002;
pub const IDM_TRIM: usize = 1003;
pub const IDM_DEEP: usize = 1004;
const IDM_AUTO_PURGE: usize = 1010;
const IDM_GAME_START: usize = 1011;
const IDM_GAME_EXIT: usize = 1012;
const IDM_LOCK: usize = 1013;
const IDM_IDLE: usize = 1014;
const IDM_PAUSE: usize = 1020;
const IDM_NOTIFY: usize = 1021;
const IDM_AUTOSTART: usize = 1022;
const IDM_TIMER: usize = 1023;
const IDM_ELEVATE: usize = 1030;
const IDM_SETTINGS: usize = 1031;
const IDM_LOG: usize = 1032;
const IDM_ABOUT: usize = 1033;
const IDM_EXIT: usize = 1034;

/// UI-thread state. Borrows stay short: nothing that pumps messages runs inside one.
#[derive(Default)]
struct Tray {
    added: bool,
    tip: String,
    level: Option<Pressure>,
    hotkey: String,
    config_mtime: Option<SystemTime>,
}

thread_local! {
    static TRAY: RefCell<Tray> = RefCell::default();
}

pub fn create_window() -> Option<HWND> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 || !dashboard::register_class(hinstance.into()) {
            log::error("RegisterClassW failed");
            return None;
        }
        // Hidden top-level window. Not message-only: those never receive the
        // TaskbarCreated broadcast. Never shown, so it gets no taskbar entry.
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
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
        .map_err(|e| log::error(format!("CreateWindowExW: {e}")))
        .ok()
    }
}

pub fn start(hwnd: HWND, cfg: &Config) {
    let state = app::state();
    unsafe {
        // Explorer and a second, unelevated MemGuard run below an elevated instance:
        // UIPI drops their messages unless allowed.
        for m in [state.taskbar_created, state.show_msg] {
            if m != 0 {
                let _ = ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, None);
            }
        }
        if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_err() {
            log::warn("no session lock notifications: clean-on-lock will not fire");
        }
        SetTimer(hwnd, TIMER_UI, 2000, None);
    }
    register_hotkey(hwnd, &cfg.hotkey);
    remember_config_mtime();
    sample();
    refresh(hwnd);
}

fn icon_id(p: Pressure) -> u16 {
    match p {
        Pressure::Ok => 2,
        Pressure::Moderate => 3,
        Pressure::Low => 4,
        Pressure::Critical => 5,
    }
}

/// MAKEINTRESOURCE: a numeric resource id passed where a name is expected.
pub fn resource(id: u16) -> PCWSTR {
    PCWSTR(id as usize as *const u16)
}

/// Loads an icon resource at the small-icon size for the window's current DPI.
fn load_icon(id: u16, hwnd: HWND) -> HICON {
    unsafe {
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(hwnd));
        let Ok(module) = GetModuleHandleW(None) else {
            return HICON::default();
        };
        let instance: HINSTANCE = module.into();
        LoadImageW(
            instance,
            resource(id),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    }
}

fn nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

/// Copies `text` into a fixed NUL-terminated buffer, cutting it if needed.
fn copy_wide(dst: &mut [u16], text: &str) {
    let mut units: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
        units.pop(); // never split a surrogate pair
    }
    dst[..units.len()].copy_from_slice(&units);
    dst[units.len()] = 0;
}

/// Adds a graph sample. Only the UI timer calls this, so the graph holds one sample per
/// tick and really spans five minutes.
fn sample() {
    if let Some(stats) = sys::memory_stats() {
        let mut s = lock(&app::state().samples);
        if s.len() == app::SAMPLES {
            s.pop_front();
        }
        s.push_back(Sample {
            stats,
            lists: ntapi::memory_lists(),
        });
    }
}

/// Updates the tooltip, icon and dashboard from the latest sample, talking to Explorer
/// only when the tooltip or icon changed.
pub fn refresh(hwnd: HWND) {
    let state = app::state();
    let last = lock(&state.samples).back().copied();
    if let Some(last) = last {
        update_icon(hwnd, &last);
    }
    dashboard::refresh();
}

fn update_icon(hwnd: HWND, last: &Sample) {
    let state = app::state();
    let thresholds = lock(&state.config).thresholds;
    let level = pressure(&thresholds, &last.stats);
    let now = sys::now_ms();
    let paused_left = state.paused_until_ms.load(Relaxed).saturating_sub(now);
    let note = if state.busy.load(Relaxed) {
        Some("Cleaning…".to_string())
    } else if paused_left > 0 {
        Some(format!(
            "Automatic actions paused ({} min left)",
            paused_left.div_ceil(60_000)
        ))
    } else {
        None
    };
    let tip = {
        let h = lock(&state.history);
        let last_report = h.back().map(|r| (r, now.saturating_sub(r.at_ms)));
        cleaner::tooltip(&last.stats, last.lists, last_report, note.as_deref())
    };
    let (added, same) = TRAY.with(|t| {
        let t = t.borrow();
        (t.added, (t.tip == tip, t.level == Some(level)))
    });
    if added && same == (true, true) {
        return;
    }
    let mut n = nid(hwnd);
    n.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_wide(&mut n.szTip, &tip);
    if !added || !same.1 {
        n.uFlags |= NIF_ICON;
        n.hIcon = load_icon(icon_id(level), hwnd);
    }
    let ok = unsafe {
        if added {
            Shell_NotifyIconW(NIM_MODIFY, &n).as_bool()
        } else {
            n.uFlags |= NIF_MESSAGE;
            n.uCallbackMessage = WM_TRAYICON;
            // At a busy logon NIM_ADD can time out although Explorer adds the icon. Every
            // later NIM_ADD then fails, but NIM_MODIFY works.
            let ok = Shell_NotifyIconW(NIM_ADD, &n).as_bool()
                || Shell_NotifyIconW(NIM_MODIFY, &n).as_bool();
            if ok {
                // Version 4: right-click arrives as WM_CONTEXTMENU, keyboard works too.
                let mut v = nid(hwnd);
                v.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &v);
            }
            ok
        }
    };
    if !n.hIcon.is_invalid() {
        unsafe {
            let _ = DestroyIcon(n.hIcon);
        }
    }
    TRAY.with(|t| {
        let mut t = t.borrow_mut();
        t.added = ok;
        if ok {
            t.tip = tip;
            t.level = Some(level);
        }
    });
    // Nothing to modify: Explorer restarted unseen. Add it again right away.
    if added && !ok {
        update_icon(hwnd, last);
    }
}

fn balloon(hwnd: HWND, n: &Notice) {
    let mut d = nid(hwnd);
    d.uFlags = NIF_INFO;
    copy_wide(&mut d.szInfoTitle, &n.title);
    copy_wide(&mut d.szInfo, &n.text);
    d.dwInfoFlags = if n.error { NIIF_WARNING } else { NIIF_INFO } | NIIF_RESPECT_QUIET_TIME;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

fn show_notices(hwnd: HWND) {
    let notices = std::mem::take(&mut *lock(&app::state().notices));
    // One balloon at a time: the latest problem wins over the latest result.
    if let Some(n) = notices.iter().rev().find(|n| n.error).or(notices.last()) {
        balloon(hwnd, n);
    }
}

/// Remembers the hotkey only once it is registered, so a failed one is retried on the
/// next settings change and the menu shows only a hotkey that works.
fn register_hotkey(hwnd: HWND, spec: &str) {
    TRAY.with(|t| t.borrow_mut().hotkey.clear());
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
    }
    if spec.trim().is_empty() {
        return;
    }
    let problem = match config::parse_hotkey(spec) {
        None => format!("{spec:?} is not a valid hotkey; use e.g. Ctrl+Alt+Shift+M."),
        Some((mods, vk)) => {
            match unsafe {
                RegisterHotKey(hwnd, HOTKEY_ID, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk)
            } {
                Ok(()) => {
                    log::info(format!("hotkey {spec} registered"));
                    TRAY.with(|t| t.borrow_mut().hotkey = spec.to_string());
                    return;
                }
                Err(e) => {
                    format!("{spec} is taken by another app ({e}). Pick another in the settings.")
                }
            }
        }
    };
    log::warn(format!("hotkey: {problem}"));
    app::notify(app::state(), "Hotkey not set", &problem, true);
}

/// Side effects of a settings change.
pub fn apply_config(hwnd: HWND, c: &Config) {
    let state = app::state();
    if TRAY.with(|t| t.borrow().hotkey != c.hotkey) {
        register_hotkey(hwnd, &c.hotkey);
    }
    if c.timer_resolution != (state.timer_100ns.load(Relaxed) > 0) {
        app::set_timer_resolution(state, c.timer_resolution);
    }
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(app::config_path())
        .and_then(|m| m.modified())
        .ok()
}

pub fn remember_config_mtime() {
    let m = config_mtime();
    TRAY.with(|t| t.borrow_mut().config_mtime = m);
}

/// Picks up edits made in config.json while MemGuard runs. A file that fails to parse
/// (perhaps caught mid-save) is left alone and the current settings stay.
fn reload_config_if_changed(hwnd: HWND) {
    let m = config_mtime();
    if m.is_none() || TRAY.with(|t| t.borrow().config_mtime == m) {
        return;
    }
    remember_config_mtime();
    let path = app::config_path();
    let parsed = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|t| Config::from_json(&t));
    match parsed {
        Ok(c) => {
            log::info("settings file changed; reloaded");
            apply_config(hwnd, &c);
            *lock(&app::state().config) = c;
        }
        Err(e) => {
            log::warn(format!("settings file not applied: {e}"));
            app::notify(
                app::state(),
                "Settings file has an error",
                &format!("{e}. Keeping the previous settings."),
                true,
            );
        }
    }
}

fn show_menu(hwnd: HWND, x: i32, y: i32) {
    let state = app::state();
    let cfg = lock(&state.config).clone();
    let busy = state.busy.load(Relaxed);
    let admin = state.privs.profile;
    let paused_left = state
        .paused_until_ms
        .load(Relaxed)
        .saturating_sub(sys::now_ms());
    let timer = state.timer_100ns.load(Relaxed);
    let needs_admin = |label: &str| {
        if admin {
            label.to_string()
        } else {
            format!("{label} (needs admin)")
        }
    };
    unsafe {
        let (Ok(menu), Ok(auto)) = (CreatePopupMenu(), CreatePopupMenu()) else {
            log::error("CreatePopupMenu failed");
            return;
        };
        let add = |m: HMENU, id: usize, text: &str, checked: bool, enabled: bool| {
            let mut flags = MF_STRING;
            if checked {
                flags |= MF_CHECKED;
            }
            if !enabled {
                flags |= MF_GRAYED;
            }
            let _ = AppendMenuW(m, flags, id, &HSTRING::from(text));
        };
        let sep = |m: HMENU| {
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        };

        add(menu, IDM_OPEN, "Open MemGuard", false, true);
        let _ = SetMenuDefaultItem(menu, IDM_OPEN as u32, 0);
        sep(menu);
        let gentle = if busy {
            "Cleaning…".into()
        } else {
            needs_admin("Gentle clean")
        };
        add(menu, IDM_GENTLE, &gentle, false, !busy && admin);
        let hotkey = TRAY.with(|t| t.borrow().hotkey.clone());
        let trim = if hotkey.is_empty() {
            "Trim background apps".into()
        } else {
            format!("Trim background apps\t{hotkey}")
        };
        add(menu, IDM_TRIM, &trim, false, !busy);
        add(
            menu,
            IDM_DEEP,
            &needs_admin("Deep clean…"),
            false,
            !busy && admin,
        );
        sep(menu);
        add(
            auto,
            IDM_AUTO_PURGE,
            "Trim background apps when memory is very low",
            cfg.auto_purge,
            true,
        );
        add(
            auto,
            IDM_GAME_START,
            "Trim background apps when a game starts",
            cfg.trim_on_game_start,
            true,
        );
        add(
            auto,
            IDM_GAME_EXIT,
            &needs_admin("Gentle clean after a game exits"),
            cfg.clean_on_game_exit,
            admin,
        );
        add(
            auto,
            IDM_LOCK,
            &needs_admin("Gentle clean when the PC is locked"),
            cfg.clean_on_lock,
            admin,
        );
        add(
            auto,
            IDM_IDLE,
            &needs_admin("Gentle clean after 10 minutes idle"),
            cfg.clean_on_idle,
            admin,
        );
        let _ = AppendMenuW(menu, MF_POPUP, auto.0 as usize, w!("Automatic"));
        let pause = if paused_left > 0 {
            format!(
                "Resume automatic actions ({} min left)",
                paused_left.div_ceil(60_000)
            )
        } else {
            "Pause automatic actions for 1 hour".into()
        };
        add(menu, IDM_PAUSE, &pause, false, true);
        add(menu, IDM_NOTIFY, "Notifications", cfg.notifications, true);
        add(
            menu,
            IDM_AUTOSTART,
            "Start with Windows",
            state.autostart.load(Relaxed),
            true,
        );
        let timer_text = if timer > 0 {
            format!("Timer resolution: {:.3} ms", timer as f64 / 10_000.0)
        } else {
            "Timer resolution 0.5 ms".into()
        };
        add(menu, IDM_TIMER, &timer_text, timer > 0, true);
        sep(menu);
        if !state.privs.profile {
            add(menu, IDM_ELEVATE, "Restart as administrator", false, true);
        }
        add(menu, IDM_SETTINGS, "Edit settings…", false, true);
        add(menu, IDM_LOG, "Open log", false, true);
        add(menu, IDM_ABOUT, "About MemGuard", false, true);
        add(menu, IDM_EXIT, "Exit", false, true);

        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            x,
            y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu); // destroys the submenu too
    }
}

fn confirm_deep(hwnd: HWND) -> bool {
    !sys::fullscreen()
        || unsafe {
            MessageBoxW(
                hwnd,
                w!("A fullscreen app or game is running.\n\nDeep clean empties every working set and the file cache, the game's included. Expect stutter and longer loads while it reads everything back.\n\nRun it anyway?"),
                w!("MemGuard"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        } == IDYES
}

fn open_in_notepad(path: &Path) {
    let arg = HSTRING::from(format!("\"{}\"", path.display()));
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("notepad.exe"),
            &arg,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn about(hwnd: HWND) {
    let text = format!(
        "MemGuard {}\n\nGame-session memory manager: trims background apps when a game starts, \
         leaves the game alone, and shows what memory is really doing.\n\n\
         Settings: {}\nLog: {}\n\nMIT License\nhttps://github.com/Diellon/memguard",
        app::VERSION,
        app::config_path().display(),
        log::path().display()
    );
    unsafe {
        MessageBoxW(
            hwnd,
            &HSTRING::from(text),
            w!("About MemGuard"),
            MB_ICONINFORMATION,
        );
    }
}

pub fn command(hwnd: HWND, id: usize) {
    let state = app::state();
    match id {
        IDM_OPEN => dashboard::open(),
        IDM_GENTLE => app::start(Kind::Gentle, Trigger::Manual),
        IDM_TRIM => app::start(Kind::Trim, Trigger::Manual),
        IDM_DEEP => {
            if confirm_deep(hwnd) {
                app::start(Kind::Deep, Trigger::Manual);
            }
        }
        IDM_AUTO_PURGE => app::update_config(|c| c.auto_purge = !c.auto_purge),
        IDM_GAME_START => app::update_config(|c| c.trim_on_game_start = !c.trim_on_game_start),
        IDM_GAME_EXIT => app::update_config(|c| c.clean_on_game_exit = !c.clean_on_game_exit),
        IDM_LOCK => app::update_config(|c| c.clean_on_lock = !c.clean_on_lock),
        IDM_IDLE => app::update_config(|c| c.clean_on_idle = !c.clean_on_idle),
        IDM_NOTIFY => app::update_config(|c| c.notifications = !c.notifications),
        IDM_TIMER => app::update_config(|c| c.timer_resolution = !c.timer_resolution),
        IDM_PAUSE => {
            let now = sys::now_ms();
            let paused = now < state.paused_until_ms.load(Relaxed);
            state
                .paused_until_ms
                .store(if paused { 0 } else { now + PAUSE_MS }, Relaxed);
            log::info(if paused {
                "automatic actions resumed"
            } else {
                "automatic actions paused for 1 hour"
            });
            refresh(hwnd);
        }
        IDM_AUTOSTART => app::toggle_autostart(),
        IDM_ELEVATE => app::restart_elevated(),
        IDM_SETTINGS => {
            let path = app::config_path();
            if !path.exists() {
                let _ = config::save(&path, &lock(&state.config));
            }
            open_in_notepad(&path);
        }
        IDM_LOG => open_in_notepad(&log::path()),
        IDM_ABOUT => about(hwnd),
        IDM_EXIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    app::guarded(hwnd, msg, wp, lp, handle)
}

unsafe fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let state = app::state();
    match msg {
        WM_TIMER if wp.0 == TIMER_UI => {
            reload_config_if_changed(hwnd);
            sample();
            refresh(hwnd);
        }
        WM_APP_NOTICE => {
            show_notices(hwnd);
            refresh(hwnd);
        }
        WM_TRAYICON => match (lp.0 & 0xFFFF) as u32 {
            NIN_SELECT | NIN_KEYSELECT => dashboard::open(),
            WM_CONTEXTMENU => {
                // Version 4 passes the anchor point in wParam (keyboard-invoked menus too).
                let x = (wp.0 & 0xFFFF) as u16 as i16 as i32;
                let y = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                show_menu(hwnd, x, y);
            }
            _ => {}
        },
        WM_COMMAND => command(hwnd, wp.0 & 0xFFFF),
        WM_HOTKEY if wp.0 == HOTKEY_ID as usize => app::start(Kind::Trim, Trigger::Hotkey),
        WM_POWERBROADCAST => {
            let resumed = matches!(wp.0 as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND);
            if resumed && lock(&state.config).timer_resolution {
                log::info("resumed from sleep: re-applying timer resolution");
                app::set_timer_resolution(state, true);
            }
            return LRESULT(1);
        }
        WM_WTSSESSION_CHANGE if wp.0 as u32 == WTS_SESSION_LOCK => {
            // The PC is locked: the safest moment to clean.
            let wanted = lock(&state.config).clean_on_lock;
            if wanted && state.privs.profile && app::auto_allowed(state) {
                app::start(Kind::Gentle, Trigger::Lock);
            }
        }
        // The small-icon size may have changed: reload the icon on the next refresh.
        WM_DISPLAYCHANGE | WM_DPICHANGED => TRAY.with(|t| t.borrow_mut().level = None),
        WM_DESTROY => {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid(hwnd));
            let _ = KillTimer(hwnd, TIMER_UI);
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
            let _ = WTSUnRegisterSessionNotification(hwnd);
            log::info("exit");
            PostQuitMessage(0);
        }
        // Explorer restarted and dropped every tray icon: put ours back.
        m if m != 0 && m == state.taskbar_created => {
            TRAY.with(|t| t.borrow_mut().added = false);
            refresh(hwnd);
        }
        // A second launch asks us to show ourselves.
        m if m != 0 && m == state.show_msg => dashboard::open(),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}
