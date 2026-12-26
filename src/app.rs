//! Startup, shared state, the purge runner shared by every trigger, and the monitor.

use crate::sys::{self, Privs, WinSys};
use crate::{autostart, dashboard, log, ntapi, tray};
use memguard::cleaner::{self, Busy, Kind, Monitor, Observed, Report, Trigger};
use memguard::config::{self, Config};
use memguard::leaks::{Leak, LeakDetector};
use memguard::lock;
use memguard::policy::{can_be_game, MemoryLists, MemoryStats};
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Memory::{
    CreateMemoryResourceNotification, LowMemoryResourceNotification,
};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

const HISTORY: usize = 20;
/// Graph history: one sample per UI tick (2 s), five minutes.
pub const SAMPLES: usize = 150;
const POLL_MS: u32 = 5000;
const LEAK_SAMPLE_MS: u64 = 60_000;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Notice {
    pub title: String,
    pub text: String,
    pub error: bool,
}

#[derive(Clone, Copy)]
pub struct Sample {
    pub stats: MemoryStats,
    pub lists: Option<MemoryLists>,
}

pub struct AppState {
    pub nt: ntapi::NtApi,
    /// What we could enable; `privs.profile` is what "running as administrator" means.
    pub privs: Privs,
    /// The hidden tray window, for posting from worker threads.
    pub hwnd: AtomicIsize,
    /// A purge is running; shared by manual and automatic purges.
    pub busy: AtomicBool,
    /// No automatic purge before this (monotonic ms); every purge pushes it out.
    pub deadline_ms: AtomicU64,
    pub paused_until_ms: AtomicU64,
    /// Cached: the scheduled task exists and starts this exe.
    pub autostart: AtomicBool,
    /// Granted timer resolution in 100 ns units; 0 = not requested.
    pub timer_100ns: AtomicU32,
    pub config: Mutex<Config>,
    pub history: Mutex<VecDeque<Report>>,
    pub notices: Mutex<Vec<Notice>>,
    pub leaks: Mutex<Vec<Leak>>,
    /// Exe names of the running games: no trim touches them, even when not in front.
    pub games: Mutex<Vec<String>>,
    /// Last good samples, newest last (a failed query keeps the previous one).
    pub samples: Mutex<VecDeque<Sample>>,
    /// Registered messages; 0 if registration failed (then never matched).
    pub taskbar_created: u32,
    pub show_msg: u32,
}

static STATE: OnceLock<AppState> = OnceLock::new();

pub fn state() -> &'static AppState {
    STATE.get().expect("state is set before any window exists")
}

pub fn config_path() -> PathBuf {
    log::data_dir("APPDATA").join("config.json")
}

pub fn hwnd(state: &AppState) -> HWND {
    HWND(state.hwnd.load(Relaxed) as _)
}

/// Queue a balloon (shown by the UI thread) and refresh the tray and dashboard.
pub fn notify(state: &AppState, title: &str, text: &str, error: bool) {
    lock(&state.notices).push(Notice {
        title: title.into(),
        text: text.into(),
        error,
    });
    refresh_ui(state);
}

pub fn refresh_ui(state: &AppState) {
    unsafe {
        let _ = PostMessageW(hwnd(state), tray::WM_APP_NOTICE, WPARAM(0), LPARAM(0));
    }
}

/// Runs one purge on the calling thread; every trigger goes through here.
pub fn execute(state: &AppState, kind: Kind, trigger: Trigger) -> Option<Report> {
    let Some(_busy) = Busy::acquire(&state.busy) else {
        log::info(format!(
            "{} ({}) skipped: a purge is running",
            kind.label(),
            trigger.label()
        ));
        return None;
    };
    let Some(_purge) = PurgeLock::acquire() else {
        log::info(format!(
            "{} ({}) skipped: a command-line purge is running",
            kind.label(),
            trigger.label()
        ));
        return None;
    };
    refresh_ui(state); // shows "Cleaning…"
    let (mut skip, notifications) = {
        let c = lock(&state.config);
        (c.skip_processes.clone(), c.notifications)
    };
    skip.extend(lock(&state.games).clone());
    let foreground = sys::process_name(sys::front_app_pid());
    let mut r = cleaner::run(&WinSys(&state.nt), kind, trigger, &skip);
    r.foreground = foreground;
    r.at_ms = sys::now_ms();
    r.time = log::timestamp()[11..16].to_string();
    state
        .deadline_ms
        .store(cleaner::next_deadline(&r, r.at_ms), Relaxed);
    log::info(r.log_line());
    {
        let mut h = lock(&state.history);
        if h.len() == HISTORY {
            h.pop_front();
        }
        h.push_back(r.clone());
    }
    let title = format!("{} ({})", kind_name(kind), trigger.label());
    if !r.failures.is_empty() {
        notify(state, &title, &r.summary(), true);
    } else if trigger.by_user() && notifications {
        notify(state, &title, &r.summary(), false);
    } else {
        refresh_ui(state);
    }
    Some(r)
}

/// Held during every purge, so the tray app and `--purge` never run one at the same time.
struct PurgeLock(HANDLE);

impl PurgeLock {
    fn acquire() -> Option<Self> {
        unsafe {
            // Err: an elevated instance holds it and we may not open it, so it is busy too.
            let h = CreateMutexW(None, false, w!("MemGuardPurge")).ok()?;
            if matches!(WaitForSingleObject(h, 0), WAIT_OBJECT_0 | WAIT_ABANDONED) {
                Some(Self(h))
            } else {
                let _ = CloseHandle(h);
                None
            }
        }
    }
}

impl Drop for PurgeLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Gentle => "Gentle clean",
        Kind::Standby => "Standby purge",
        Kind::Trim => "Trim background apps",
        Kind::Deep => "Deep clean",
    }
}

/// Manual purges run off the UI thread: they can take seconds.
pub fn start(kind: Kind, trigger: Trigger) {
    let state = state();
    if state.busy.load(Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("purge".into())
        .spawn(move || {
            execute(state, kind, trigger);
        });
    if let Err(e) = spawned {
        log::error(format!("could not start purge thread: {e}"));
    }
}

/// Automatic actions are off while paused or on battery.
pub fn auto_allowed(state: &AppState) -> bool {
    sys::now_ms() >= state.paused_until_ms.load(Relaxed) && !sys::on_battery()
}

fn monitor(state: &'static AppState) {
    // Signalled while available memory is critically low: wakes us without waiting
    // for the next poll.
    let low_mem = unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) }.ok();
    let mut mon = Monitor::default();
    let mut leaks = LeakDetector::default();
    let mut next_leak_sample = 0;
    loop {
        let signalled = match low_mem {
            Some(h) => (unsafe { WaitForSingleObject(h, POLL_MS) }) == WAIT_OBJECT_0,
            None => {
                std::thread::sleep(Duration::from_millis(POLL_MS as u64));
                false
            }
        };
        let now = sys::now_ms();
        let cfg = lock(&state.config).clone();
        // ~1 ms on a busy machine; tells whether the game still runs, and feeds the leak check.
        let procs = ntapi::processes();
        // An empty list is a failed query, not a sign that every game exited.
        if let Some(stats) = sys::memory_stats().filter(|_| !procs.is_empty()) {
            let own = std::process::id();
            let name = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| p.name.clone());
            let fullscreen = sys::fullscreen_pid().filter(|&p| p != own);
            let o = Observed {
                stats,
                lists: ntapi::memory_lists(),
                fullscreen,
                not_a_game: !fullscreen.and_then(name).is_some_and(|n| can_be_game(&n)),
                // shortcut: a pid reused within one 5 s tick reads as the game still running.
                running: procs.iter().map(|p| p.pid).collect(),
                on_battery: sys::on_battery(),
                idle_ms: sys::idle_ms(),
                can_purge_cache: state.privs.profile,
            };
            let deadline = state.deadline_ms.load(Relaxed);
            let was = mon.games().to_vec();
            let tick = mon.tick(&cfg, &o, now, deadline, state.paused_until_ms.load(Relaxed));
            if mon.games() != was {
                for &pid in mon.games().iter().filter(|p| !was.contains(p)) {
                    let n = name(pid).unwrap_or_default();
                    log::info(format!("game: {n} (pid {pid}, protected from trims)"));
                }
                for pid in was.iter().filter(|p| !mon.games().contains(p)) {
                    log::info(format!("game exited (pid {pid})"));
                }
                *lock(&state.games) = mon.games().iter().filter_map(|&p| name(p)).collect();
            }
            if let Some(pct) = tick.commit_warning {
                log::warn(format!("commit charge at {pct}%"));
                notify(
                    state,
                    "Commit charge is high",
                    &format!(
                        "{pct}% of the commit limit is in use. Close programs or enlarge the \
                         pagefile, or apps may crash when they run out."
                    ),
                    true,
                );
            }
            if let Some((kind, trigger)) = tick.job {
                execute(state, kind, trigger);
            }
        }
        if now >= next_leak_sample && !procs.is_empty() {
            next_leak_sample = now + LEAK_SAMPLE_MS;
            let fresh = leaks.sample(
                procs
                    .iter()
                    .map(|p| (p.pid, p.name.as_str(), p.private >> 20)),
            );
            *lock(&state.leaks) = leaks.suspects();
            for l in fresh {
                log::warn(format!(
                    "possible leak: {} (pid {}) +{} MB in 30 min, now {} MB",
                    l.name, l.pid, l.growth_mb, l.now_mb
                ));
                if cfg.notifications {
                    notify(
                        state,
                        "Possible memory leak",
                        &format!(
                            "{} grew by {} in 30 minutes and now holds {}. Restarting it frees that memory.",
                            l.name,
                            memguard::mb_text(l.growth_mb),
                            memguard::mb_text(l.now_mb)
                        ),
                        false,
                    );
                }
            }
        }
        if signalled {
            // The event stays signalled while memory is low: don't spin on it.
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Restarts the monitor if it panics, so automatic actions survive a bug.
fn spawn_monitor(state: &'static AppState) {
    let spawned = std::thread::Builder::new()
        .name("monitor".into())
        .spawn(move || loop {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| monitor(state)));
            if r.is_ok() {
                break;
            }
            log::error("monitor crashed; restarting in 10 s");
            std::thread::sleep(Duration::from_secs(10));
        });
    if let Err(e) = spawned {
        log::error(format!("could not start monitor: {e}"));
    }
}

/// Runs a window procedure body. A panic must not unwind into Windows (that aborts the
/// process): the panic hook logs it, and the message gets default handling.
pub fn guarded(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    body: unsafe fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> LRESULT {
    std::panic::catch_unwind(|| unsafe { body(hwnd, msg, wp, lp) })
        .unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

/// Re-reads the file first, so edits made in it since startup are not overwritten. If it
/// is broken, the settings in use are the base, not the defaults.
pub fn update_config(f: impl FnOnce(&mut Config)) {
    let state = state();
    let path = config_path();
    let current = lock(&state.config).clone();
    let (mut c, err) = config::load(&path, current);
    if let Some(e) = err {
        log::warn(format!("config.json: {e}"));
        notify(state, "Settings file was invalid", &e, true);
    }
    f(&mut c);
    if let Err(e) = config::save(&path, &c) {
        log::error(format!("saving {}: {e}", path.display()));
        notify(state, "Could not save settings", &e.to_string(), true);
    }
    tray::apply_config(hwnd(state), &c);
    *lock(&state.config) = c;
    tray::remember_config_mtime();
}

pub fn set_timer_resolution(state: &AppState, on: bool) {
    match state.nt.set_timer_resolution(5000, on) {
        Ok(actual) => {
            state
                .timer_100ns
                .store(if on { actual } else { 0 }, Relaxed);
            log::info(format!(
                "timer resolution {} (granted {actual} x 100 ns)",
                if on { "on" } else { "off" }
            ));
        }
        // Turning off a request we never made fails harmlessly.
        Err(_) if !on => state.timer_100ns.store(0, Relaxed),
        Err(s) => log::error(format!("timer resolution failed: NTSTATUS 0x{s:08X}")),
    }
}

/// Runs this exe elevated with `args` and waits for it. Used to change the scheduled
/// task from an unelevated instance.
pub fn run_elevated_and_wait(args: &str) -> bool {
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let exe = HSTRING::from(autostart::exe());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if ShellExecuteExW(&mut info).is_err() || info.hProcess.is_invalid() {
            return false; // UAC prompt declined
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code == 0
    }
}

/// Flips "Start with Windows" off the UI thread (it may show a UAC prompt).
pub fn toggle_autostart() {
    let state = state();
    let on = !state.autostart.load(Relaxed);
    let _ = std::thread::Builder::new()
        .name("autostart".into())
        .spawn(move || {
            let ok = if state.privs.profile {
                autostart::set(on)
                    .map_err(|e| log::error(format!("autostart: {e}")))
                    .is_ok()
            } else {
                run_elevated_and_wait(if on {
                    "--autostart on"
                } else {
                    "--autostart off"
                })
            };
            state.autostart.store(autostart::enabled(), Relaxed);
            log::info(format!(
                "start with Windows -> {on}: {}",
                if ok { "ok" } else { "failed" }
            ));
            if !ok {
                notify(
                    state,
                    "Start with Windows",
                    "Could not change the scheduled task. See the log.",
                    true,
                );
            }
        });
}

/// "Restart as administrator": the new instance closes this one (see `replace_running`).
pub fn restart_elevated() {
    let exe = HSTRING::from(autostart::exe());
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            &exe,
            w!("--replace"),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as usize <= 32 {
        log::info("restart as administrator: declined or failed");
    }
}

fn find_running() -> Option<HWND> {
    unsafe { FindWindowW(tray::CLASS, PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid())
}

/// Closes the running instance and waits until its process is gone.
fn replace_running() {
    let Some(h) = find_running() else { return };
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
        let process = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok();
        let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
        if let Some(p) = process {
            WaitForSingleObject(p, 5000);
            let _ = CloseHandle(p);
        }
    }
}

fn message(text: &str, style: MESSAGEBOX_STYLE) {
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("MemGuard"), style);
    }
}

fn console(text: &str) {
    // Redirected output (file or pipe) is already usable. Otherwise this GUI-subsystem
    // exe has no console: borrow the one it was started from, if any.
    let redirected = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }.is_ok_and(|h| !h.is_invalid());
    if !redirected {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    let _ = writeln!(std::io::stdout(), "{text}");
}

const USAGE: &str = "Usage: memguard.exe [option]
  (none)                 start the tray app
  --purge gentle|standby|trim|deep
                         run one purge, print the result and exit (needs admin,
                         except trim, which then reaches only your own apps)
  --autostart on|off     create or delete the \"Start with Windows\" task (admin)
  --version              print the version
  --help                 show this text";

/// Command-line modes. Returns the exit code when the process should exit.
fn command_line(args: &[String]) -> Option<i32> {
    let arg = |i: usize| args.get(i).map(String::as_str);
    match arg(1)? {
        "--purge" => {
            let Some(kind) = arg(2).and_then(Kind::parse) else {
                console(USAGE);
                return Some(2);
            };
            let Some(nt) = ntapi::NtApi::load() else {
                console("This Windows version lacks the NT APIs MemGuard needs.");
                return Some(1);
            };
            let Some(_purge) = PurgeLock::acquire() else {
                console("Another purge is running; try again in a moment.");
                return Some(1);
            };
            let privs = sys::enable_privileges();
            let (cfg, _) = config::load(&config_path(), Config::default());
            let r = cleaner::run(&WinSys(&nt), kind, Trigger::Cli, &cfg.skip_processes);
            log::info(r.log_line());
            let admin = if privs.profile {
                ""
            } else {
                " (not administrator)"
            };
            console(&format!(
                "{}{admin}: {} {} ms.",
                kind_name(kind),
                r.summary(),
                r.duration_ms
            ));
            Some(if r.failures.is_empty() { 0 } else { 1 })
        }
        "--autostart" => {
            let on = match arg(2) {
                Some("on") => true,
                Some("off") => false,
                _ => {
                    console(USAGE);
                    return Some(2);
                }
            };
            match autostart::set(on) {
                Ok(()) => {
                    log::info(format!(
                        "autostart task {}",
                        if on { "created" } else { "deleted" }
                    ));
                    Some(0)
                }
                Err(e) => {
                    log::error(format!("autostart {on}: {e}"));
                    console(&format!("Could not change the task: {e}"));
                    Some(1)
                }
            }
        }
        "--help" | "-h" | "/?" => {
            console(USAGE);
            Some(0)
        }
        "--version" | "-V" => {
            console(&format!("MemGuard {VERSION}"));
            Some(0)
        }
        a if a == autostart::STARTUP_ARG || a == "--replace" => None, // handled by run()
        _ => {
            console(USAGE);
            Some(2)
        }
    }
}

pub fn run() {
    std::panic::set_hook(Box::new(|info| {
        log::error(format!("panic: {info}"));
        let window = STATE.get().filter(|s| s.hwnd.load(Relaxed) != 0);
        if let Some(state) = window {
            notify(
                state,
                "MemGuard hit an error",
                "It recovered. Details are in the log.",
                true,
            );
        } else if std::thread::current().name() == Some("main") {
            message(&format!("MemGuard crashed:\n{info}"), MB_ICONERROR);
        }
    }));
    log::init();
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = command_line(&args) {
        std::process::exit(code);
    }
    let has = |a: &str| args.iter().any(|x| x == a);
    if has("--replace") {
        replace_running();
    }

    // Already running: open its window instead of failing silently.
    let show_msg = unsafe { RegisterWindowMessageW(w!("MemGuardShow")) };
    if let Some(h) = find_running() {
        // The user launched us, so we may take the foreground; the running instance may not
        // unless we pass that on, and its window would open behind this one's.
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let _ = AllowSetForegroundWindow(pid);
        }
        if show_msg == 0 || unsafe { PostMessageW(h, show_msg, WPARAM(0), LPARAM(0)) }.is_err() {
            message(
                "MemGuard is already running. Look for its icon in the system tray.",
                MB_ICONINFORMATION,
            );
        }
        return;
    }

    // "Admin" means holding the privilege the purges need. The token's elevation flag is
    // not enough: with UAC off, Windows reports even a restricted token as elevated.
    let privs = sys::enable_privileges();
    let autostart_on = autostart::enabled();
    // Launched without admin rights but the task is in place: let the task start us
    // with them, no UAC prompt.
    if !privs.profile && !has(autostart::STARTUP_ARG) && autostart_on && autostart::run_task() {
        log::info("handed over to the scheduled task");
        return;
    }

    // Single instance. Err means the mutex belongs to an elevated instance we can't open.
    let mutex = unsafe { CreateMutexW(None, true, w!("MemGuardSingleInstance")) };
    if mutex.is_err() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        message(
            "MemGuard is already running. Look for its icon in the system tray.",
            MB_ICONINFORMATION,
        );
        return;
    }

    let Some(nt) = ntapi::NtApi::load() else {
        return message(
            "This Windows version lacks the NT APIs MemGuard needs.",
            MB_ICONERROR,
        );
    };
    let (cfg, cfg_err) = config::load(&config_path(), Config::default());
    if !config_path().exists() {
        // Write the defaults, so the file is there to edit. A broken file was moved to
        // config.json.bad first, so this never overwrites the user's edits.
        let _ = config::save(&config_path(), &cfg);
    }
    log::info(format!(
        "MemGuard {VERSION} started; elevated={} privileges: profile={} quota={} debug={}; autostart={autostart_on}",
        sys::is_elevated(), privs.profile, privs.quota, privs.debug
    ));

    let state: &'static AppState = STATE.get_or_init(|| AppState {
        nt,
        privs,
        hwnd: AtomicIsize::new(0),
        busy: AtomicBool::new(false),
        deadline_ms: AtomicU64::new(0),
        paused_until_ms: AtomicU64::new(0),
        autostart: AtomicBool::new(autostart_on),
        timer_100ns: AtomicU32::new(0),
        config: Mutex::new(cfg.clone()),
        history: Mutex::new(VecDeque::new()),
        notices: Mutex::new(Vec::new()),
        leaks: Mutex::new(Vec::new()),
        games: Mutex::new(Vec::new()),
        samples: Mutex::new(VecDeque::new()),
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        show_msg,
    });

    let Some(hwnd) = tray::create_window() else {
        return message("MemGuard could not create its window.", MB_ICONERROR);
    };
    state.hwnd.store(hwnd.0 as isize, Relaxed);
    if let Some(e) = cfg_err {
        log::warn(format!("config.json: {e}"));
        notify(state, "Settings file was invalid", &e, true);
    }
    if !privs.profile {
        log::warn("not elevated: cache cleaning is off until MemGuard runs as administrator");
    }
    tray::start(hwnd, &cfg);
    if cfg.timer_resolution {
        set_timer_resolution(state, true);
    }
    // Not joined: process exit ends it and releases the timer-resolution request.
    spawn_monitor(state);

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            // Tab, Enter and Esc work in the dashboard like in a dialog.
            if let Some(d) = dashboard::hwnd() {
                if IsDialogMessageW(d, &msg).as_bool() {
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
