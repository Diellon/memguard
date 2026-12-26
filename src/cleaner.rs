//! Purge sequencing, honest reporting and the automatic scheduler. Written against the
//! `Sys` trait so tests drive them with a fake system and an injected clock.

use crate::config::Config;
use crate::mb_text;
use crate::policy::{decide, Action, MemoryLists, MemoryStats};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// The automatic standby purge drops the whole cache only if the gentle pass freed less.
pub const ESCALATE_BELOW_MB: u64 = 64;
pub const COOLDOWN_MS: u64 = 60_000;
/// Wait after a pressure purge. If memory is short again soon after, the purge did not
/// help: apps are pulling their pages back, and trimming them every minute only makes
/// that slower (measured: 1.5 GB trimmed, available memory unchanged).
pub const BACKOFF_MS: u64 = 300_000;
pub const IDLE_MS: u64 = 10 * 60_000;
/// A commit warning re-arms once commit drops this many points below the warning level.
const COMMIT_REARM: u32 = 5;

/// One kernel memory operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    PurgeLowPriorityStandby,
    PurgeStandby,
    FlushFileCache,
    FlushRegistry,
    EmptyWorkingSets,
    FlushModified,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Trimmed {
    pub processes: u32,
    pub mb: u64,
    /// Processes we could not open (other users' or protected ones).
    pub denied: u32,
}

/// Everything the cleaner needs from the OS.
pub trait Sys {
    fn stats(&self) -> Option<MemoryStats>;
    fn lists(&self) -> Option<MemoryLists>;
    /// `Err` carries the NTSTATUS.
    fn op(&self, op: Op) -> Result<(), i32>;
    fn trim_background(&self, skip: &[String]) -> Trimmed;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Low-priority standby pages only. Safe any time.
    Gentle,
    /// Automatic: gentle first, the whole standby list only if that barely helped.
    Standby,
    /// Empty the working sets of background apps; the foreground app is left alone.
    Trim,
    /// Everything, including the game's own pages. Manual only.
    Deep,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Gentle => "Gentle",
            Kind::Standby => "Standby",
            Kind::Trim => "Trim",
            Kind::Deep => "Deep",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        [Kind::Gentle, Kind::Standby, Kind::Trim, Kind::Deep]
            .into_iter()
            .find(|k| k.label().eq_ignore_ascii_case(s))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Manual,
    Hotkey,
    Cli,
    Pressure,
    GameStart,
    GameExit,
    Lock,
    Idle,
}

impl Trigger {
    pub fn label(self) -> &'static str {
        match self {
            Trigger::Manual => "manual",
            Trigger::Hotkey => "hotkey",
            Trigger::Cli => "command line",
            Trigger::Pressure => "memory pressure",
            Trigger::GameStart => "game start",
            Trigger::GameExit => "game exit",
            Trigger::Lock => "PC locked",
            Trigger::Idle => "idle",
        }
    }

    /// Started by the user, who therefore wants to hear how it went.
    pub fn by_user(self) -> bool {
        matches!(self, Trigger::Manual | Trigger::Hotkey | Trigger::Cli)
    }
}

/// The numbers a purge can move, each `None` if its query failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub free_mb: Option<u64>,
    pub standby_mb: Option<u64>,
    pub available_mb: Option<u64>,
    pub commit_pct: Option<u32>,
}

fn snapshot(sys: &impl Sys) -> Snapshot {
    let s = sys.stats();
    let l = sys.lists();
    Snapshot {
        free_mb: l.map(|l| l.free_mb),
        standby_mb: l.map(|l| l.standby_mb),
        available_mb: s.map(|s| s.available_mb),
        commit_pct: s.map(|s| s.commit_pct()),
    }
}

/// "+1.2 GB", "-12 MB", "+0 MB".
pub fn signed_mb(d: i64) -> String {
    format!(
        "{}{}",
        if d < 0 { "-" } else { "+" },
        mb_text(d.unsigned_abs())
    )
}

/// None if either sample failed: a half-measured delta would overstate the gain.
pub fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    Some(after?.saturating_sub(before?))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub kind: Kind,
    pub trigger: Trigger,
    pub before: Snapshot,
    pub after: Snapshot,
    pub trimmed: Option<Trimmed>,
    /// The automatic standby purge fell through to a full purge.
    pub escalated: bool,
    pub failures: Vec<(Op, i32)>,
    pub duration_ms: u64,
    /// Filled in by the caller: foreground process, monotonic time, wall-clock "HH:MM".
    pub foreground: String,
    pub at_ms: u64,
    pub time: String,
}

impl Report {
    /// Standby (cached) pages dropped. Cache churn, not RAM "freed".
    pub fn cache_cleared_mb(&self) -> Option<u64> {
        Some(
            self.before
                .standby_mb?
                .saturating_sub(self.after.standby_mb?),
        )
    }

    pub fn available_delta_mb(&self) -> Option<i64> {
        Some(self.after.available_mb? as i64 - self.before.available_mb? as i64)
    }

    /// A few words for the tooltip and history.
    pub fn short(&self) -> String {
        let avail = self.available_delta_mb().map(signed_mb);
        let mut s = match (self.kind, self.trimmed, self.cache_cleared_mb()) {
            (_, Some(t), _) => format!("{} apps, {}", t.processes, mb_text(t.mb)),
            // Deep refills the cache with the emptied working sets: availability is the
            // number that says what happened.
            (Kind::Deep, ..) => avail.map_or("done".into(), |a| format!("available {a}")),
            (_, None, Some(c)) => format!("cleared {}", mb_text(c)),
            _ => "done".into(),
        };
        if !self.failures.is_empty() {
            s += ", failed";
        }
        s
    }

    /// Full sentence for notifications.
    pub fn summary(&self) -> String {
        let avail = self
            .available_delta_mb()
            .map_or("unknown".into(), signed_mb);
        let mut s = match self.trimmed {
            Some(t) => {
                let mut s = format!(
                    "Trimmed {} background apps: {} of their private memory went to the standby cache.",
                    t.processes,
                    mb_text(t.mb)
                );
                if t.denied > 0 {
                    s += &format!(" {} protected processes were skipped.", t.denied);
                }
                s
            }
            None if self.kind == Kind::Deep => format!(
                "Available memory {avail}. Every working set was emptied into the standby \
                 cache, so apps read their pages back as they run."
            ),
            None => {
                let cache = self.cache_cleared_mb().map_or("unknown".into(), mb_text);
                format!("Cache cleared {cache}, available {avail}.")
            }
        };
        if self.escalated {
            s += " Escalated to a full standby purge.";
        }
        if !self.failures.is_empty() {
            s += &format!(" {} step(s) failed, see the log.", self.failures.len());
        }
        s
    }

    /// One `key=value` line per purge, so a session can be analysed afterwards.
    pub fn log_line(&self) -> String {
        fn n<T: std::fmt::Display>(v: Option<T>) -> String {
            v.map_or("?".into(), |v| v.to_string())
        }
        let (b, a) = (&self.before, &self.after);
        let trimmed = self.trimmed.map_or("-".into(), |t| {
            format!("{}/{}MB/denied{}", t.processes, t.mb, t.denied)
        });
        let fail = if self.failures.is_empty() {
            "-".into()
        } else {
            let f: Vec<String> = self
                .failures
                .iter()
                .map(|(op, s)| format!("{op:?}:0x{s:08X}"))
                .collect();
            f.join(",")
        };
        format!(
            "purge kind={} trigger={} free={}->{} standby={}->{} avail={}->{} commit={}%->{}% \
             trimmed={} esc={} dur={}ms fg={} fail={}",
            self.kind.label(),
            self.trigger.label().replace(' ', "_"),
            n(b.free_mb),
            n(a.free_mb),
            n(b.standby_mb),
            n(a.standby_mb),
            n(b.available_mb),
            n(a.available_mb),
            n(b.commit_pct),
            n(a.commit_pct),
            trimmed,
            self.escalated,
            self.duration_ms,
            // "My Game.exe" must not split the line's key=value tokens.
            if self.foreground.is_empty() {
                "?".into()
            } else {
                self.foreground.replace(char::is_whitespace, "_")
            },
            fail
        )
    }
}

/// Runs one purge and reports what it really did.
pub fn run(sys: &impl Sys, kind: Kind, trigger: Trigger, skip: &[String]) -> Report {
    let start = Instant::now();
    let before = snapshot(sys);
    let mut failures = Vec::new();
    let mut exec = |op| {
        if let Err(status) = sys.op(op) {
            failures.push((op, status));
        }
    };
    let mut escalated = false;
    let mut trimmed = None;
    match kind {
        Kind::Gentle => exec(Op::PurgeLowPriorityStandby),
        Kind::Standby => {
            exec(Op::PurgeLowPriorityStandby);
            let gained = delta(before.free_mb, sys.lists().map(|l| l.free_mb));
            if gained.is_some_and(|g| g < ESCALATE_BELOW_MB) {
                escalated = true;
                exec(Op::PurgeStandby);
            }
        }
        Kind::Trim => trimmed = Some(sys.trim_background(skip)),
        Kind::Deep => {
            // Trim last: trimmed pages land on standby and fault back cheaply.
            for op in [
                Op::FlushFileCache,
                Op::PurgeStandby,
                Op::FlushRegistry,
                Op::EmptyWorkingSets,
                Op::FlushModified,
            ] {
                exec(op);
            }
        }
    }
    Report {
        kind,
        trigger,
        before,
        after: snapshot(sys),
        trimmed,
        escalated,
        failures,
        duration_ms: start.elapsed().as_millis() as u64,
        foreground: String::new(),
        at_ms: 0,
        time: String::new(),
    }
}

/// When the next automatic purge may run. Shared by manual and automatic purges, so
/// the two can never run back to back.
pub fn next_deadline(r: &Report, now_ms: u64) -> u64 {
    let wait = if r.trigger == Trigger::Pressure {
        BACKOFF_MS
    } else {
        COOLDOWN_MS
    };
    now_ms + wait
}

/// Marks a purge as running; cleared on drop, even when the purge panics.
pub struct Busy<'a>(&'a AtomicBool);

impl<'a> Busy<'a> {
    pub fn acquire(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::AcqRel)).then_some(Busy(flag))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// What the monitor saw this tick.
#[derive(Debug, Clone, Default)]
pub struct Observed {
    pub stats: MemoryStats,
    pub lists: Option<MemoryLists>,
    /// The process whose fullscreen window (game, video, presentation) owns the screen.
    pub fullscreen: Option<u32>,
    /// That app is a browser, a player or part of Windows: still nothing to purge under,
    /// but not a game.
    pub not_a_game: bool,
    /// The pid of every running process.
    pub running: Vec<u32>,
    pub on_battery: bool,
    pub idle_ms: u64,
    /// We hold the privilege that standby purges need.
    pub can_purge_cache: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Tick {
    pub job: Option<(Kind, Trigger)>,
    /// Commit charge just crossed the warning level (value in %).
    pub commit_warning: Option<u32>,
}

/// The automatic side: pressure purges, game start/exit and idle triggers.
#[derive(Debug, Default)]
pub struct Monitor {
    /// A game is a process that held the screen fullscreen for two ticks in a row. It
    /// stays one until it exits, so alt-tabbing out and back changes nothing, not even
    /// when another app went fullscreen in between.
    games: Vec<u32>,
    /// Fullscreen last tick, not yet confirmed as the game.
    candidate: Option<u32>,
    commit_warned: bool,
    idle: bool,
}

impl Monitor {
    /// The pids of the running games, oldest first.
    pub fn games(&self) -> &[u32] {
        &self.games
    }

    pub fn tick(
        &mut self,
        cfg: &Config,
        o: &Observed,
        now_ms: u64,
        deadline_ms: u64,
        paused_until_ms: u64,
    ) -> Tick {
        let t = &cfg.thresholds;
        let commit = o.stats.commit_pct();
        let mut commit_warning = None;
        if commit >= t.commit_warn_pct {
            if !self.commit_warned {
                self.commit_warned = true;
                commit_warning = Some(commit);
            }
        } else if commit + COMMIT_REARM <= t.commit_warn_pct {
            self.commit_warned = false;
        }

        let had_game = !self.games.is_empty();
        self.games.retain(|pid| o.running.contains(pid));
        let game_ended = had_game && self.games.is_empty();
        let mut game_started = false;
        match o.fullscreen.filter(|_| !o.not_a_game) {
            Some(pid) if self.games.contains(&pid) => self.candidate = None,
            Some(pid) if self.candidate == Some(pid) => {
                self.games.push(pid);
                (self.candidate, game_started) = (None, true);
            }
            other => self.candidate = other,
        }
        let idle_started = o.idle_ms >= IDLE_MS && !self.idle;
        self.idle = o.idle_ms >= IDLE_MS;

        let gentle_ok = o.can_purge_cache;
        let job = if now_ms < paused_until_ms || o.on_battery {
            None
        } else if game_started && cfg.trim_on_game_start {
            Some((Kind::Trim, Trigger::GameStart))
        } else if o.fullscreen.is_some() {
            None // never purge under a fullscreen app, not even when idle (a cutscene)
        } else if game_ended && cfg.clean_on_game_exit && gentle_ok {
            Some((Kind::Gentle, Trigger::GameExit))
        } else if idle_started && cfg.clean_on_idle && gentle_ok {
            Some((Kind::Gentle, Trigger::Idle))
        } else if now_ms < deadline_ms || !cfg.auto_purge {
            None
        } else {
            match decide(t, &o.stats, o.lists) {
                Action::TrimBackground => Some((Kind::Trim, Trigger::Pressure)),
                Action::PurgeStandby if gentle_ok && cfg.auto_purge_cache => {
                    Some((Kind::Standby, Trigger::Pressure))
                }
                _ => None,
            }
        };
        Tick {
            job,
            commit_warning,
        }
    }
}

pub fn age_text(age_ms: u64) -> String {
    match age_ms / 60_000 {
        0 => "just now".into(),
        m if m < 60 => format!("{m} min ago"),
        m => format!("{} h ago", m / 60),
    }
}

/// Tray tooltip text. Windows cuts tooltips at 127 characters.
pub fn tooltip(
    s: &MemoryStats,
    lists: Option<MemoryLists>,
    last: Option<(&Report, u64)>,
    note: Option<&str>,
) -> String {
    let mut tip = format!(
        "MemGuard: {}% used, {} available",
        s.used_pct(),
        mb_text(s.available_mb)
    );
    tip += &match lists {
        Some(l) => format!(
            "\nCached {}, free {}, commit {}%",
            mb_text(l.standby_mb),
            mb_text(l.free_mb),
            s.commit_pct()
        ),
        None => format!("\nCommit {}%", s.commit_pct()),
    };
    if let Some(n) = note {
        tip += "\n";
        tip += n;
    } else if let Some((r, age_ms)) = last {
        tip += &format!("\n{} {}: {}", r.kind.label(), age_text(age_ms), r.short());
    }
    tip
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const NOT_ALLOWED: i32 = 0xC000_0061_u32 as i32; // STATUS_PRIVILEGE_NOT_HELD

    /// 16 GB machine: in use 8 GB, standby 7.5 GB, free 0.5 GB.
    struct Fake {
        free: Cell<u64>,
        standby: Cell<u64>,
        /// What the low-priority purge moves from standby to free.
        gentle_moves: u64,
        fail: Option<Op>,
        ops: RefCell<Vec<Op>>,
    }

    impl Fake {
        fn new(gentle_moves: u64) -> Self {
            Fake {
                free: Cell::new(512),
                standby: Cell::new(7680),
                gentle_moves,
                fail: None,
                ops: RefCell::default(),
            }
        }
        fn ops(&self) -> Vec<Op> {
            self.ops.borrow().clone()
        }
        fn move_to_free(&self, mb: u64) {
            let mb = mb.min(self.standby.get());
            self.standby.set(self.standby.get() - mb);
            self.free.set(self.free.get() + mb);
        }
    }

    impl Sys for Fake {
        fn stats(&self) -> Option<MemoryStats> {
            Some(MemoryStats {
                total_mb: 16384,
                available_mb: self.free.get() + self.standby.get(),
                commit_mb: 12000,
                commit_limit_mb: 24000,
                commit_peak_mb: 13000,
            })
        }
        fn lists(&self) -> Option<MemoryLists> {
            Some(MemoryLists {
                free_mb: self.free.get(),
                standby_mb: self.standby.get(),
            })
        }
        fn op(&self, op: Op) -> Result<(), i32> {
            self.ops.borrow_mut().push(op);
            if self.fail == Some(op) {
                return Err(NOT_ALLOWED);
            }
            match op {
                Op::PurgeLowPriorityStandby => self.move_to_free(self.gentle_moves),
                Op::PurgeStandby => self.move_to_free(u64::MAX),
                _ => {}
            }
            Ok(())
        }
        fn trim_background(&self, skip: &[String]) -> Trimmed {
            Trimmed {
                processes: 40 - skip.len() as u32,
                mb: 900,
                denied: 3,
            }
        }
    }

    #[test]
    fn gentle_only_touches_low_priority_standby() {
        let f = Fake::new(10);
        run(&f, Kind::Gentle, Trigger::Manual, &[]);
        assert_eq!(f.ops(), [Op::PurgeLowPriorityStandby]);
    }

    #[test]
    fn standby_escalates_only_when_the_gentle_pass_barely_helped() {
        let f = Fake::new(500);
        let r = run(&f, Kind::Standby, Trigger::Pressure, &[]);
        assert_eq!(f.ops(), [Op::PurgeLowPriorityStandby]);
        assert!(!r.escalated);

        let f = Fake::new(ESCALATE_BELOW_MB - 1);
        let r = run(&f, Kind::Standby, Trigger::Pressure, &[]);
        assert_eq!(f.ops(), [Op::PurgeLowPriorityStandby, Op::PurgeStandby]);
        assert!(r.escalated);
    }

    #[test]
    fn deep_runs_every_step_in_order_and_never_combines_pages() {
        let f = Fake::new(0);
        run(&f, Kind::Deep, Trigger::Manual, &[]);
        assert_eq!(
            f.ops(),
            [
                Op::FlushFileCache,
                Op::PurgeStandby,
                Op::FlushRegistry,
                Op::EmptyWorkingSets,
                Op::FlushModified
            ]
        );
    }

    #[test]
    fn report_says_cache_cleared_not_ram_freed() {
        let f = Fake::new(1000);
        let r = run(&f, Kind::Gentle, Trigger::Manual, &[]);
        assert_eq!(r.cache_cleared_mb(), Some(1000));
        // Standby already counts as available: purging it does not raise availability.
        assert_eq!(r.available_delta_mb(), Some(0));
        assert_eq!(r.short(), "cleared 1000 MB");
        assert!(r
            .summary()
            .starts_with("Cache cleared 1000 MB, available +0 MB."));
    }

    #[test]
    fn failures_are_recorded_and_the_rest_still_runs() {
        let mut f = Fake::new(0);
        f.fail = Some(Op::FlushRegistry);
        let r = run(&f, Kind::Deep, Trigger::Manual, &[]);
        assert_eq!(r.failures, [(Op::FlushRegistry, NOT_ALLOWED)]);
        assert_eq!(f.ops().len(), 5);
        assert!(r.short().ends_with(", failed"));
        assert!(r.summary().contains("1 step(s) failed"));
        assert!(r.log_line().contains("fail=FlushRegistry:0xC0000061"));
    }

    #[test]
    fn trim_reports_processes_and_working_set_moved() {
        let f = Fake::new(0);
        let r = run(&f, Kind::Trim, Trigger::Manual, &["game.exe".into()]);
        assert_eq!(
            r.trimmed,
            Some(Trimmed {
                processes: 39,
                mb: 900,
                denied: 3
            })
        );
        assert_eq!(r.short(), "39 apps, 900 MB");
        assert!(r.summary().contains("3 protected processes were skipped"));
        assert!(f.ops().is_empty());
    }

    #[test]
    fn log_line_has_every_measurement() {
        let f = Fake::new(1000);
        let mut r = run(&f, Kind::Standby, Trigger::Pressure, &[]);
        r.foreground = "My Game.exe".into();
        let line = r.log_line();
        assert!(line
            .split(' ')
            .skip(1)
            .all(|kv| kv.split_once('=').is_some()));
        for part in [
            "kind=Standby",
            "trigger=memory_pressure",
            "free=512->1512",
            "standby=7680->6680",
            "avail=8192->8192",
            "commit=50%->50%",
            "esc=false",
            "fg=My_Game.exe",
            "fail=-",
        ] {
            assert!(line.contains(part), "{part} missing from {line}");
        }
    }

    #[test]
    fn deep_reports_the_change_in_available_memory() {
        let r = run(&Fake::new(0), Kind::Deep, Trigger::Manual, &[]);
        assert_eq!(r.short(), "available +0 MB");
        assert!(r.summary().starts_with("Available memory +0 MB."));
        assert_eq!(signed_mb(-1536), "-1.5 GB");
        assert_eq!(signed_mb(12), "+12 MB");
    }

    #[test]
    fn delta_needs_both_samples() {
        assert_eq!(delta(Some(10), Some(25)), Some(15));
        assert_eq!(delta(Some(25), Some(10)), Some(0));
        assert_eq!(delta(None, Some(10)), None);
        assert_eq!(delta(Some(10), None), None);
    }

    #[test]
    fn busy_is_released_even_when_the_purge_panics() {
        let flag = AtomicBool::new(false);
        let held = Busy::acquire(&flag).unwrap();
        assert!(Busy::acquire(&flag).is_none(), "one purge at a time");
        drop(held);
        let r = std::panic::catch_unwind(|| {
            let _b = Busy::acquire(&flag).unwrap();
            panic!("purge failed");
        });
        assert!(r.is_err());
        assert!(Busy::acquire(&flag).is_some());
    }

    #[test]
    fn deadline_backs_off_after_a_pressure_purge() {
        let f = Fake::new(10);
        // However much it moved: 900 MB trimmed is not 900 MB gained.
        let mut r = run(&f, Kind::Trim, Trigger::Pressure, &[]);
        assert_eq!(next_deadline(&r, 1000), 1000 + BACKOFF_MS);
        r.trigger = Trigger::Manual;
        assert_eq!(next_deadline(&r, 1000), 1000 + COOLDOWN_MS);
    }

    fn cache_purge_on() -> Config {
        Config {
            auto_purge_cache: true,
            ..Config::default()
        }
    }

    fn hogging() -> Observed {
        // Free 1%, standby 40%, commit 70%: the standby purge condition.
        Observed {
            stats: MemoryStats {
                total_mb: 16384,
                available_mb: 6700,
                commit_mb: 16800,
                commit_limit_mb: 24000,
                commit_peak_mb: 0,
            },
            lists: Some(MemoryLists {
                free_mb: 160,
                standby_mb: 6540,
            }),
            can_purge_cache: true,
            ..Default::default()
        }
    }

    #[test]
    fn pressure_purge_waits_for_the_deadline() {
        let cfg = cache_purge_on();
        let mut m = Monitor::default();
        let o = hogging();
        assert_eq!(m.tick(&cfg, &o, 1000, 5000, 0).job, None);
        assert_eq!(
            m.tick(&cfg, &o, 5000, 5000, 0).job,
            Some((Kind::Standby, Trigger::Pressure))
        );
    }

    #[test]
    fn game_start_trims_once_and_then_nothing_runs_under_the_game() {
        let cfg = cache_purge_on();
        let mut m = Monitor::default();
        let mut o = hogging();
        o.fullscreen = Some(77);
        assert_eq!(m.tick(&cfg, &o, 0, 0, 0).job, None, "not confirmed yet");
        o.running = vec![77];
        assert_eq!(
            m.tick(&cfg, &o, 10, 0, 0).job,
            Some((Kind::Trim, Trigger::GameStart))
        );
        assert_eq!(m.games(), [77]);
        assert_eq!(
            m.tick(&cfg, &o, 20, 0, 0).job,
            None,
            "pressure ignored in game"
        );
        o.stats.available_mb = 100; // even critical
        assert_eq!(m.tick(&cfg, &o, 30, 0, 0).job, None);
        o.fullscreen = None;
        o.running = vec![1];
        // Game-exit clean is off by default: back to normal pressure handling.
        assert_eq!(
            m.tick(&cfg, &o, 40, 0, 0).job,
            Some((Kind::Trim, Trigger::Pressure))
        );
        assert!(m.games().is_empty());
    }

    #[test]
    fn alt_tabbing_out_and_back_is_not_a_new_game() {
        let cfg = Config {
            clean_on_game_exit: true,
            ..Config::default()
        };
        let mut m = Monitor::default();
        let mut o = Observed {
            can_purge_cache: true,
            fullscreen: Some(77),
            ..Default::default()
        };
        m.tick(&cfg, &o, 0, 0, 0);
        o.running = vec![77];
        assert_eq!(
            m.tick(&cfg, &o, 1, 0, 0).job,
            Some((Kind::Trim, Trigger::GameStart))
        );
        for t in 2..6 {
            o.fullscreen = if t % 2 == 0 { None } else { Some(77) };
            assert_eq!(m.tick(&cfg, &o, t, 0, 0).job, None, "tick {t}");
        }
        // A short fullscreen moment of another app (one tick) is no game either.
        o.fullscreen = Some(88);
        assert_eq!(m.tick(&cfg, &o, 6, 0, 0).job, None);
        o.fullscreen = None;
        assert_eq!(m.tick(&cfg, &o, 7, 0, 0).job, None);
        assert_eq!(m.games(), [77]);
    }

    #[test]
    fn a_second_fullscreen_app_does_not_unprotect_the_game() {
        let cfg = Config {
            clean_on_game_exit: true,
            ..Config::default()
        };
        let mut m = Monitor::default();
        let mut o = Observed {
            can_purge_cache: true,
            running: vec![77, 88],
            ..Default::default()
        };
        let mut now = 0;
        let mut ticks = |m: &mut Monitor, o: &Observed| {
            now += 2;
            m.tick(&cfg, o, now, 0, 0);
            m.tick(&cfg, o, now + 1, 0, 0).job
        };
        let start = Some((Kind::Trim, Trigger::GameStart));
        o.fullscreen = Some(77);
        assert_eq!(ticks(&mut m, &o), start);
        o.fullscreen = Some(88);
        assert_eq!(ticks(&mut m, &o), start);
        assert_eq!(m.games(), [77, 88], "both are protected");
        o.fullscreen = Some(77);
        assert_eq!(ticks(&mut m, &o), None, "back to the first: not a new game");
        // One exits, the other still runs: not over yet.
        (o.fullscreen, o.running) = (None, vec![77]);
        assert_eq!(m.tick(&cfg, &o, 90, 0, 0).job, None);
        o.running = vec![1];
        assert_eq!(
            m.tick(&cfg, &o, 91, 0, 0).job,
            Some((Kind::Gentle, Trigger::GameExit))
        );
    }

    #[test]
    fn a_fullscreen_browser_blocks_purges_but_is_not_a_game() {
        let mut m = Monitor::default();
        let mut o = hogging();
        o.fullscreen = Some(77);
        o.not_a_game = true;
        o.running = vec![77];
        for t in 0..3 {
            assert_eq!(m.tick(&cache_purge_on(), &o, t, 0, 0).job, None);
        }
        assert!(m.games().is_empty());
    }

    #[test]
    fn game_exit_cleans_when_the_game_process_ends() {
        let cfg = Config {
            clean_on_game_exit: true,
            ..Config::default()
        };
        let mut m = Monitor::default();
        let mut o = Observed {
            can_purge_cache: true,
            fullscreen: Some(77),
            ..Default::default()
        };
        m.tick(&cfg, &o, 0, 0, 0);
        o.running = vec![77];
        m.tick(&cfg, &o, 10, 0, 0);
        o.fullscreen = None; // alt-tabbed out: the game still runs
        assert_eq!(m.tick(&cfg, &o, 20, 0, 0).job, None);
        o.running = vec![1];
        assert_eq!(
            m.tick(&cfg, &o, 30, 0, 0).job,
            Some((Kind::Gentle, Trigger::GameExit))
        );
    }

    #[test]
    fn idle_clean_never_runs_under_a_fullscreen_app() {
        let cfg = Config {
            clean_on_idle: true,
            ..Config::default()
        };
        let o = Observed {
            can_purge_cache: true,
            idle_ms: IDLE_MS,
            fullscreen: Some(77),
            ..Default::default()
        };
        assert_eq!(Monitor::default().tick(&cfg, &o, 0, 0, 0).job, None);
    }

    #[test]
    fn battery_and_pause_block_everything() {
        let cfg = cache_purge_on();
        let mut o = hogging();
        o.on_battery = true;
        assert_eq!(Monitor::default().tick(&cfg, &o, 0, 0, 0).job, None);
        o.on_battery = false;
        o.fullscreen = Some(77);
        o.running = vec![77];
        let mut m = Monitor::default();
        m.tick(&cfg, &o, 0, 0, 10);
        assert_eq!(m.tick(&cfg, &o, 1, 0, 10).job, None, "paused");
    }

    #[test]
    fn switches_and_privileges_are_respected() {
        let mut o = hogging();
        let cfg = Config::default();
        assert_eq!(
            Monitor::default().tick(&cfg, &o, 0, 0, 0).job,
            None,
            "the cache is left alone unless asked"
        );
        let off = Config {
            auto_purge: false,
            auto_purge_cache: true,
            ..Config::default()
        };
        assert_eq!(Monitor::default().tick(&off, &o, 0, 0, 0).job, None);
        o.can_purge_cache = false;
        let on = cache_purge_on();
        assert_eq!(Monitor::default().tick(&on, &o, 0, 0, 0).job, None);
        o.stats.available_mb = 500; // critical: trimming needs no privilege
        assert_eq!(
            Monitor::default().tick(&cfg, &o, 0, 0, 0).job,
            Some((Kind::Trim, Trigger::Pressure))
        );
    }

    #[test]
    fn idle_clean_runs_once_per_idle_period() {
        let cfg = Config {
            clean_on_idle: true,
            ..Config::default()
        };
        let mut m = Monitor::default();
        let mut o = Observed {
            can_purge_cache: true,
            idle_ms: IDLE_MS,
            ..Default::default()
        };
        assert_eq!(
            m.tick(&cfg, &o, 0, 0, 0).job,
            Some((Kind::Gentle, Trigger::Idle))
        );
        o.idle_ms += 60_000;
        assert_eq!(m.tick(&cfg, &o, 1, 0, 0).job, None);
        o.idle_ms = 0;
        m.tick(&cfg, &o, 2, 0, 0);
        o.idle_ms = IDLE_MS;
        assert!(m.tick(&cfg, &o, 3, 0, 0).job.is_some());
    }

    #[test]
    fn commit_warning_fires_once_until_commit_drops() {
        let cfg = Config::default();
        let mut m = Monitor::default();
        let at = |m: &mut Monitor, pct: u64| {
            let o = Observed {
                stats: MemoryStats {
                    total_mb: 16384,
                    available_mb: 8000,
                    commit_mb: pct * 100,
                    commit_limit_mb: 10000,
                    commit_peak_mb: 0,
                },
                ..Default::default()
            };
            m.tick(&cfg, &o, 0, 0, 0).commit_warning
        };
        assert_eq!(at(&mut m, 89), None);
        assert_eq!(at(&mut m, 90), Some(90));
        assert_eq!(at(&mut m, 95), None);
        assert_eq!(at(&mut m, 86), None, "still within the re-arm band");
        assert_eq!(at(&mut m, 92), None);
        assert_eq!(at(&mut m, 85), None);
        assert_eq!(at(&mut m, 91), Some(91));
    }

    #[test]
    fn tooltip_fits_in_127_characters_at_its_longest() {
        // A 128 GB machine with every number at its widest.
        let s = MemoryStats {
            total_mb: 1 << 17,
            available_mb: (1 << 17) - 1,
            commit_mb: 1 << 17,
            commit_limit_mb: 1 << 17,
            commit_peak_mb: 0,
        };
        let l = Some(MemoryLists {
            free_mb: 1 << 16,
            standby_mb: 1 << 16,
        });
        let mut r = run(&Fake::new(0), Kind::Trim, Trigger::Manual, &[]);
        r.trimmed = Some(Trimmed {
            processes: 999,
            mb: 1 << 16,
            denied: 0,
        });
        r.failures.push((Op::FlushModified, 1));
        let tip = tooltip(&s, l, Some((&r, 59 * 60_000)), None);
        assert!(
            tip.encode_utf16().count() <= 127,
            "{} chars: {tip}",
            tip.len()
        );
        assert!(tooltip(&s, l, None, Some("Cleaning…")).ends_with("\nCleaning…"));
        assert_eq!(
            tooltip(&s, None, None, None),
            "MemGuard: 0% used, 128.0 GB available\nCommit 100%"
        );
    }

    #[test]
    fn age_and_kind_text() {
        assert_eq!(age_text(59_999), "just now");
        assert_eq!(age_text(60_000), "1 min ago");
        assert_eq!(age_text(3_600_000), "1 h ago");
        assert_eq!(Kind::parse("deep"), Some(Kind::Deep));
        assert_eq!(Kind::parse("nope"), None);
    }
}
