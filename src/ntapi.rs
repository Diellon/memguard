use std::ffi::c_void;
use windows::core::s;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

const SYSTEM_FILECACHE_INFORMATION: u32 = 0x15;
const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 0x50;
const SYSTEM_REGISTRY_RECONCILIATION: u32 = 0x9B;
const SYSTEM_COMBINE_PHYSICAL_MEMORY: u32 = 0x82;

pub const MEM_EMPTY_WORKING_SETS: u32 = 1;
pub const MEM_FLUSH_MODIFIED_LIST: u32 = 3;
pub const MEM_PURGE_STANDBY_LIST: u32 = 4;
pub const MEM_PURGE_LOW_PRIORITY_STANDBY: u32 = 5;

type NtSetSysInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32) -> i32;
type NtSetTimerResFn = unsafe extern "system" fn(u32, u8, *mut u32) -> i32;

pub struct NtApi {
    nt_set_sys_info: NtSetSysInfoFn,
    nt_set_timer_res: NtSetTimerResFn,
}

unsafe impl Send for NtApi {}
unsafe impl Sync for NtApi {}

impl NtApi {
    pub fn load() -> Option<Self> {
        unsafe {
            let h = GetModuleHandleA(s!("ntdll.dll")).ok()?;
            Some(Self {
                nt_set_sys_info: std::mem::transmute(
                    GetProcAddress(h, s!("NtSetSystemInformation"))?,
                ),
                nt_set_timer_res: std::mem::transmute(
                    GetProcAddress(h, s!("NtSetTimerResolution"))?,
                ),
            })
        }
    }

    pub fn memory_command(&self, cmd: u32) -> bool {
        let mut c = cmd;
        unsafe {
            (self.nt_set_sys_info)(
                SYSTEM_MEMORY_LIST_INFORMATION,
                &mut c as *mut u32 as *mut c_void,
                4,
            ) >= 0
        }
    }

    pub fn flush_file_cache(&self) -> bool {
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
        info.min_working_set = usize::MAX;
        info.max_working_set = usize::MAX;
        unsafe {
            (self.nt_set_sys_info)(
                SYSTEM_FILECACHE_INFORMATION,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<Info>() as u32,
            ) >= 0
        }
    }

    pub fn flush_registry_cache(&self) -> bool {
        unsafe {
            (self.nt_set_sys_info)(SYSTEM_REGISTRY_RECONCILIATION, std::ptr::null_mut(), 0) >= 0
        }
    }

    pub fn combine_memory_lists(&self) -> bool {
        let mut info: [usize; 2] = [0; 2]; // handle + pages_combined
        unsafe {
            (self.nt_set_sys_info)(
                SYSTEM_COMBINE_PHYSICAL_MEMORY,
                info.as_mut_ptr() as *mut c_void,
                std::mem::size_of_val(&info) as u32,
            ) >= 0
        }
    }

    pub fn set_timer_resolution(&self, desired_100ns: u32, enable: bool) -> Result<u32, i32> {
        let mut actual: u32 = 0;
        let s = unsafe { (self.nt_set_timer_res)(desired_100ns, enable as u8, &mut actual) };
        if s >= 0 { Ok(actual) } else { Err(s) }
    }
}
