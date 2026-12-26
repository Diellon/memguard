//! The main window: what memory is doing and why, the top consumers, possible leaks and
//! recent actions, plus the purge buttons. Text lives in standard controls so screen
//! readers can read it; only the graph is drawn.

use crate::app::{self, Sample};
use crate::{log, ntapi, tray};
use memguard::cleaner::age_text;
use memguard::{lock, mb_text};
use std::cell::RefCell;
use std::sync::atomic::Ordering::Relaxed;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WindowsProgramming::MulDiv;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const CLASS: PCWSTR = w!("MemGuardDash");
// Static-control styles (winuser.h); not worth a windows-crate feature for three numbers.
const SS_LEFT: u32 = 0x0;
const SS_LEFTNOWORDWRAP: u32 = 0xC;
const SS_NOPREFIX: u32 = 0x80;

// Layout in 96-DPI pixels; everything is scaled by the window's DPI.
const M: i32 = 12;
const LEFT_W: i32 = 380;
const GAP: i32 = 16;
const RIGHT_W: i32 = 340;
const GRAPH_H: i32 = 140;
const LEGEND_H: i32 = 24;
const STATS_H: i32 = 100;
const WHY_H: i32 = 66;
const BTN_H: i32 = 28;
const BTN_W: [i32; 3] = [130, 170, 130];
const STATUS_H: i32 = 50;
const CLIENT_W: i32 = M + LEFT_W + GAP + RIGHT_W + M;
const CLIENT_H: i32 = M + GRAPH_H + LEGEND_H + STATS_H + WHY_H + M + BTN_H + M + STATUS_H + M;
const STYLE: WINDOW_STYLE = WINDOW_STYLE(
    WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_CLIPCHILDREN.0,
);

// COLORREF is 0x00BBGGRR.
const IN_USE: u32 = 0x00EB6325;
const CACHED: u32 = 0x00FDC593;
const FREE: u32 = 0x00DBD5D1;
const GRAPH_BG: u32 = 0x00F6F4F3;

const WHY: &str = "Cached memory is file data Windows keeps in RAM and hands to apps \
    instantly, so a high \"in use + cached\" figure is normal and clearing it rarely helps a \
    game. Watch commit instead: near 100% means apps can crash.";

struct Dash {
    hwnd: HWND,
    stats: HWND,
    why: HWND,
    side: HWND,
    status: HWND,
    buttons: [HWND; 3],
    mono: HFONT,
    ui: HFONT,
    dpi: u32,
    /// Last text per static control, so unchanged text is never re-set (no flicker).
    texts: [String; 3],
}

thread_local! {
    static DASH: RefCell<Option<Dash>> = const { RefCell::new(None) };
}

pub fn register_class(hinstance: HINSTANCE) -> bool {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: CLASS,
            hIcon: LoadIconW(hinstance, tray::resource(1)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as _),
            ..Default::default()
        };
        RegisterClassW(&wc) != 0
    }
}

pub fn hwnd() -> Option<HWND> {
    DASH.with(|d| d.borrow().as_ref().map(|d| d.hwnd))
}

pub fn open() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
        }
    } else if let Err(e) = create() {
        log::error(format!("dashboard: {e}"));
    }
}

fn create() -> windows::core::Result<()> {
    unsafe {
        let hinstance = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!("MemGuard"),
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CLIENT_W,
            CLIENT_H,
            None,
            None,
            hinstance,
            None,
        )?;
        let child = |class: PCWSTR, style: u32, id: usize| {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                0,
                0,
                hwnd,
                HMENU(id as _),
                hinstance,
                None,
            )
            .unwrap_or_default()
        };
        let text = SS_LEFTNOWORDWRAP | SS_NOPREFIX;
        let wrap = SS_LEFT | SS_NOPREFIX;
        let button = WS_TABSTOP.0 | BS_PUSHBUTTON as u32;
        let d = Dash {
            hwnd,
            stats: child(w!("STATIC"), text, 0),
            why: child(w!("STATIC"), wrap, 0),
            side: child(w!("STATIC"), text, 0),
            status: child(w!("STATIC"), wrap, 0),
            buttons: [
                child(w!("BUTTON"), button, tray::IDM_GENTLE),
                child(w!("BUTTON"), button, tray::IDM_TRIM),
                child(w!("BUTTON"), button, tray::IDM_DEEP),
            ],
            mono: HFONT::default(),
            ui: HFONT::default(),
            dpi: 96,
            texts: Default::default(),
        };
        let labels = [
            w!("Gentle clean"),
            w!("Trim background apps"),
            w!("Deep clean…"),
        ];
        for (b, label) in d.buttons.iter().zip(labels) {
            let _ = SetWindowTextW(*b, label);
        }
        let _ = SetWindowTextW(d.why, &HSTRING::from(WHY));
        DASH.with(|slot| *slot.borrow_mut() = Some(d));
        set_dpi(hwnd, GetDpiForWindow(hwnd), None);
        refresh();
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn font(face: PCWSTR, dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -MulDiv(9, dpi as i32, 72), // 9 pt
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            0,
            face,
        )
    }
}

/// Applies a DPI: fonts, window size and layout. `suggested` is the rectangle Windows
/// proposes when the window moves to a monitor with another DPI.
fn set_dpi(hwnd: HWND, dpi: u32, suggested: Option<&RECT>) {
    let s = |v: i32| unsafe { MulDiv(v, dpi as i32, 96) };
    let (mono, ui) = (font(w!("Consolas"), dpi), font(w!("Segoe UI"), dpi));
    let Some((old, stats, why, side, status, buttons)) = DASH.with(|slot| {
        let mut b = slot.borrow_mut();
        let d = b.as_mut()?;
        let old = [d.mono, d.ui];
        (d.mono, d.ui, d.dpi) = (mono, ui, dpi);
        Some((old, d.stats, d.why, d.side, d.status, d.buttons))
    }) else {
        return;
    };
    unsafe {
        let _ = match suggested {
            Some(r) => SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            ),
            None => {
                let mut r = RECT {
                    left: 0,
                    top: 0,
                    right: s(CLIENT_W),
                    bottom: s(CLIENT_H),
                };
                let _ =
                    AdjustWindowRectExForDpi(&mut r, STYLE, false, WINDOW_EX_STYLE::default(), dpi);
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOMOVE | SWP_NOACTIVATE,
                )
            }
        };
        let y_stats = s(M + GRAPH_H + LEGEND_H);
        let y_why = y_stats + s(STATS_H);
        let y_btn = y_why + s(WHY_H + M);
        let y_status = y_btn + s(BTN_H + M);
        let _ = MoveWindow(stats, s(M), y_stats, s(LEFT_W), s(STATS_H), true);
        let _ = MoveWindow(why, s(M), y_why, s(LEFT_W), s(WHY_H), true);
        let _ = MoveWindow(
            side,
            s(M + LEFT_W + GAP),
            s(M),
            s(RIGHT_W),
            y_btn - s(2 * M),
            true,
        );
        let _ = MoveWindow(
            status,
            s(M),
            y_status,
            s(LEFT_W + GAP + RIGHT_W),
            s(STATUS_H),
            true,
        );
        let mut x = s(M);
        for (b, w) in buttons.iter().zip(BTN_W) {
            let _ = MoveWindow(*b, x, y_btn, s(w), s(BTN_H), true);
            x += s(w + 8);
        }
        for (h, f) in [(stats, mono), (side, mono), (why, ui), (status, ui)]
            .into_iter()
            .chain(buttons.map(|b| (b, ui)))
        {
            SendMessageW(h, WM_SETFONT, WPARAM(f.0 as usize), LPARAM(1));
        }
        // Only now that no control uses them.
        for f in old {
            if !f.is_invalid() {
                let _ = DeleteObject(f);
            }
        }
        let _ = InvalidateRect(hwnd, None, true);
    }
}

fn set_text(i: usize, h: HWND, text: String) {
    let changed = DASH.with(|slot| {
        let mut b = slot.borrow_mut();
        let d = b.as_mut()?;
        (d.texts[i] != text).then(|| d.texts[i] = text.clone())
    });
    if changed.is_some() {
        unsafe {
            let _ = SetWindowTextW(h, &HSTRING::from(text));
        }
    }
}

fn stats_text(last: &Sample) -> String {
    let s = &last.stats;
    let mut t = format!(
        "In use     {:>8}  of {} ({}%)\n",
        mb_text(s.in_use_mb()),
        mb_text(s.total_mb),
        s.used_pct()
    );
    t += &match last.lists {
        Some(l) => format!(
            "Cached     {:>8}  standby, reusable at once\nFree       {:>8}\n",
            mb_text(l.standby_mb),
            mb_text(l.free_mb)
        ),
        None => format!(
            "Available  {:>8}  (cached/free split needs admin)\n\n",
            mb_text(s.available_mb)
        ),
    };
    t += &format!(
        "Commit     {:>8}  of {} ({}%)\nPeak       {:>8}\nPagefile  ≈{:>8}  (commit limit − RAM)",
        mb_text(s.commit_mb),
        mb_text(s.commit_limit_mb),
        s.commit_pct(),
        mb_text(s.commit_peak_mb),
        mb_text(s.commit_limit_mb.saturating_sub(s.total_mb))
    );
    t
}

fn side_text() -> String {
    let state = app::state();
    let mut procs = ntapi::processes();
    procs.sort_by_key(|p| std::cmp::Reverse(p.private_ws));
    let mut t = format!("{:<22}{:>9}{:>9}\n", "Top processes", "RAM", "Commit");
    for p in procs.iter().take(6) {
        let name: String = p.name.chars().take(21).collect();
        t += &format!(
            "{name:<22}{:>9}{:>9}\n",
            mb_text(p.private_ws >> 20),
            mb_text(p.private >> 20)
        );
    }
    t += "\nPossible leaks (private memory, 30 min)\n";
    let leaks = lock(&state.leaks).clone();
    if leaks.is_empty() {
        t += "  none\n";
    }
    for l in leaks.iter().take(3) {
        t += &format!(
            "  {} +{}, now {}\n",
            l.name,
            mb_text(l.growth_mb),
            mb_text(l.now_mb)
        );
    }
    t += "\nRecent actions\n";
    let history = lock(&state.history);
    if history.is_empty() {
        t += "  none yet\n";
    }
    let now = crate::sys::now_ms();
    // Three, not four: 20 lines fit the panel's height; 22 could cut the last one off.
    for r in history.iter().rev().take(3) {
        t += &format!(
            "{} {} ({}) {}\n      {}, {} ms\n",
            r.time,
            r.kind.label(),
            r.trigger.label(),
            age_text(now.saturating_sub(r.at_ms)),
            r.short(),
            r.duration_ms
        );
    }
    t
}

fn status_text() -> String {
    let state = app::state();
    let cfg = lock(&state.config).clone();
    let admin = if state.busy.load(Relaxed) {
        "Cleaning…"
    } else if state.privs.profile {
        "Running as administrator"
    } else {
        "Not administrator: cache cleaning is off (tray menu → Restart as administrator)"
    };
    let paused = state
        .paused_until_ms
        .load(Relaxed)
        .saturating_sub(crate::sys::now_ms());
    let auto = match (cfg.auto_purge, paused) {
        (_, p) if p > 0 => format!("automatic actions paused, {} min left", p.div_ceil(60_000)),
        (true, _) => "low-memory trim on".into(),
        (false, _) => "low-memory trim off".into(),
    };
    let start = if state.autostart.load(Relaxed) {
        "starts with Windows"
    } else {
        "not started with Windows"
    };
    let timer = match state.timer_100ns.load(Relaxed) {
        0 => "Timer resolution off.".to_string(),
        t => format!("Timer resolution {:.3} ms.", t as f64 / 10_000.0),
    };
    format!(
        "{admin} · {auto} · {start}\n{timer} On Windows 10 2004+ it only speeds up MemGuard \
         itself (Windows 11: unless GlobalTimerResolutionRequests is set) and it costs battery."
    )
}

/// Called every UI tick and after each purge; cheap when the window is closed.
pub fn refresh() {
    let Some((hwnd, stats, side, status, buttons)) = DASH.with(|d| {
        d.borrow()
            .as_ref()
            .map(|d| (d.hwnd, d.stats, d.side, d.status, d.buttons))
    }) else {
        return;
    };
    let state = app::state();
    let last = lock(&state.samples).back().copied();
    if let Some(last) = last {
        set_text(0, stats, stats_text(&last));
    }
    set_text(1, side, side_text());
    set_text(2, status, status_text());
    let admin = state.privs.profile;
    unsafe {
        // Not disabled while cleaning (a second click is ignored then anyway): disabling the
        // focused button would take the keyboard focus away for good.
        for (b, enabled) in buttons.iter().zip([admin, true, admin]) {
            let _ = EnableWindow(*b, enabled);
        }
        let dpi = DASH.with(|d| d.borrow().as_ref().map_or(96, |d| d.dpi)) as i32;
        let s = |v: i32| MulDiv(v, dpi, 96);
        let graph = RECT {
            left: s(M),
            top: s(M),
            right: s(M + LEFT_W),
            bottom: s(M + GRAPH_H + LEGEND_H),
        };
        let _ = InvalidateRect(hwnd, Some(&graph), false);
    }
}

fn paint(hwnd: HWND) {
    let (dpi, ui) = DASH.with(|d| {
        d.borrow()
            .as_ref()
            .map_or((96, HFONT::default()), |d| (d.dpi, d.ui))
    });
    let s = |v: i32| unsafe { MulDiv(v, dpi as i32, 96) };
    let samples: Vec<Sample> = lock(&app::state().samples).iter().copied().collect();
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let (w, h, gh) = (s(LEFT_W), s(GRAPH_H + LEGEND_H), s(GRAPH_H));
        // Draw off-screen, then copy: no flicker every two seconds.
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp);
        let fill = |r: RECT, color: u32| {
            let b = CreateSolidBrush(COLORREF(color));
            FillRect(mem, &r, b);
            let _ = DeleteObject(b);
        };
        FillRect(
            mem,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            GetSysColorBrush(COLOR_WINDOW),
        );
        fill(
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: gh,
            },
            GRAPH_BG,
        );

        let old_pen = SelectObject(mem, GetStockObject(NULL_PEN));
        if let (Some(first), true) = (samples.first(), samples.len() >= 2) {
            let n = samples.len();
            let total = first.stats.total_mb.max(1) as i64;
            // Newest sample at the right edge; the graph fills in from the right.
            let x = |i: usize| {
                (w - 1) - ((n - 1 - i) as i64 * (w - 1) as i64 / (app::SAMPLES - 1) as i64) as i32
            };
            let y = |mb: u64| gh - ((mb as i64).min(total) * gh as i64 / total) as i32;
            // Running totals per sample, drawn back to front: free, cached, in use.
            let tops: Vec<[u64; 3]> = samples
                .iter()
                .map(|p| {
                    let in_use = p.stats.in_use_mb();
                    let cached = in_use + p.lists.map_or(0, |l| l.standby_mb);
                    [cached + p.lists.map_or(0, |l| l.free_mb), cached, in_use]
                })
                .collect();
            for (layer, color) in [FREE, CACHED, IN_USE].into_iter().enumerate() {
                let mut pts = vec![POINT { x: x(0), y: gh }];
                pts.extend(tops.iter().enumerate().map(|(i, t)| POINT {
                    x: x(i),
                    y: y(t[layer]),
                }));
                pts.push(POINT { x: x(n - 1), y: gh });
                let b = CreateSolidBrush(COLORREF(color));
                let old_brush = SelectObject(mem, b);
                let _ = Polygon(mem, &pts);
                SelectObject(mem, old_brush);
                let _ = DeleteObject(b);
            }
        }
        SelectObject(mem, old_pen);

        let old_font = SelectObject(mem, ui);
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
        let mut lx = 0;
        for (label, color) in [("In use", IN_USE), ("Cached", CACHED), ("Free", FREE)] {
            let top = gh + s(7);
            fill(
                RECT {
                    left: lx,
                    top,
                    right: lx + s(10),
                    bottom: top + s(10),
                },
                color,
            );
            let mut r = RECT {
                left: lx + s(14),
                top: gh,
                right: lx + s(90),
                bottom: h,
            };
            let mut text: Vec<u16> = label.encode_utf16().collect();
            DrawTextW(mem, &mut text, &mut r, DT_SINGLELINE | DT_VCENTER);
            lx += s(80);
        }
        let mut r = RECT {
            left: 0,
            top: gh,
            right: w,
            bottom: h,
        };
        let mut text: Vec<u16> = "last 5 minutes".encode_utf16().collect();
        DrawTextW(
            mem,
            &mut text,
            &mut r,
            DT_SINGLELINE | DT_VCENTER | DT_RIGHT,
        );
        SelectObject(mem, old_font);

        let _ = BitBlt(hdc, s(M), s(M), w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    app::guarded(hwnd, msg, wp, lp, handle)
}

unsafe fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => paint(hwnd),
        WM_COMMAND => {
            let id = wp.0 & 0xFFFF;
            match id {
                // Owned by this window, so the Deep clean warning appears on top of it.
                tray::IDM_GENTLE | tray::IDM_TRIM | tray::IDM_DEEP => tray::command(hwnd, id),
                _ if id == IDCANCEL.0 as usize => {
                    let _ = DestroyWindow(hwnd); // Esc
                }
                _ => {}
            }
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wp.0 as _);
            SetTextColor(hdc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
            SetBkColor(hdc, COLORREF(GetSysColor(COLOR_WINDOW)));
            return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize);
        }
        WM_DPICHANGED => {
            let suggested = &*(lp.0 as *const RECT);
            set_dpi(hwnd, ((wp.0 >> 16) & 0xFFFF) as u32, Some(suggested));
        }
        WM_DESTROY => {
            if let Some(d) = DASH.with(|d| d.borrow_mut().take()) {
                let _ = DeleteObject(d.mono);
                let _ = DeleteObject(d.ui);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}
