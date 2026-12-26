//! When to act and how loud to be. Every threshold lives here (#23).

use serde::{Deserialize, Serialize};

/// Below this % available the tray turns orange, below the moderate one yellow.
pub const LOW_AVAILABLE_PCT: u32 = 20;
pub const MODERATE_AVAILABLE_PCT: u32 = 40;

/// Thresholds for automatic actions; saved in config.json.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// Below this % of available RAM, background apps get trimmed.
    pub critical_available_pct: u32,
    /// Standby purge needs the free list under this % of RAM. Windows normally keeps it
    /// at 0.5-3%, so this alone is no signal; the next two conditions must hold too.
    pub free_low_pct: f64,
    /// ...and the standby cache over this % of RAM...
    pub standby_big_pct: u32,
    /// ...and commit charge at or above this % of the commit limit (real pressure).
    pub commit_pressure_pct: u32,
    /// Warn at this commit %: near 100% allocations fail and programs crash.
    pub commit_warn_pct: u32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            critical_available_pct: 6,
            free_low_pct: 1.5,
            standby_big_pct: 15,
            commit_pressure_pct: 60,
            commit_warn_pct: 90,
        }
    }
}

/// System memory in MB, from GetPerformanceInfo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStats {
    pub total_mb: u64,
    pub available_mb: u64,
    pub commit_mb: u64,
    pub commit_limit_mb: u64,
    pub commit_peak_mb: u64,
}

fn pct(part: u64, whole: u64) -> u32 {
    (part * 100).checked_div(whole).unwrap_or(0) as u32
}

impl MemoryStats {
    pub fn in_use_mb(&self) -> u64 {
        self.total_mb.saturating_sub(self.available_mb)
    }
    pub fn used_pct(&self) -> u32 {
        pct(self.in_use_mb(), self.total_mb)
    }
    /// A zero total (failed query) reads as "plenty", so it can never trigger anything.
    pub fn available_pct(&self) -> u32 {
        if self.total_mb == 0 {
            100
        } else {
            pct(self.available_mb, self.total_mb)
        }
    }
    pub fn commit_pct(&self) -> u32 {
        pct(self.commit_mb, self.commit_limit_mb)
    }
}

/// Sizes of the kernel page lists, in MB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLists {
    /// Zeroed + free pages: usable with no work at all.
    pub free_mb: u64,
    /// Cached pages: counted as "available", but must be repurposed first.
    pub standby_mb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    PurgeStandby,
    TrimBackground,
}

pub fn standby_hogging(t: &Thresholds, s: &MemoryStats, l: MemoryLists) -> bool {
    let total = s.total_mb as f64;
    (l.free_mb as f64) < total * t.free_low_pct / 100.0
        && (l.standby_mb as f64) > total * t.standby_big_pct as f64 / 100.0
        && s.commit_pct() >= t.commit_pressure_pct
}

pub fn decide(t: &Thresholds, stats: &MemoryStats, lists: Option<MemoryLists>) -> Action {
    if stats.available_pct() < t.critical_available_pct {
        Action::TrimBackground
    } else if lists.is_some_and(|l| standby_hogging(t, stats, l)) {
        Action::PurgeStandby
    } else {
        Action::None
    }
}

/// Ordered from fine to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    Ok,
    Moderate,
    Low,
    /// The auto-trim zone.
    Critical,
}

/// The worse of available memory and commit charge: plenty of RAM is no comfort when
/// commit nears its limit and allocations start failing.
pub fn pressure(t: &Thresholds, s: &MemoryStats) -> Pressure {
    let available = match s.available_pct() {
        p if p < t.critical_available_pct => Pressure::Critical,
        p if p < LOW_AVAILABLE_PCT => Pressure::Low,
        p if p < MODERATE_AVAILABLE_PCT => Pressure::Moderate,
        _ => Pressure::Ok,
    };
    let commit = match s.commit_pct() {
        c if c >= t.commit_warn_pct => Pressure::Critical,
        c if c + 10 >= t.commit_warn_pct => Pressure::Moderate,
        _ => Pressure::Ok,
    };
    available.max(commit)
}

/// Never trimmed: the kernel's own processes, the compositor and the audio engine
/// (trimming those causes stutter and crackle), the shell and input processes (the
/// taskbar, Start and typing would lag after a game), Defender, and nameless entries.
const NEVER_TRIM: &[&str] = &[
    "",
    "system",
    "registry",
    "memory compression",
    "secure system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "logonui.exe",
    "services.exe",
    "lsass.exe",
    "lsaiso.exe",
    "dwm.exe",
    "audiodg.exe",
    "explorer.exe",
    "sihost.exe",
    "shellhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "ctfmon.exe",
    "fontdrvhost.exe",
    "msmpeng.exe",
];

/// Whether a background trim may touch this process. The foreground app is always left
/// alone, and so is anything on the skip list (which also holds the running game).
pub fn trim_allowed(name: &str, pid: u32, own_pid: u32, fg_pid: u32, skip: &[String]) -> bool {
    pid > 4
        && pid != own_pid
        && pid != fg_pid
        && !NEVER_TRIM.iter().any(|n| n.eq_ignore_ascii_case(name))
        && !skip.iter().any(|n| n.trim().eq_ignore_ascii_case(name))
}

/// Apps people run fullscreen that are not games: browsers, video players, Steam's Big
/// Picture. Treating one as a game would trim everything else for a video, and then keep
/// a browser's memory off limits when the real game starts.
const NOT_A_GAME: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "vlc.exe",
    "mpv.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "potplayermini64.exe",
    "microsoft.media.player.exe",
    "video.ui.exe",
    "steamwebhelper.exe",
];

/// Whether a fullscreen process counts as a game. The desktop itself (Explorer) can look
/// fullscreen on a second monitor, so nothing on the never-trim list does either.
pub fn can_be_game(name: &str) -> bool {
    !NEVER_TRIM
        .iter()
        .chain(NOT_A_GAME)
        .any(|n| n.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB16: u64 = 16384;

    fn stats(available_mb: u64, commit_pct: u64) -> MemoryStats {
        MemoryStats {
            total_mb: GB16,
            available_mb,
            commit_mb: commit_pct * 240,
            commit_limit_mb: 24000,
            commit_peak_mb: 0,
        }
    }

    fn lists(free_mb: u64, standby_mb: u64) -> Option<MemoryLists> {
        Some(MemoryLists {
            free_mb,
            standby_mb,
        })
    }

    #[test]
    fn decide_picks_the_action_that_can_help() {
        let t = Thresholds::default();
        // Plenty free: leave it alone.
        assert_eq!(
            decide(&t, &stats(8000, 70), lists(4000, 4000)),
            Action::None
        );
        // Normal Windows state: tiny free list, big cache, low commit. Not a reason (#1).
        assert_eq!(decide(&t, &stats(8000, 40), lists(200, 7800)), Action::None);
        // Same lists under real commit pressure: purge.
        assert_eq!(
            decide(&t, &stats(8000, 70), lists(200, 7800)),
            Action::PurgeStandby
        );
        // Free list empty but little cache: purging standby would gain nothing.
        assert_eq!(decide(&t, &stats(3000, 70), lists(200, 2000)), Action::None);
        // Critical: only trimming raises available memory.
        assert_eq!(
            decide(&t, &stats(800, 70), lists(300, 500)),
            Action::TrimBackground
        );
        // No list data (query failed): never purge standby blind, still trim when critical.
        assert_eq!(decide(&t, &stats(8000, 70), None), Action::None);
        assert_eq!(decide(&t, &stats(800, 70), None), Action::TrimBackground);
        // Failed stats query (all zeros) must not trigger anything.
        assert_eq!(
            decide(&t, &MemoryStats::default(), lists(0, 0)),
            Action::None
        );
    }

    #[test]
    fn standby_hogging_boundaries() {
        let t = Thresholds::default();
        // 16384 MB: 1.5% = 245.76 MB, 15% = 2457.6 MB, commit 60%.
        let s = stats(8000, 60);
        assert!(standby_hogging(&t, &s, lists(245, 2458).unwrap()));
        assert!(
            !standby_hogging(&t, &s, lists(246, 2458).unwrap()),
            "free at limit"
        );
        assert!(
            !standby_hogging(&t, &s, lists(245, 2457).unwrap()),
            "standby at limit"
        );
        assert!(!standby_hogging(
            &t,
            &stats(8000, 59),
            lists(245, 2458).unwrap()
        ));
    }

    #[test]
    fn pressure_levels_and_their_edges() {
        let t = Thresholds::default();
        let at = |pct: u64| pressure(&t, &stats(GB16 * pct / 100 + 1, 0));
        assert_eq!(at(5), Pressure::Critical);
        assert_eq!(at(6), Pressure::Low);
        assert_eq!(at(19), Pressure::Low);
        assert_eq!(at(20), Pressure::Moderate);
        assert_eq!(at(39), Pressure::Moderate);
        assert_eq!(at(40), Pressure::Ok);
        assert_eq!(pressure(&t, &MemoryStats::default()), Pressure::Ok);
        // Plenty available, but commit near its limit.
        assert_eq!(pressure(&t, &stats(8000, 79)), Pressure::Ok);
        assert_eq!(pressure(&t, &stats(8000, 80)), Pressure::Moderate);
        assert_eq!(pressure(&t, &stats(8000, 90)), Pressure::Critical);
        assert_eq!(
            pressure(&t, &stats(2000, 85)),
            Pressure::Low,
            "worse one wins"
        );
    }

    #[test]
    fn percentages_survive_a_failed_query() {
        let z = MemoryStats::default();
        assert_eq!(
            (z.used_pct(), z.available_pct(), z.commit_pct()),
            (0, 100, 0)
        );
        let s = stats(4096, 50);
        assert_eq!(
            (s.used_pct(), s.available_pct(), s.commit_pct()),
            (75, 25, 50)
        );
    }

    #[test]
    fn trim_spares_the_game_the_system_and_the_skip_list() {
        let skip = vec!["Game.exe".to_string()];
        let ok = |name: &str, pid: u32| trim_allowed(name, pid, 100, 200, &skip);
        assert!(ok("chrome.exe", 300));
        assert!(!ok("chrome.exe", 200), "foreground");
        assert!(!ok("memguard.exe", 100), "ourselves");
        assert!(!ok("System", 4));
        assert!(!ok("DWM.EXE", 300));
        assert!(!ok("explorer.exe", 300));
        assert!(!ok("game.exe", 300), "skip list, any case");
        assert!(!ok("", 300));
    }

    #[test]
    fn browsers_players_and_the_shell_are_not_games() {
        assert!(can_be_game("eldenring.exe"));
        for name in ["Chrome.exe", "vlc.exe", "explorer.exe", "LogonUI.exe", ""] {
            assert!(!can_be_game(name), "{name:?}");
        }
    }
}
