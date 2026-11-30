//! NT memory calls. NtSetSystemInformation and NtSetTimerResolution have no bindings in
//! the windows crate, so they are resolved from ntdll at runtime.

use memguard::cleaner::Op;
use memguard::policy::MemoryLists;
use std::ffi::c_void;
use windows::core::s;
use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation, SYSTEM_INFORMATION_CLASS,
};
use windows::Win32::Foundation::STATUS_INFO_LENGTH_MISMATCH;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;

// Values checked against System Informer's phnt/ntexapi.h.
const SYSTEM_FILECACHE_INFORMATION: u32 = 0x15;
const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 0x50;
const SYSTEM_REGISTRY_RECONCILIATION: u32 = 0x9B;

// SYSTEM_MEMORY_LIST_COMMAND
const MEM_EMPTY_WORKING_SETS: u32 = 2;
const MEM_FLUSH_MODIFIED_LIST: u32 = 3;
const MEM_PURGE_STANDBY_LIST: u32 = 4;
const MEM_PURGE_LOW_PRIORITY_STANDBY: u32 = 5;

type RawFn = unsafe extern "system" fn() -> isize; // what GetProcAddress returns
type NtSetSysInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32) -> i32;
type NtSetTimerResFn = unsafe extern "system" fn(u32, u8, *mut u32) -> i32;

pub struct NtApi {
    set_sys_info: NtSetSysInfoFn,
    set_timer_res: NtSetTimerResFn,
}

fn status(s: i32) -> Result<(), i32> {
    if s >= 0 {
        Ok(())
    } else {
        Err(s)
    }
}

impl NtApi {
    pub fn load() -> Option<Self> {
        // Casting one fn-pointer type to another of the same size is sound; calling it is
        // only valid because these are the documented ntdll signatures.
        unsafe {
            let h = GetModuleHandleA(s!("ntdll.dll")).ok()?;
            let f = |name| GetProcAddress(h, name);
            Some(Self {
                set_sys_info: std::mem::transmute::<RawFn, NtSetSysInfoFn>(f(s!(
                    "NtSetSystemInformation"
                ))?),
                set_timer_res: std::mem::transmute::<RawFn, NtSetTimerResFn>(f(s!(
                    "NtSetTimerResolution"
                ))?),
            })
        }
    }

    fn set(&self, class: u32, info: *mut c_void, len: u32) -> Result<(), i32> {
        status(unsafe { (self.set_sys_info)(class, info, len) })
    }

    fn command(&self, cmd: u32) -> Result<(), i32> {
        let mut c = cmd;
        self.set(SYSTEM_MEMORY_LIST_INFORMATION, &mut c as *mut u32 as _, 4)
    }

    pub fn op(&self, op: Op) -> Result<(), i32> {
        match op {
            Op::PurgeLowPriorityStandby => self.command(MEM_PURGE_LOW_PRIORITY_STANDBY),
            Op::PurgeStandby => self.command(MEM_PURGE_STANDBY_LIST),
            Op::EmptyWorkingSets => self.command(MEM_EMPTY_WORKING_SETS),
            Op::FlushModified => self.command(MEM_FLUSH_MODIFIED_LIST),
            Op::FlushRegistry => self.set(SYSTEM_REGISTRY_RECONCILIATION, std::ptr::null_mut(), 0),
            Op::FlushFileCache => {
                #[repr(C)]
                struct Info {
                    current_size: usize,
                    peak_size: usize,
                    page_fault_count: u32,
                    min_working_set: usize,
                    max_working_set: usize,
                    _rest: [usize; 2],
                    _counts: [u32; 2],
                }
                let mut info: Info = unsafe { std::mem::zeroed() };
                // MAX/MAX asks the cache manager to empty the system file-cache working set.
                info.min_working_set = usize::MAX;
                info.max_working_set = usize::MAX;
                let len = std::mem::size_of::<Info>() as u32;
                self.set(
                    SYSTEM_FILECACHE_INFORMATION,
                    &mut info as *mut Info as _,
                    len,
                )
            }
        }
    }

    /// Returns the granted resolution in 100 ns units.
    pub fn set_timer_resolution(&self, desired_100ns: u32, enable: bool) -> Result<u32, i32> {
        let mut actual = 0;
        status(unsafe { (self.set_timer_res)(desired_100ns, enable as u8, &mut actual) })
            .map(|_| actual)
    }
}

/// Free vs standby split, which the documented APIs lump together as "available".
pub fn memory_lists() -> Option<MemoryLists> {
    #[repr(C)]
    #[derive(Default)]
    struct Info {
        zero: usize,
        free: usize,
        modified: usize,
        modified_no_write: usize,
        bad: usize,
        standby_by_priority: [usize; 8],
        repurposed_by_priority: [usize; 8],
        modified_pagefile: usize,
    }
    let mut info = Info::default();
    let s = unsafe {
        NtQuerySystemInformation(
            SYSTEM_INFORMATION_CLASS(SYSTEM_MEMORY_LIST_INFORMATION as i32),
            &mut info as *mut Info as _,
            std::mem::size_of::<Info>() as u32,
            std::ptr::null_mut(),
        )
    };
    if s.is_err() {
        return None;
    }
    // Windows pages are 4 KiB on x86, x64 and ARM64: 256 pages per MB.
    let mb = |pages: usize| pages as u64 / 256;
    Some(MemoryLists {
        free_mb: mb(info.zero + info.free),
        standby_mb: mb(info.standby_by_priority.iter().sum()),
    })
}

pub struct Proc {
    pub pid: u32,
    pub name: String,
    /// Private working set in bytes: RAM only this process uses (Task Manager's
    /// "Memory"). The full working set double-counts shared DLL pages.
    pub private_ws: u64,
    /// Private bytes (commit charge).
    pub private: u64,
}

/// Every process with its working set and private bytes, in one call that needs no
/// process handles (so it also sees protected processes).
pub fn processes() -> Vec<Proc> {
    let mut buf: Vec<u64> = vec![0; 1 << 16]; // 512 KiB, 8-byte aligned
    loop {
        let mut needed = 0u32;
        let s = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut needed,
            )
        };
        if s == STATUS_INFO_LENGTH_MISMATCH && buf.len() < 1 << 23 {
            // Processes may start before the retry: ask for some headroom.
            buf = vec![0; (needed as usize / 8).max(buf.len()) * 2];
            continue;
        }
        if s.is_err() {
            return Vec::new();
        }
        break;
    }
    let bytes = buf.len() * 8;
    let base = buf.as_ptr() as *const u8;
    let size = std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + size <= bytes {
        let p: SYSTEM_PROCESS_INFORMATION =
            unsafe { std::ptr::read_unaligned(base.add(offset).cast()) };
        let name = if p.ImageName.Buffer.is_null() {
            String::new()
        } else {
            let len = p.ImageName.Length as usize / 2;
            String::from_utf16_lossy(unsafe {
                std::slice::from_raw_parts(p.ImageName.Buffer.0, len)
            })
        };
        out.push(Proc {
            pid: p.UniqueProcessId.0 as usize as u32,
            name,
            // WorkingSetPrivateSize (Vista+) is the first field the crate calls Reserved1.
            private_ws: i64::from_le_bytes(p.Reserved1[..8].try_into().unwrap()).max(0) as u64,
            private: p.PrivatePageCount as u64,
        });
        if p.NextEntryOffset == 0 {
            break;
        }
        offset += p.NextEntryOffset as usize;
    }
    out
}
