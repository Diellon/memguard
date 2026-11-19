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
        unsafe {
            let _ = GlobalMemoryStatusEx(&mut s);
        }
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

/// None if either sample failed: a half-measured delta would overstate the gain.
fn delta(before: Option<u64>, after: Option<u64>) -> Option<u32> {
    Some(after?.saturating_sub(before?) as u32)
}

fn free_mb(api: &NtApi) -> Option<u64> {
    api.memory_lists().map(|l| l.free_mb)
}

/// Runs `action` and returns the MB gained on the number that triggered it.
fn run(api: &NtApi, action: Action, total_mb: u64) -> Option<u32> {
    match action {
        Action::None => Some(0),
        Action::PurgeStandby => {
            let before = free_mb(api);
            api.memory_command(MEM_PURGE_LOW_PRIORITY_STANDBY);
            // Drop the whole cache only if the gentle purge was not enough.
            if api
                .memory_lists()
                .is_some_and(|l| standby_hogging(total_mb, l))
            {
                api.memory_command(MEM_PURGE_STANDBY_LIST);
            }
            delta(before, free_mb(api))
        }
        Action::TrimWorkingSets => {
            let before = MemoryStats::query().available_mb;
            api.memory_command(MEM_EMPTY_WORKING_SETS);
            api.memory_command(MEM_FLUSH_MODIFIED_LIST); // dirty trimmed pages -> standby
            Some(MemoryStats::query().available_mb.saturating_sub(before) as u32)
        }
    }
}

/// Manual "Purge Now": everything. Returns the MB moved onto the free list
/// (standby already counts as "available", so that number would hide the gain).
pub fn purge_all(api: &NtApi) -> Option<u32> {
    let before = free_mb(api);
    api.flush_file_cache();
    api.memory_command(MEM_PURGE_STANDBY_LIST);
    api.flush_registry_cache();
    api.combine_memory_lists();
    // Trim last: trimmed pages stay on standby and fault back cheaply.
    api.memory_command(MEM_EMPTY_WORKING_SETS);
    api.memory_command(MEM_FLUSH_MODIFIED_LIST);
    delta(before, free_mb(api))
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
        // Shares the manual purge's flag: never two purges at once.
        if action == Action::None || state.purging.swap(true, Relaxed) {
            continue;
        }
        let gained = run(&state.ntapi, action, stats.total_mb);
        state.purging.store(false, Relaxed);
        if let Some(g) = gained {
            state.last_freed_mb.store(g, Relaxed);
        }
        // A purge that barely helped would barely help again: wait much longer.
        next = Instant::now()
            + if gained.unwrap_or(0) < MIN_GAIN_MB {
                BACKOFF
            } else {
                COOLDOWN
            };
    }
}
