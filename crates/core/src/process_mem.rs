//! Memory held by this operating-system process.

/// `footprint_bytes` is the memory the process uniquely holds.
/// `resident_bytes` also counts the executable mapped into the process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    pub footprint_bytes: u64,
    pub resident_bytes: u64,
}

pub fn process_memory() -> ProcessMemory {
    #[cfg(target_os = "macos")]
    {
        macos_memory()
    }
    #[cfg(target_os = "linux")]
    {
        linux_memory()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        ProcessMemory::default()
    }
}

#[cfg(target_os = "macos")]
fn macos_memory() -> ProcessMemory {
    #[repr(C)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
    }

    unsafe extern "C" {
        fn mach_task_self() -> u32;
        fn task_info(task: u32, flavor: u32, info: *mut std::ffi::c_void, count: *mut u32) -> i32;
    }

    unsafe {
        let mut info = std::mem::zeroed::<TaskVmInfo>();
        let mut count = (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<u32>()) as u32;
        let rc = task_info(
            mach_task_self(),
            22,
            (&mut info as *mut TaskVmInfo).cast(),
            &mut count,
        );
        if rc != 0 || info.resident_size == 0 {
            return ProcessMemory::default();
        }
        ProcessMemory {
            resident_bytes: info.resident_size,
            footprint_bytes: if info.phys_footprint == 0 {
                info.resident_size
            } else {
                info.phys_footprint
            },
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_memory() -> ProcessMemory {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let resident = kb(&text, "VmRSS:");
    let anon = kb(&text, "RssAnon:");
    ProcessMemory {
        resident_bytes: resident,
        footprint_bytes: if anon == 0 { resident } else { anon },
    }
}

#[cfg(target_os = "linux")]
fn kb(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            let rest = line.strip_prefix(key)?.trim();
            let n = rest.split_whitespace().next()?;
            Some(n.parse::<u64>().ok()? * 1024)
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_reports_memory() {
        let mem = process_memory();
        assert!(mem.resident_bytes > 0, "{mem:?}");
        assert!(mem.footprint_bytes > 0, "{mem:?}");
    }
}
