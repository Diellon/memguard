//! When to purge what. No Windows imports, so the test also runs on a non-Windows
//! host: `rustc --test src/policy.rs -o policy_test && ./policy_test`.

/// Below this % of available RAM nothing cheap is left to reclaim, so working sets get trimmed.
pub const CRITICAL_AVAIL_PCT: u32 = 6;
// Standby is already counted as "available", so purging it only helps when the free
// list is nearly empty while the cache is large.
const FREE_LOW_DIV: u64 = 16; // free list under 1/16 of RAM
const STANDBY_BIG_DIV: u64 = 4; // standby over 1/4 of RAM

pub struct MemoryStats {
    pub total_mb: u64,
    pub available_mb: u64,
    pub used_pct: u32,
    pub available_pct: u32,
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
    TrimWorkingSets,
}

pub fn standby_hogging(total_mb: u64, l: MemoryLists) -> bool {
    l.free_mb < total_mb / FREE_LOW_DIV && l.standby_mb > total_mb / STANDBY_BIG_DIV
}

pub fn decide(stats: &MemoryStats, lists: Option<MemoryLists>) -> Action {
    if stats.available_pct < CRITICAL_AVAIL_PCT {
        Action::TrimWorkingSets
    } else if lists.is_some_and(|l| standby_hogging(stats.total_mb, l)) {
        Action::PurgeStandby
    } else {
        Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(total_mb: u64, available_mb: u64) -> MemoryStats {
        MemoryStats {
            total_mb,
            available_mb,
            used_pct: 0,
            available_pct: (available_mb * 100).checked_div(total_mb).unwrap_or(100) as u32,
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
        // 16 GB machine. Plenty free: leave it alone.
        assert_eq!(decide(&stats(16384, 8000), lists(4000, 4000)), Action::None);
        // Free list empty, big cache: purging standby refills the free list.
        assert_eq!(
            decide(&stats(16384, 8000), lists(500, 7500)),
            Action::PurgeStandby
        );
        // Free list empty but little cache: purging standby would gain nothing.
        assert_eq!(decide(&stats(16384, 3000), lists(500, 2500)), Action::None);
        // High usage alone (available 20%) is not a reason to purge.
        assert_eq!(decide(&stats(16384, 3276), lists(2000, 1276)), Action::None);
        // Critical: only trimming raises available memory.
        assert_eq!(
            decide(&stats(16384, 800), lists(300, 500)),
            Action::TrimWorkingSets
        );
        // No list data (query failed): never purge standby blind, still trim when critical.
        assert_eq!(decide(&stats(16384, 8000), None), Action::None);
        assert_eq!(decide(&stats(16384, 800), None), Action::TrimWorkingSets);
        // Failed stats query (all zeros) must not trigger anything.
        assert_eq!(decide(&stats(0, 0), lists(0, 0)), Action::None);
    }
}
