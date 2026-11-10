use crate::ntapi::*;
use crate::policy::*;
use crate::AppState;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// An automatic purge that gains less than this is treated as useless.
const MIN_GAIN_MB: u32 = 100;
const COOLDOWN: Duration = Duration::from_secs(60);
const BACKOFF: Duration = Duration::from_secs(300);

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
            // A failed query reads as "plenty", so it can never trigger a purge.
            available_pct: (avail * 100).checked_div(total).unwrap_or(100) as u32,
        }
    }
}

/// Runs `action` and returns the MB gained on the number that triggered it.
fn run(api: &NtApi, action: Action, total_mb: u64) -> u32 {
    match action {
        Action::None => 0,
        Action::PurgeStandby => {
            let free = || api.memory_lists().map_or(0, |l| l.free_mb);
            let before = free();
            api.memory_command(MEM_PURGE_LOW_PRIORITY_STANDBY);
            // Drop the whole cache only if the gentle purge was not enough.
            if api.memory_lists().is_some_and(|l| standby_hogging(total_mb, l)) {
                api.memory_command(MEM_PURGE_STANDBY_LIST);
            }
            free().saturating_sub(before) as u32
        }
        Action::TrimWorkingSets => {
            let before = MemoryStats::query().available_mb;
            api.memory_command(MEM_EMPTY_WORKING_SETS);
            api.memory_command(MEM_FLUSH_MODIFIED_LIST); // dirty trimmed pages -> standby
            MemoryStats::query().available_mb.saturating_sub(before) as u32
        }
    }
}

/// Manual "Purge Now": everything. Returns the MB of available memory gained.
pub fn purge_all(api: &NtApi) -> u32 {
    let before = MemoryStats::query().available_mb;
    api.flush_file_cache();
    api.memory_command(MEM_PURGE_STANDBY_LIST);
    api.flush_registry_cache();
    api.combine_memory_lists();
    // Trim last: trimmed pages stay on standby and fault back cheaply.
    api.memory_command(MEM_EMPTY_WORKING_SETS);
    api.memory_command(MEM_FLUSH_MODIFIED_LIST);
    MemoryStats::query().available_mb.saturating_sub(before) as u32
}

pub fn monitor_loop(state: &AppState) {
    let mut next = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if Instant::now() < next {
            continue;
        }
        let stats = MemoryStats::query();
        let action = decide(&stats, state.ntapi.memory_lists());
        if action == Action::None {
            continue;
        }
        let gained = run(&state.ntapi, action, stats.total_mb);
        state.last_freed_mb.store(gained, Relaxed);
        // A purge that barely helped would barely help again: wait much longer.
        next = Instant::now() + if gained < MIN_GAIN_MB { BACKOFF } else { COOLDOWN };
    }
}
