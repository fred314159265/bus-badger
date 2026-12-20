use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Minimum free space kept untouched on the spool filesystem so continuous captures
/// never fill the user's system drive.
pub const MIN_DISK_FREE_HEADROOM_BYTES: u64 = 2 * GIB;

/// Snapshot of physical host RAM used to bound long-duration and continuous streaming captures.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostMemoryInfo {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Minimum free RAM reserved for OS, desktop shell/WebView, and post-capture summary pyramids.
pub fn min_system_free_headroom_bytes(info: HostMemoryInfo) -> u64 {
    (info.total_bytes / 10).clamp(512 * MIB, 2 * GIB)
}

/// Recommended maximum byte budget for a single streaming capture store given current host RAM.
pub fn recommended_capture_budget_bytes(info: HostMemoryInfo) -> u64 {
    let headroom = min_system_free_headroom_bytes(info);
    let after_headroom = info.available_bytes.saturating_sub(headroom);
    let pct_cap = (info.available_bytes / 4) * 3;
    let raw = after_headroom.min(pct_cap);
    if info.available_bytes >= 256 * MIB {
        raw.max(128 * MIB)
    } else {
        info.available_bytes / 2
    }
}

/// Query current physical host RAM using native OS APIs with zero extra dependencies.
pub fn host_memory_info() -> HostMemoryInfo {
    platform_host_memory_info().unwrap_or(HostMemoryInfo {
        total_bytes: 4 * GIB,
        available_bytes: 2 * GIB,
    })
}

#[cfg(target_os = "windows")]
fn platform_host_memory_info() -> Option<HostMemoryInfo> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };

    // SAFETY: `status.dw_length` is initialized to the exact struct size as required by Win32.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 || status.ull_total_phys == 0 {
        return None;
    }
    Some(HostMemoryInfo {
        total_bytes: status.ull_total_phys,
        available_bytes: status.ull_avail_phys,
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_meminfo(text: &str) -> Option<HostMemoryInfo> {
    let mut mem_total_kib: Option<u64> = None;
    let mut mem_available_kib: Option<u64> = None;
    let mut mem_free_kib: u64 = 0;
    let mut buffers_kib: u64 = 0;
    let mut cached_kib: u64 = 0;

    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let val = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok());
        let Some(kib) = val else {
            continue;
        };
        match key {
            "MemTotal" => mem_total_kib = Some(kib),
            "MemAvailable" => mem_available_kib = Some(kib),
            "MemFree" => mem_free_kib = kib,
            "Buffers" => buffers_kib = kib,
            "Cached" => cached_kib = kib,
            _ => {}
        }
    }

    let total_kib = mem_total_kib?;
    if total_kib == 0 {
        return None;
    }
    let avail_kib =
        mem_available_kib.unwrap_or(mem_free_kib.saturating_add(buffers_kib).saturating_add(cached_kib));
    Some(HostMemoryInfo {
        total_bytes: total_kib.saturating_mul(1024),
        available_bytes: avail_kib.saturating_mul(1024).min(total_kib.saturating_mul(1024)),
    })
}

#[cfg(target_os = "linux")]
fn platform_host_memory_info() -> Option<HostMemoryInfo> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_proc_meminfo(&text)
}

#[cfg(target_os = "macos")]
fn platform_host_memory_info() -> Option<HostMemoryInfo> {
    use std::ffi::{c_char, c_int, c_void};
    use std::mem::size_of;

    const HOST_VM_INFO64: c_int = 4;
    const HOST_VM_INFO64_COUNT: u32 = 38; // 152 / 4

    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    const _: () = assert!(size_of::<VmStatistics64>() == 152);

    extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> c_int;
        fn mach_host_self() -> u32;
        fn mach_task_self() -> u32;
        fn host_statistics64(
            host_priv: u32,
            flavor: c_int,
            host_info_out: *mut c_int,
            host_info_out_cnt: *mut u32,
        ) -> c_int;
        fn mach_port_deallocate(task: u32, name: u32) -> c_int;
    }

    let mut total_bytes: u64 = 0;
    let mut total_len = size_of::<u64>();
    // SAFETY: NUL-terminated static string and valid output buffer length.
    let rc_total = unsafe {
        sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut total_bytes as *mut u64).cast(),
            &mut total_len,
            std::ptr::null(),
            0,
        )
    };
    if rc_total != 0 || total_bytes == 0 {
        return None;
    }

    let mut page_size: u64 = 0;
    let mut page_len = size_of::<u64>();
    let rc_page = unsafe {
        sysctlbyname(
            c"hw.pagesize".as_ptr(),
            (&mut page_size as *mut u64).cast(),
            &mut page_len,
            std::ptr::null(),
            0,
        )
    };
    if rc_page != 0 || page_size == 0 {
        return Some(HostMemoryInfo {
            total_bytes,
            available_bytes: total_bytes / 2,
        });
    }

    let mut stats = VmStatistics64::default();
    let mut count = HOST_VM_INFO64_COUNT;
    let host = unsafe { mach_host_self() };
    let rc = unsafe {
        host_statistics64(
            host,
            HOST_VM_INFO64,
            (&mut stats as *mut VmStatistics64).cast(),
            &mut count,
        )
    };
    unsafe {
        mach_port_deallocate(mach_task_self(), host);
    }

    let available_bytes = if rc == 0 {
        let avail_pages = (stats.free_count as u64)
            .saturating_add(stats.inactive_count as u64)
            .saturating_add(stats.purgeable_count as u64);
        avail_pages.saturating_mul(page_size).min(total_bytes)
    } else {
        total_bytes / 2
    };

    Some(HostMemoryInfo {
        total_bytes,
        available_bytes,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn platform_host_memory_info() -> Option<HostMemoryInfo> {
    None
}

/// Query available free disk space (bytes available to the current user) on the filesystem
/// containing `path` (walking up to the nearest existing ancestor if `path` does not yet exist).
pub fn disk_available_bytes(path: &Path) -> Option<u64> {
    let mut current = path;
    while !current.exists() {
        current = current.parent()?;
    }
    platform_disk_available_bytes(current)
}

/// Recommended maximum byte budget for temporary disk spooling on `path`'s filesystem,
/// preserving at least [`MIN_DISK_FREE_HEADROOM_BYTES`] (2 GiB) of free disk headroom.
pub fn recommended_disk_spool_budget_bytes(path: &Path) -> u64 {
    let Some(avail) = disk_available_bytes(path) else {
        return 0;
    };
    avail.saturating_sub(MIN_DISK_FREE_HEADROOM_BYTES)
}

#[cfg(target_os = "windows")]
fn platform_disk_available_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and output pointers are valid stack locals.
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut total_free)
    };
    if ok == 0 {
        None
    } else {
        Some(free_avail)
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn platform_disk_available_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `st` is valid writable memory.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let block_size = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Some((st.f_bavail as u64).saturating_mul(block_size))
}

#[cfg(not(any(target_os = "windows", unix)))]
fn platform_disk_available_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Cooperative memory guard checked inside hardware streaming loops to stop cleanly before OOM.
#[derive(Debug, Clone)]
pub struct CaptureMemoryGuard {
    max_store_bytes: u64,
    min_system_free_bytes: u64,
    check_system_memory: bool,
    last_sys_check: Instant,
}

impl CaptureMemoryGuard {
    /// Construct a guard from an explicit store cap or dynamically from current host RAM.
    ///
    /// When `explicit_limit` is `Some(limit)`, system-wide free RAM polling is disabled so
    /// tests and explicit CLI `--max-memory-mb` caps behave deterministically.
    pub fn from_system(explicit_limit: Option<u64>) -> Self {
        if let Some(limit) = explicit_limit {
            return Self {
                max_store_bytes: limit,
                min_system_free_bytes: 0,
                check_system_memory: false,
                last_sys_check: Instant::now(),
            };
        }
        let info = host_memory_info();
        let headroom = min_system_free_headroom_bytes(info);
        Self {
            max_store_bytes: recommended_capture_budget_bytes(info),
            min_system_free_bytes: (headroom / 2).max(256 * MIB),
            check_system_memory: true,
            last_sys_check: Instant::now(),
        }
    }

    pub fn max_store_bytes(&self) -> u64 {
        self.max_store_bytes
    }

    /// Return `true` if accepting `incoming_bytes` on top of `current_store_bytes` stays within budget.
    pub fn can_accept(&mut self, current_store_bytes: u64, incoming_bytes: u64) -> bool {
        if current_store_bytes.saturating_add(incoming_bytes) > self.max_store_bytes {
            return false;
        }
        if self.check_system_memory && self.last_sys_check.elapsed() >= Duration::from_millis(500) {
            self.last_sys_check = Instant::now();
            let info = host_memory_info();
            if info.available_bytes < self.min_system_free_bytes {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_memory_info_reports_positive_values() {
        let info = host_memory_info();
        assert!(info.total_bytes > 0);
        assert!(info.available_bytes > 0);
        assert!(info.available_bytes <= info.total_bytes);
    }

    #[test]
    fn recommended_budget_respects_headroom_and_percentage_cap() {
        let small = HostMemoryInfo {
            total_bytes: 4 * GIB,
            available_bytes: 2 * GIB,
        };
        // headroom = max(512 MiB, 409 MiB) = 512 MiB; after = 1.5 GiB; 75% = 1.5 GiB
        assert_eq!(recommended_capture_budget_bytes(small), 1536 * MIB);

        let large = HostMemoryInfo {
            total_bytes: 64 * GIB,
            available_bytes: 48 * GIB,
        };
        // headroom = 2 GiB; after = 46 GiB; 75% = 36 GiB -> 36 GiB
        assert_eq!(recommended_capture_budget_bytes(large), 36 * GIB);

        let tight = HostMemoryInfo {
            total_bytes: 16 * GIB,
            available_bytes: 600 * MIB,
        };
        // headroom = 1.6 GiB; after = 0; clamped to 128 MiB floor since avail >= 256 MiB
        assert_eq!(recommended_capture_budget_bytes(tight), 128 * MIB);

        let critical = HostMemoryInfo {
            total_bytes: 16 * GIB,
            available_bytes: 200 * MIB,
        };
        assert_eq!(recommended_capture_budget_bytes(critical), 100 * MIB);
    }

    #[test]
    fn capture_memory_guard_enforces_explicit_limit_deterministically() {
        let mut guard = CaptureMemoryGuard::from_system(Some(1024));
        assert_eq!(guard.max_store_bytes(), 1024);
        assert!(guard.can_accept(0, 512));
        assert!(guard.can_accept(512, 512));
        assert!(!guard.can_accept(512, 513));
        assert!(!guard.can_accept(1024, 1));
    }

    #[test]
    fn parse_proc_meminfo_uses_available_or_falls_back() {
        let with_avail = "\
MemTotal:       16384000 kB
MemFree:         2048000 kB
MemAvailable:    8192000 kB
Buffers:          512000 kB
Cached:          4096000 kB
";
        let info = parse_proc_meminfo(with_avail).unwrap();
        assert_eq!(info.total_bytes, 16_384_000 * 1024);
        assert_eq!(info.available_bytes, 8_192_000 * 1024);

        let legacy = "\
MemTotal:        4096000 kB
MemFree:         1024000 kB
Buffers:          256000 kB
Cached:           512000 kB
";
        let info2 = parse_proc_meminfo(legacy).unwrap();
        assert_eq!(info2.total_bytes, 4_096_000 * 1024);
        assert_eq!(info2.available_bytes, (1_024_000 + 256_000 + 512_000) * 1024);
    }

    #[test]
    fn disk_available_bytes_reports_positive_space_for_temp_dir() {
        let dir = std::env::temp_dir();
        let avail = disk_available_bytes(&dir).expect("temp_dir free space should be queryable");
        assert!(avail > 0);
        // Non-existent nested child walks up to existing temp_dir ancestor cleanly.
        let missing = dir.join("bus-badger-nonexistent-subdir-check-12345");
        let avail_child = disk_available_bytes(&missing).expect("ancestor lookup should succeed");
        assert!(avail_child > 0);
    }
}
