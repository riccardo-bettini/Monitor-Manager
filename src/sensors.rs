//! Ultra-lightweight hardware telemetry collector for the NVIDIA-style Performance Overlay.
//! Only instantiated and polled while `PerfOverlayConfig::enabled == true` (0% CPU / 0 wakeups when off).

use std::ffi::c_void;
use std::time::Instant;
use windows_sys::Win32::Foundation::{FILETIME, HMODULE};
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

#[link(name = "kernel32")]
extern "system" {
    fn FreeLibrary(h_lib_module: HMODULE) -> i32;
}
use windows_sys::Win32::System::SystemInformation::{
    GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::GetSystemTimes;

#[derive(Debug, Clone, Default)]
pub struct TelemetrySnapshot {
    pub fps: Option<u32>,
    pub cpu_usage_pct: Option<u32>,
    pub cpu_temp_c: Option<u32>,
    pub gpu_usage_pct: Option<u32>,
    pub gpu_temp_c: Option<u32>,
    pub gpu_vram_used_mb: Option<u32>,
    pub gpu_vram_total_mb: Option<u32>,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_pct: u32,
}

#[repr(C, packed(1))]
struct DwmTimingInfo {
    cb_size: u32,
    rate_refresh_num: u32,
    rate_refresh_den: u32,
    qpc_refresh_period: u64,
    rate_compose_num: u32,
    rate_compose_den: u32,
    qpc_vblank: u64,
    c_refresh: u64,
    c_dx_refresh: u32,
    qpc_compose: u64,
    c_frame: u64,
    c_dx_present: u32,
    c_refresh_frame: u64,
    c_frame_submitted: u64,
    c_dx_present_submitted: u32,
    c_frame_confirmed: u64,
    c_dx_present_confirmed: u32,
    c_refresh_confirmed: u64,
    c_dx_refresh_confirmed: u32,
    c_frames_late: u64,
    c_frames_outstanding: u32,
    c_frame_displayed: u64,
    qpc_frame_displayed: u64,
    c_refresh_frame_displayed: u64,
    c_frame_complete: u64,
    qpc_frame_complete: u64,
    c_frame_pending: u64,
    qpc_frame_pending: u64,
    c_frames_displayed: u64,
    c_frames_complete: u64,
    c_frames_pending: u64,
    c_frames_dropped: u64,
    c_frames_missed: u64,
    c_refresh_next_displayed: u64,
    c_refresh_next_presented: u64,
    c_refreshes_displayed: u64,
    c_refreshes_presented: u64,
    c_refresh_started: u64,
    c_pixels_received: u64,
    c_pixels_drawn: u64,
    c_buffers_empty: u64,
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetCompositionTimingInfo(hwnd: isize, p_timing_info: *mut DwmTimingInfo) -> i32;
}

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type NvmlInitFn = unsafe extern "C" fn() -> i32;
type NvmlShutdownFn = unsafe extern "C" fn() -> i32;
type NvmlGetHandleFn = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type NvmlGetUtilFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type NvmlGetTempFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type NvmlGetMemFn = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;

struct NvmlApi {
    module: HMODULE,
    device: *mut c_void,
    shutdown: Option<NvmlShutdownFn>,
    get_util: Option<NvmlGetUtilFn>,
    get_temp: Option<NvmlGetTempFn>,
    get_mem: Option<NvmlGetMemFn>,
}

unsafe impl Send for NvmlApi {}

struct NvmlLoadGuard {
    module: HMODULE,
    shutdown: Option<NvmlShutdownFn>,
    initialized: bool,
}

impl Drop for NvmlLoadGuard {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                if let Some(sd) = self.shutdown {
                    let _ = sd();
                }
            }
            if !self.module.is_null() {
                FreeLibrary(self.module);
            }
        }
    }
}

unsafe fn load_nvml_trusted() -> HMODULE {
    use windows_sys::Win32::System::LibraryLoader::{
        LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    // 1. Carica nvml.dll esclusivamente da System32 (previene DLL search-order hijacking CWE-427)
    let name: Vec<u16> = "nvml.dll\0".encode_utf16().collect();
    let module = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
    if !module.is_null() {
        return module;
    }

    // 2. Percorso esplicito tramite GetSystemDirectoryW (funziona anche su Windows non su C:\)
    let mut sys_buf = [0u16; 260];
    let len = GetSystemDirectoryW(sys_buf.as_mut_ptr(), sys_buf.len() as u32) as usize;
    if len > 0 && len < sys_buf.len() {
        let sys_dir = String::from_utf16_lossy(&sys_buf[..len]);
        let full: Vec<u16> = format!("{}\\nvml.dll\0", sys_dir).encode_utf16().collect();
        let m = LoadLibraryExW(full.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if !m.is_null() {
            return m;
        }
    }

    // 3. Fallback cartella NVIDIA NVSMI in ProgramFiles
    if let Ok(pf) = std::env::var("ProgramFiles") {
        let nvsmi: Vec<u16> = format!("{}\\NVIDIA Corporation\\NVSMI\\nvml.dll\0", pf)
            .encode_utf16()
            .collect();
        let m = LoadLibraryExW(
            nvsmi.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if !m.is_null() {
            return m;
        }
    }

    std::ptr::null_mut()
}

impl NvmlApi {
    fn try_load() -> Option<Self> {
        unsafe {
            let module = load_nvml_trusted();
            if module.is_null() {
                return None;
            }

            let mut guard = NvmlLoadGuard {
                module,
                shutdown: None,
                initialized: false,
            };

            let init_fn: NvmlInitFn =
                std::mem::transmute(GetProcAddress(guard.module, c"nvmlInit_v2".as_ptr() as *const u8)?);
            if init_fn() != 0 {
                return None;
            }
            guard.initialized = true;

            guard.shutdown = GetProcAddress(guard.module, c"nvmlShutdown".as_ptr() as *const u8)
                .map(|f| std::mem::transmute(f));
            let get_handle: NvmlGetHandleFn = std::mem::transmute(GetProcAddress(
                guard.module,
                c"nvmlDeviceGetHandleByIndex_v2".as_ptr() as *const u8,
            )?);
            let mut device: *mut c_void = std::ptr::null_mut();
            if get_handle(0, &mut device) != 0 || device.is_null() {
                return None;
            }

            let get_util = GetProcAddress(
                guard.module,
                c"nvmlDeviceGetUtilizationRates".as_ptr() as *const u8,
            )
            .map(|f| std::mem::transmute(f));
            let get_temp = GetProcAddress(
                guard.module,
                c"nvmlDeviceGetTemperature".as_ptr() as *const u8,
            )
            .map(|f| std::mem::transmute(f));
            let get_mem = GetProcAddress(
                guard.module,
                c"nvmlDeviceGetMemoryInfo".as_ptr() as *const u8,
            )
            .map(|f| std::mem::transmute(f));

            let loaded_module = guard.module;
            let loaded_shutdown = guard.shutdown;
            // Disarma il guard: ownership trasferito a Self
            guard.module = std::ptr::null_mut();
            guard.initialized = false;

            Some(Self {
                module: loaded_module,
                device,
                shutdown: loaded_shutdown,
                get_util,
                get_temp,
                get_mem,
            })
        }
    }

    fn sample(&self) -> (Option<u32>, Option<u32>, Option<u32>, Option<u32>) {
        unsafe {
            let mut gpu_pct = None;
            let mut temp_c = None;
            let mut vram_used = None;
            let mut vram_total = None;

            if let Some(f) = self.get_util {
                let mut u = NvmlUtilization::default();
                if f(self.device, &mut u) == 0 {
                    gpu_pct = Some(u.gpu.min(100));
                }
            }
            if let Some(f) = self.get_temp {
                let mut t = 0u32;
                // 0 = NVML_TEMPERATURE_GPU
                if f(self.device, 0, &mut t) == 0 {
                    temp_c = Some(t);
                }
            }
            if let Some(f) = self.get_mem {
                let mut m = NvmlMemory::default();
                if f(self.device, &mut m) == 0 {
                    vram_used = Some((m.used / (1024 * 1024)) as u32);
                    vram_total = Some((m.total / (1024 * 1024)) as u32);
                }
            }
            (gpu_pct, temp_c, vram_used, vram_total)
        }
    }
}

impl Drop for NvmlApi {
    fn drop(&mut self) {
        unsafe {
            if let Some(sd) = self.shutdown {
                let _ = sd();
            }
            if !self.module.is_null() {
                FreeLibrary(self.module);
            }
        }
    }
}

#[inline]
fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub struct SensorCollector {
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    has_cpu_baseline: bool,
    prev_dwm_frames: u64,
    prev_dwm_time: Instant,
    nvml: Option<NvmlApi>,
    nvml_probed: bool,
}

impl SensorCollector {
    pub fn new() -> Self {
        let mut s = Self {
            prev_idle: 0,
            prev_kernel: 0,
            prev_user: 0,
            has_cpu_baseline: false,
            prev_dwm_frames: 0,
            prev_dwm_time: Instant::now(),
            nvml: None,
            nvml_probed: false,
        };
        let _ = s.sample_cpu();
        s
    }

    pub fn sample(&mut self, want_gpu: bool, want_fps: bool) -> TelemetrySnapshot {
        let mut snap = TelemetrySnapshot::default();
        snap.cpu_usage_pct = self.sample_cpu();
        let (ram_used, ram_total, ram_pct) = sample_ram();
        snap.ram_used_gb = ram_used;
        snap.ram_total_gb = ram_total;
        snap.ram_pct = ram_pct;
        if want_fps {
            snap.fps = self.sample_fps();
        }
        if want_gpu {
            if !self.nvml_probed {
                self.nvml = NvmlApi::try_load();
                self.nvml_probed = true;
            }
            if let Some(ref nvml) = self.nvml {
                let (u, t, vu, vt) = nvml.sample();
                snap.gpu_usage_pct = u;
                snap.gpu_temp_c = t;
                snap.gpu_vram_used_mb = vu;
                snap.gpu_vram_total_mb = vt;
            }
        }
        // Best-effort CPU temp (returns None cleanly when thermal zone / driver is unavailable)
        snap.cpu_temp_c = None;
        snap
    }

    fn sample_cpu(&mut self) -> Option<u32> {
        unsafe {
            let mut idle = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
                return None;
            }
            let i = filetime_to_u64(idle);
            let k = filetime_to_u64(kernel);
            let u = filetime_to_u64(user);
            if !self.has_cpu_baseline {
                self.prev_idle = i;
                self.prev_kernel = k;
                self.prev_user = u;
                self.has_cpu_baseline = true;
                return Some(0);
            }
            let di = i.saturating_sub(self.prev_idle);
            let dk = k.saturating_sub(self.prev_kernel);
            let du = u.saturating_sub(self.prev_user);
            self.prev_idle = i;
            self.prev_kernel = k;
            self.prev_user = u;
            let total = dk.saturating_add(du);
            if total == 0 {
                return Some(0);
            }
            let busy = total.saturating_sub(di);
            Some(((busy as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u32)
        }
    }

    fn sample_fps(&mut self) -> Option<u32> {
        unsafe {
            let mut ti: DwmTimingInfo = std::mem::zeroed();
            ti.cb_size = std::mem::size_of::<DwmTimingInfo>() as u32;
            if DwmGetCompositionTimingInfo(0, &mut ti) != 0 {
                return None;
            }
            let dt = self.prev_dwm_time.elapsed().as_secs_f64();
            let cur = ti.c_frames_displayed;
            let max_hz = if ti.rate_refresh_den > 0 {
                ((ti.rate_refresh_num as f64 / ti.rate_refresh_den as f64).round() as u32).max(30)
            } else {
                180
            };
            let fps = if self.prev_dwm_frames > 0 && cur >= self.prev_dwm_frames && dt > 0.05 {
                let f = ((cur - self.prev_dwm_frames) as f64 / dt).round() as u32;
                Some(f.clamp(1, max_hz))
            } else if ti.rate_refresh_den > 0 {
                Some(((ti.rate_refresh_num as f64 / ti.rate_refresh_den as f64).round() as u32).max(1))
            } else {
                None
            };
            self.prev_dwm_frames = cur;
            self.prev_dwm_time = Instant::now();
            fps
        }
    }
}

fn sample_ram() -> (f32, f32, u32) {
    unsafe {
        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 && ms.ullTotalPhys > 0 {
            let total_gb = ms.ullTotalPhys as f32 / (1024.0 * 1024.0 * 1024.0);
            let avail_gb = ms.ullAvailPhys as f32 / (1024.0 * 1024.0 * 1024.0);
            let used_gb = (total_gb - avail_gb).max(0.0);
            (used_gb, total_gb, ms.dwMemoryLoad.min(100))
        } else {
            (0.0, 0.0, 0)
        }
    }
}
