//! Lightweight host resource snapshot (`GET /v1/system/resources`, docs/PROTOCOL.md §7.17).
//!
//! Reads CPU usage, physical memory, mounted disk space and (when the NVIDIA driver's
//! `nvml.dll` / `libnvidia-ml.so.1` is present) GPU utilization / VRAM via in-process native
//! calls, with a short 2-second cache so polling never hammers the OS or spawns subprocesses.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

const CACHE_TTL: Duration = Duration::from_secs(2);
const MAX_DISKS: usize = 4;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DiskResource {
    pub name: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GpuResource {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utilization_percent: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<i32>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemResources {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    pub cpu_cores: u32,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub disks: Vec<DiskResource>,
    pub gpus: Vec<GpuResource>,
    pub sampled_at_ms: i64,
}

static CACHE: OnceLock<Mutex<Option<(Instant, SystemResources)>>> = OnceLock::new();

/// Sample (or return a cached ≤ 2 s) host resource snapshot.
pub fn sample_resources() -> SystemResources {
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cache.lock() {
        if let Some((at, ref snap)) = *g {
            if at.elapsed() < CACHE_TTL {
                return snap.clone();
            }
        }
    }
    let snap = collect_uncached();
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), snap.clone()));
    }
    snap
}

fn collect_uncached() -> SystemResources {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let cpu_percent = sample_cpu_percent();
    let (memory_used_bytes, memory_total_bytes) = sample_memory();
    let disks = sample_disks();
    let gpus = sample_nvidia_gpus();
    SystemResources {
        cpu_percent,
        cpu_cores,
        memory_used_bytes,
        memory_total_bytes,
        disks,
        gpus,
        sampled_at_ms: crate::util::now_ms(),
    }
}

// ---- Windows -----------------------------------------------------------------------------------

#[cfg(windows)]
fn sample_cpu_percent() -> Option<f32> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    fn ft_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }
    fn read_times() -> Option<(u64, u64, u64)> {
        let mut idle = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: passing valid pointers to GetSystemTimes.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        Some((ft_u64(idle), ft_u64(kernel), ft_u64(user)))
    }

    static PREV: OnceLock<Mutex<Option<(u64, u64, u64)>>> = OnceLock::new();
    let prev_lock = PREV.get_or_init(|| Mutex::new(None));
    let mut prev = prev_lock.lock().ok()?;
    let before = match *prev {
        Some(p) => p,
        None => {
            let t0 = read_times()?;
            std::thread::sleep(Duration::from_millis(80));
            t0
        }
    };
    let after = read_times()?;
    *prev = Some(after);
    let idle = after.0.saturating_sub(before.0);
    // On Windows kernel time includes idle time.
    let total = after
        .1
        .saturating_sub(before.1)
        .saturating_add(after.2.saturating_sub(before.2));
    if total == 0 {
        return Some(0.0);
    }
    let busy = total.saturating_sub(idle);
    let pct = (busy as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32;
    Some((pct * 10.0).round() / 10.0)
}

#[cfg(windows)]
fn sample_memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid initialized MEMORYSTATUSEX with dwLength set.
    let ok = unsafe { GlobalMemoryStatusEx(&mut ms) };
    if ok == 0 {
        return (0, 0);
    }
    let total = ms.ullTotalPhys;
    let used = total.saturating_sub(ms.ullAvailPhys);
    (used, total)
}

#[cfg(windows)]
fn sample_disks() -> Vec<DiskResource> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW};
    const DRIVE_FIXED: u32 = 3;

    let mut out = Vec::new();
    for letter in b'C'..=b'Z' {
        if out.len() >= MAX_DISKS {
            break;
        }
        let root = format!("{}:\\", letter as char);
        let wide: Vec<u16> = std::ffi::OsStr::new(&root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: null-terminated UTF-16 path.
        let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
        if kind != DRIVE_FIXED {
            continue;
        }
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        // SAFETY: valid pointers & null-terminated UTF-16 root path.
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut total_free)
        };
        if ok != 0 && total > 0 {
            out.push(DiskResource {
                name: format!("{}:", letter as char),
                used_bytes: total.saturating_sub(total_free),
                total_bytes: total,
            });
        }
    }
    out
}

// ---- Linux -------------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn sample_cpu_percent() -> Option<f32> {
    fn read_stat() -> Option<(u64, u64)> {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let line = text.lines().next()?;
        let nums: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|p| p.parse().ok())
            .collect();
        if nums.len() < 4 {
            return None;
        }
        let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
        let total: u64 = nums.iter().copied().sum();
        Some((idle, total))
    }

    static PREV: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();
    let prev_lock = PREV.get_or_init(|| Mutex::new(None));
    let mut prev = prev_lock.lock().ok()?;
    let before = match *prev {
        Some(p) => p,
        None => {
            let t0 = read_stat()?;
            std::thread::sleep(Duration::from_millis(80));
            t0
        }
    };
    let after = read_stat()?;
    *prev = Some(after);
    let idle = after.0.saturating_sub(before.0);
    let total = after.1.saturating_sub(before.1);
    if total == 0 {
        return Some(0.0);
    }
    let busy = total.saturating_sub(idle);
    let pct = (busy as f64 / total as f64 * 100.0).clamp(0.0, 100.0) as f32;
    Some((pct * 10.0).round() / 10.0)
}

#[cfg(target_os = "linux")]
fn sample_memory() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total_kib = 0u64;
    let mut avail_kib = None;
    let mut free_kib = 0u64;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal:" => total_kib = val,
            "MemAvailable:" => avail_kib = Some(val),
            "MemFree:" => free_kib = val,
            _ => {}
        }
    }
    let total = total_kib.saturating_mul(1024);
    let avail = avail_kib.unwrap_or(free_kib).saturating_mul(1024);
    (total.saturating_sub(avail), total)
}

#[cfg(target_os = "linux")]
fn sample_disks() -> Vec<DiskResource> {
    sample_unix_disks()
}

// ---- macOS & other Unix ------------------------------------------------------------------------

#[cfg(all(unix, not(target_os = "linux")))]
fn sample_cpu_percent() -> Option<f32> {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "%cpu"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let sum: f64 = String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .sum();
    let pct = (sum / cores).clamp(0.0, 100.0) as f32;
    Some((pct * 10.0).round() / 10.0)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn sample_memory() -> (u64, u64) {
    let total = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0);
    if total == 0 {
        return (0, 0);
    }
    let vm = std::process::Command::new("vm_stat")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut page_size = 4096u64;
    let mut active = 0u64;
    let mut wired = 0u64;
    let mut compressed = 0u64;
    for line in vm.lines() {
        if let Some(rest) = line.split("page size of ").nth(1) {
            if let Some(ps) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                page_size = ps;
            }
        } else if let Some((k, v)) = line.split_once(':') {
            let n = v.trim().trim_end_matches('.').parse::<u64>().unwrap_or(0);
            match k.trim() {
                "Pages active" => active = n,
                "Pages wired down" => wired = n,
                "Pages occupied by compressor" => compressed = n,
                _ => {}
            }
        }
    }
    let used = (active + wired + compressed)
        .saturating_mul(page_size)
        .min(total);
    (used, total)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn sample_disks() -> Vec<DiskResource> {
    sample_unix_disks()
}

#[cfg(unix)]
fn sample_unix_disks() -> Vec<DiskResource> {
    use std::ffi::CString;
    let mut out = Vec::new();
    let mut seen_fsid = Vec::new();
    let mut candidates = vec![("/".to_string(), "/".to_string())];
    if let Some(home) = dirs::home_dir() {
        if let Some(s) = home.to_str() {
            if s != "/" {
                candidates.push(("Home".to_string(), s.to_string()));
            }
        }
    }
    for (label, path) in candidates {
        if out.len() >= MAX_DISKS {
            break;
        }
        let Ok(cpath) = CString::new(path) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid C string and statvfs pointer.
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
            continue;
        }
        let fsid = st.f_fsid as u64;
        if fsid != 0 && seen_fsid.contains(&fsid) {
            continue;
        }
        seen_fsid.push(fsid);
        let frsize = if st.f_frsize > 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        let total = (st.f_blocks as u64).saturating_mul(frsize);
        let free = (st.f_bfree as u64).saturating_mul(frsize);
        if total > 0 {
            out.push(DiskResource {
                name: label,
                used_bytes: total.saturating_sub(free),
                total_bytes: total,
            });
        }
    }
    out
}

// ---- NVIDIA GPU via native NVML library (zero subprocesses, lazy OnceLock) ---------------------

#[cfg(any(windows, target_os = "linux"))]
mod nvml {
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::OnceLock;

    use super::GpuResource;

    const NVML_SUCCESS: u32 = 0;
    const NVML_TEMPERATURE_GPU: u32 = 0;
    const NVML_DEVICE_NAME_BUF: usize = 96;
    const MAX_GPUS: u32 = 8;

    #[repr(C)]
    struct NvmlMemory {
        total: u64,
        free: u64,
        used: u64,
    }

    #[repr(C)]
    struct NvmlUtilization {
        gpu: u32,
        memory: u32,
    }

    type FnInit = unsafe extern "C" fn() -> u32;
    type FnDeviceGetCount = unsafe extern "C" fn(*mut u32) -> u32;
    type FnDeviceGetHandle = unsafe extern "C" fn(u32, *mut *mut c_void) -> u32;
    type FnDeviceGetName = unsafe extern "C" fn(*mut c_void, *mut c_char, u32) -> u32;
    type FnDeviceGetUtilization = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> u32;
    type FnDeviceGetMemoryInfo = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> u32;
    type FnDeviceGetTemperature = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> u32;

    struct NvmlApi {
        device_get_count: FnDeviceGetCount,
        device_get_handle: FnDeviceGetHandle,
        device_get_name: FnDeviceGetName,
        device_get_utilization: FnDeviceGetUtilization,
        device_get_memory_info: FnDeviceGetMemoryInfo,
        device_get_temperature: FnDeviceGetTemperature,
    }

    // SAFETY: NVML function pointers are immutable process-wide code addresses and NVML
    // device query functions are documented thread-safe after `nvmlInit_v2`.
    unsafe impl Send for NvmlApi {}
    unsafe impl Sync for NvmlApi {}

    #[cfg(windows)]
    unsafe fn load_nvml() -> Option<NvmlApi> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        fn load_lib(path: &str) -> *mut c_void {
            let wide: Vec<u16> = std::ffi::OsStr::new(path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            unsafe { LoadLibraryW(wide.as_ptr()) }
        }

        let mut module = load_lib("nvml.dll");
        if module.is_null() {
            if let Ok(pf) = std::env::var("ProgramFiles") {
                module = load_lib(&format!(r"{pf}\NVIDIA Corporation\NVSMI\nvml.dll"));
            }
        }
        if module.is_null() {
            return None;
        }

        let sym = |name: &[u8]| -> Option<*const c_void> {
            // `name` is NUL-terminated ASCII.
            let ptr = unsafe { GetProcAddress(module, name.as_ptr()) }?;
            Some(ptr as *const c_void)
        };

        let init = std::mem::transmute::<*const c_void, FnInit>(
            sym(b"nvmlInit_v2\0").or_else(|| sym(b"nvmlInit\0"))?,
        );
        if init() != NVML_SUCCESS {
            return None;
        }

        Some(NvmlApi {
            device_get_count: std::mem::transmute::<*const c_void, FnDeviceGetCount>(
                sym(b"nvmlDeviceGetCount_v2\0").or_else(|| sym(b"nvmlDeviceGetCount\0"))?,
            ),
            device_get_handle: std::mem::transmute::<*const c_void, FnDeviceGetHandle>(
                sym(b"nvmlDeviceGetHandleByIndex_v2\0")
                    .or_else(|| sym(b"nvmlDeviceGetHandleByIndex\0"))?,
            ),
            device_get_name: std::mem::transmute::<*const c_void, FnDeviceGetName>(sym(
                b"nvmlDeviceGetName\0",
            )?),
            device_get_utilization: std::mem::transmute::<*const c_void, FnDeviceGetUtilization>(
                sym(b"nvmlDeviceGetUtilizationRates\0")?,
            ),
            device_get_memory_info: std::mem::transmute::<*const c_void, FnDeviceGetMemoryInfo>(
                sym(b"nvmlDeviceGetMemoryInfo\0")?,
            ),
            device_get_temperature: std::mem::transmute::<*const c_void, FnDeviceGetTemperature>(
                sym(b"nvmlDeviceGetTemperature\0")?,
            ),
        })
    }

    #[cfg(target_os = "linux")]
    unsafe fn load_nvml() -> Option<NvmlApi> {
        let lib = libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY);
        if lib.is_null() {
            return None;
        }

        let sym = |name: &CStr| -> Option<*mut c_void> {
            let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
            if ptr.is_null() {
                None
            } else {
                Some(ptr)
            }
        };

        let init = std::mem::transmute::<*mut c_void, FnInit>(
            sym(c"nvmlInit_v2").or_else(|| sym(c"nvmlInit"))?,
        );
        if init() != NVML_SUCCESS {
            return None;
        }

        Some(NvmlApi {
            device_get_count: std::mem::transmute::<*mut c_void, FnDeviceGetCount>(
                sym(c"nvmlDeviceGetCount_v2").or_else(|| sym(c"nvmlDeviceGetCount"))?,
            ),
            device_get_handle: std::mem::transmute::<*mut c_void, FnDeviceGetHandle>(
                sym(c"nvmlDeviceGetHandleByIndex_v2")
                    .or_else(|| sym(c"nvmlDeviceGetHandleByIndex"))?,
            ),
            device_get_name: std::mem::transmute::<*mut c_void, FnDeviceGetName>(sym(
                c"nvmlDeviceGetName",
            )?),
            device_get_utilization: std::mem::transmute::<*mut c_void, FnDeviceGetUtilization>(
                sym(c"nvmlDeviceGetUtilizationRates")?,
            ),
            device_get_memory_info: std::mem::transmute::<*mut c_void, FnDeviceGetMemoryInfo>(sym(
                c"nvmlDeviceGetMemoryInfo",
            )?),
            device_get_temperature: std::mem::transmute::<*mut c_void, FnDeviceGetTemperature>(
                sym(c"nvmlDeviceGetTemperature")?,
            ),
        })
    }

    pub fn sample() -> Vec<GpuResource> {
        static API: OnceLock<Option<NvmlApi>> = OnceLock::new();
        let Some(api) = API.get_or_init(|| unsafe { load_nvml() }).as_ref() else {
            return Vec::new();
        };

        let mut count = 0u32;
        // SAFETY: valid out-pointer to initialized NVML API.
        if unsafe { (api.device_get_count)(&mut count) } != NVML_SUCCESS || count == 0 {
            return Vec::new();
        }

        let mut gpus = Vec::new();
        for idx in 0..count.min(MAX_GPUS) {
            let mut handle: *mut c_void = std::ptr::null_mut();
            if unsafe { (api.device_get_handle)(idx, &mut handle) } != NVML_SUCCESS
                || handle.is_null()
            {
                continue;
            }

            let mut name_buf = [0 as c_char; NVML_DEVICE_NAME_BUF];
            let name = if unsafe {
                (api.device_get_name)(handle, name_buf.as_mut_ptr(), NVML_DEVICE_NAME_BUF as u32)
            } == NVML_SUCCESS
            {
                // Ensure NUL termination even on malformed driver strings.
                name_buf[NVML_DEVICE_NAME_BUF - 1] = 0;
                unsafe { CStr::from_ptr(name_buf.as_ptr()) }
                    .to_string_lossy()
                    .trim()
                    .to_string()
            } else {
                format!("GPU {idx}")
            };

            let mut util = NvmlUtilization { gpu: 0, memory: 0 };
            let utilization_percent =
                if unsafe { (api.device_get_utilization)(handle, &mut util) } == NVML_SUCCESS {
                    Some((util.gpu as f32).clamp(0.0, 100.0))
                } else {
                    None
                };

            let mut mem = NvmlMemory {
                total: 0,
                free: 0,
                used: 0,
            };
            let (memory_used_bytes, memory_total_bytes) =
                if unsafe { (api.device_get_memory_info)(handle, &mut mem) } == NVML_SUCCESS
                    && mem.total > 0
                {
                    (Some(mem.used), Some(mem.total))
                } else {
                    (None, None)
                };

            let mut temp = 0u32;
            let temperature_c =
                if unsafe { (api.device_get_temperature)(handle, NVML_TEMPERATURE_GPU, &mut temp) }
                    == NVML_SUCCESS
                {
                    Some(temp as i32)
                } else {
                    None
                };

            gpus.push(GpuResource {
                name,
                utilization_percent,
                memory_used_bytes,
                memory_total_bytes,
                temperature_c,
            });
        }
        gpus
    }
}

fn sample_nvidia_gpus() -> Vec<GpuResource> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        nvml::sample()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_resources_returns_sane_host_metrics() {
        let r = sample_resources();
        assert!(r.cpu_cores >= 1);
        assert!(r.memory_total_bytes > 0);
        assert!(r.memory_used_bytes <= r.memory_total_bytes);
        assert!(r.sampled_at_ms > 0);
        if let Some(cpu) = r.cpu_percent {
            assert!((0.0..=100.0).contains(&cpu));
        }
        for gpu in &r.gpus {
            assert!(!gpu.name.is_empty());
            if let Some(u) = gpu.utilization_percent {
                assert!((0.0..=100.0).contains(&u));
            }
            if let (Some(used), Some(total)) = (gpu.memory_used_bytes, gpu.memory_total_bytes) {
                assert!(total > 0);
                assert!(used <= total);
            }
        }
    }

    #[test]
    fn fixture_matches_system_resources_shape() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../protocol/fixtures");
        let expected: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("system_resources.json")).unwrap(),
        )
        .unwrap();
        let r = SystemResources {
            cpu_percent: Some(24.5),
            cpu_cores: 16,
            memory_used_bytes: 12_884_901_888,
            memory_total_bytes: 34_359_738_368,
            disks: vec![DiskResource {
                name: "C:".into(),
                used_bytes: 180_000_000_000,
                total_bytes: 500_000_000_000,
            }],
            gpus: vec![GpuResource {
                name: "NVIDIA GeForce RTX 4090".into(),
                utilization_percent: Some(35.0),
                memory_used_bytes: Some(6_442_450_944),
                memory_total_bytes: Some(25_769_803_776),
                temperature_c: Some(52),
            }],
            sampled_at_ms: 1_764_760_000_000,
        };
        assert_eq!(serde_json::to_value(r).unwrap(), expected);
    }
}
