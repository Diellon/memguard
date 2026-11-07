use crate::ntapi::*;
use crate::AppState;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

pub struct MemoryStats {
    #[allow(dead_code)]
    pub total_mb: u64,
    pub available_mb: u64,
    pub used_pct: u32,
    pub available_pct: u32,
}

impl MemoryStats {
    pub fn query() -> Self {
        let mut s = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        unsafe { let _ = GlobalMemoryStatusEx(&mut s); }
        let total = s.ullTotalPhys / (1024 * 1024);
        let avail = s.ullAvailPhys / (1024 * 1024);
        Self {
            total_mb: total,
            available_mb: avail,
            used_pct: s.dwMemoryLoad,
            available_pct: if total > 0 { (avail * 100 / total) as u32 } else { 100 },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressureLevel {
    None,
    Low,
    Medium,
    High,
    Critical,
}

impl PressureLevel {
    pub fn assess(stats: &MemoryStats) -> Self {
        match stats.available_pct {
            0..=5 => Self::Critical,
            6..=11 => Self::High,
            12..=17 => Self::Medium,
            18..=24 => Self::Low,
            _ => Self::None,
        }
    }
}

pub fn graduated_purge(api: &NtApi) -> PressureLevel {
    let stats = MemoryStats::query();
    let level = PressureLevel::assess(&stats);
    if level == PressureLevel::None {
        return level;
    }

    // Level 1: low-priority standby (safest, preserves most cache)
    api.memory_command(MEM_PURGE_LOW_PRIORITY_STANDBY);

    if level <= PressureLevel::Low {
        return level;
    }
    std::thread::sleep(Duration::from_secs(2));
    if PressureLevel::assess(&MemoryStats::query()) <= PressureLevel::Low {
        return level;
    }

    // Level 2: full standby list
    api.memory_command(MEM_PURGE_STANDBY_LIST);

    if level <= PressureLevel::Medium {
        return level;
    }
    std::thread::sleep(Duration::from_secs(2));
    if PressureLevel::assess(&MemoryStats::query()) <= PressureLevel::Medium {
        return level;
    }

    // Level 3: modified list + file cache + registry + combine
    api.memory_command(MEM_FLUSH_MODIFIED_LIST);
    api.flush_file_cache();
    api.flush_registry_cache();
    api.combine_memory_lists();

    if level <= PressureLevel::High {
        return level;
    }
    std::thread::sleep(Duration::from_secs(2));
    if PressureLevel::assess(&MemoryStats::query()) <= PressureLevel::High {
        return level;
    }

    // Level 4: empty working sets (last resort — causes page faults)
    api.memory_command(MEM_EMPTY_WORKING_SETS);
    level
}

pub fn purge_all(api: &NtApi) {
    api.memory_command(MEM_PURGE_LOW_PRIORITY_STANDBY);
    api.memory_command(MEM_PURGE_STANDBY_LIST);
    api.memory_command(MEM_FLUSH_MODIFIED_LIST);
    api.flush_file_cache();
    api.flush_registry_cache();
    api.combine_memory_lists();
    api.memory_command(MEM_EMPTY_WORKING_SETS);
}

pub fn monitor_loop(state: &AppState) {
    let cooldown = Duration::from_secs(10);
    let mut last_purge = Instant::now() - cooldown;
    let mut timer_was_on = false;

    while state.running.load(Relaxed) {
        std::thread::sleep(Duration::from_secs(2));
        if !state.running.load(Relaxed) {
            break;
        }

        // Handle timer resolution toggle
        let timer_on = state.timer_on.load(Relaxed);
        if timer_on != timer_was_on {
            let _ = state.ntapi.set_timer_resolution(5000, timer_on); // 0.5ms
            timer_was_on = timer_on;
        }

        if last_purge.elapsed() < cooldown {
            continue;
        }

        let stats = MemoryStats::query();
        if PressureLevel::assess(&stats) > PressureLevel::None {
            graduated_purge(&state.ntapi);
            state.purge_count.fetch_add(1, Relaxed);
            last_purge = Instant::now();
        }
    }

    // Restore timer resolution on exit
    if timer_was_on {
        let _ = state.ntapi.set_timer_resolution(5000, false);
    }
}
