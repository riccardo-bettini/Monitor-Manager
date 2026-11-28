use crate::monitor_profiles::{
    collect_probe_codes, describe_vcp, is_write_only_reset, parse_capabilities_resilient,
    DiscoveredVcp,
};
use crate::win_display::{
    apply_software_lut, query_display_modes, query_dpi_scale, query_hdr_map, query_refresh_rates,
    reset_software_lut, set_display_mode, set_dpi_scale, set_hdr_enabled, set_orientation,
    set_refresh_rate, DisplayOsInfo, SoftwareLutSettings,
};
use ddc::Ddc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitors, DisplayConfigGetDeviceInfo,
    GetCapabilitiesStringLength, GetDisplayConfigBufferSizes,
    GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
    GetVCPFeatureAndVCPFeatureReply, QueryDisplayConfig, SetVCPFeature,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, PHYSICAL_MONITOR, QDC_ONLY_ACTIVE_PATHS,
};
use windows_sys::Win32::Foundation::{BOOL, HANDLE, LPARAM, RECT, TRUE};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};

// Codici VESA MCCS VCP standard per la v1.00
pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
pub const VCP_COLOR_TEMP: u8 = 0x14;
pub const VCP_RED_GAIN: u8 = 0x16;
pub const VCP_GREEN_GAIN: u8 = 0x18;
pub const VCP_BLUE_GAIN: u8 = 0x1A;
pub const VCP_INPUT_SOURCE: u8 = 0x60;
pub const VCP_VOLUME: u8 = 0x62;
pub const VCP_SHARPNESS: u8 = 0x87;
pub const VCP_SATURATION: u8 = 0x8A;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcpFeatureState {
    pub code: u8,
    pub supported: bool,
    pub current: u32,
    pub max: u32,
}

impl VcpFeatureState {
    pub fn unsupported(code: u8, default_max: u32) -> Self {
        Self {
            code,
            supported: false,
            current: 50.min(default_max),
            max: default_max,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: usize,
    pub name: String,
    pub brand: String,
    pub model_code: String,
    pub gdi_device: String,
    pub resolution: String,
    pub is_primary: bool,
    pub ddc_supported: bool,
    pub brightness: VcpFeatureState,
    pub contrast: VcpFeatureState,
    pub saturation: VcpFeatureState,
    pub sharpness: VcpFeatureState,
    pub red_gain: VcpFeatureState,
    pub green_gain: VcpFeatureState,
    pub blue_gain: VcpFeatureState,
    pub color_temp: VcpFeatureState,
    pub volume: VcpFeatureState,
    pub input_source: VcpFeatureState,
    #[serde(default)]
    pub is_internal_wmi: bool,
    #[serde(default)]
    pub wmi_instance: String,
    #[serde(default)]
    pub os_info: DisplayOsInfo,
    #[serde(default)]
    pub discovered_vcps: Vec<DiscoveredVcp>,
    #[serde(default)]
    pub capabilities_raw: String,
    #[serde(default)]
    pub mccs_version: String,
    #[serde(default)]
    pub software_lut: SoftwareLutSettings,
    #[serde(default)]
    pub asus: crate::asus_vcp::AsusMonitorState,
    #[serde(default)]
    pub serial_number: String,
    #[serde(default)]
    pub aoc: crate::aoc_vcp::AocMonitorState,
}

struct PhysicalHandleWrap(HANDLE);
unsafe impl Send for PhysicalHandleWrap {}
unsafe impl Sync for PhysicalHandleWrap {}

struct ManagedMonitor {
    pub info: MonitorInfo,
    pub handle: PhysicalHandleWrap,
}

impl Drop for ManagedMonitor {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            unsafe {
                let pm = PHYSICAL_MONITOR {
                    hPhysicalMonitor: self.handle.0,
                    szPhysicalMonitorDescription: [0; 128],
                };
                let _ = DestroyPhysicalMonitors(1, &pm);
            }
        }
    }
}

/// Coda con coalescenza per applicare le modifiche VCP in tempo reale senza accumulare lag I2C
struct CoalescedQueue {
    /// Mappa (monitor_id, vcp_code) -> valore_piu_recente
    pending: HashMap<(usize, u8), u32>,
    /// Comandi discreti ordinati che non vanno coalesciti (es. D-Pad GamePlus, Reset)
    discrete: std::collections::VecDeque<(usize, u8, u32)>,
    shutdown: bool,
}

type ResyncCallback = Arc<dyn Fn(Vec<MonitorInfo>) + Send + Sync>;

pub struct DdcEngine {
    monitors: Arc<Mutex<Vec<ManagedMonitor>>>,
    queue: Arc<(Mutex<CoalescedQueue>, Condvar)>,
    on_resync: Arc<Mutex<Option<ResyncCallback>>>,
    last_write_ms: Arc<AtomicU64>,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl DdcEngine {
    pub fn new() -> Self {
        let monitors: Arc<Mutex<Vec<ManagedMonitor>>> = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new((
            Mutex::new(CoalescedQueue {
                pending: HashMap::new(),
                discrete: std::collections::VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let on_resync = Arc::new(Mutex::new(None));
        let last_write_ms = Arc::new(AtomicU64::new(0));

        let engine = Self {
            monitors: Arc::clone(&monitors),
            queue: Arc::clone(&queue),
            on_resync: Arc::clone(&on_resync),
            last_write_ms: Arc::clone(&last_write_ms),
        };

        engine.spawn_worker();
        engine
    }

    pub fn set_resync_callback(&self, cb: ResyncCallback) {
        if let Ok(mut g) = self.on_resync.lock() {
            *g = Some(cb);
        }
    }

    fn spawn_worker(&self) {
        let monitors_ref = Arc::clone(&self.monitors);
        let queue_ref = Arc::clone(&self.queue);
        let resync_ref = Arc::clone(&self.on_resync);

        thread::spawn(move || {
            let mut wmi_session: Option<crate::wmi_brightness::WmiSession> = None;

            loop {
                let (next_discrete, next_batch) = {
                    let (lock, cvar) = &*queue_ref;
                    let mut q = lock.lock().unwrap();
                    while q.pending.is_empty() && q.discrete.is_empty() && !q.shutdown {
                        q = cvar.wait(q).unwrap();
                    }
                    if q.shutdown {
                        return;
                    }
                    let discrete: Vec<(usize, u8, u32)> = q.discrete.drain(..).collect();
                    let coalesced: Vec<((usize, u8), u32)> = q.pending.drain().collect();
                    (discrete, coalesced)
                };

                let all_ops = next_discrete
                    .into_iter()
                    .chain(next_batch.into_iter().map(|((id, code), val)| (id, code, val)));

                let mut resync_ids: Vec<usize> = Vec::new();

                for (monitor_id, vcp_code, value) in all_ops {
                    let target = {
                        let guard = monitors_ref.lock().unwrap();
                        guard.iter().find(|m| m.info.id == monitor_id).map(|m| {
                            (
                                m.handle.0 as isize,
                                m.info.is_internal_wmi,
                                m.info.wmi_instance.clone(),
                                m.info.name.clone(),
                            )
                        })
                    };

                    if let Some((h_int, is_wmi, wmi_instance, mon_name)) = target {
                        if is_wmi {
                            if vcp_code == VCP_BRIGHTNESS {
                                if wmi_session.is_none() {
                                    wmi_session = crate::wmi_brightness::WmiSession::connect();
                                }
                                if let Some(ref session) = wmi_session {
                                    let _ = session.set_brightness(&wmi_instance, value);
                                }
                            }
                        } else if h_int != 0 {
                            let ok = unsafe { SetVCPFeature(h_int as HANDLE, vcp_code, value) != 0 };
                            if !ok {
                                write_vcp_ddc_hi_fallback(&mon_name, vcp_code, value);
                            }
                            if matches!(
                                vcp_code,
                                crate::asus_vcp::vcp::GAME_VISUAL
                                    | crate::asus_vcp::vcp::COLOR_PRESET
                                    | crate::asus_vcp::vcp::FACTORY_RESET
                                    | crate::asus_vcp::vcp::COLOR_RESET
                            ) && !resync_ids.contains(&monitor_id)
                            {
                                resync_ids.push(monitor_id);
                            }
                        }
                    }
                }

                if !resync_ids.is_empty() {
                    thread::sleep(std::time::Duration::from_millis(140));
                    for id in resync_ids {
                        readback_picture_and_asus(&monitors_ref, id);
                    }
                    let snapshot = {
                        let guard = monitors_ref.lock().unwrap();
                        guard.iter().map(|m| m.info.clone()).collect::<Vec<_>>()
                    };
                    if let Ok(cb_guard) = resync_ref.lock() {
                        if let Some(ref cb) = *cb_guard {
                            cb(snapshot);
                        }
                    }
                }
            }
        });
    }

    /// Scansiona tutti i monitor fisici collegati e legge i loro valori VCP attuali
    #[allow(dead_code)]
    pub fn scan_monitors(&self) -> Vec<MonitorInfo> {
        self.scan_monitors_ordered(&[])
    }

    /// Scansiona tutti i monitor fisici collegati ordinandoli in base alla lista salvata
    pub fn scan_monitors_ordered(&self, preferred_order: &[String]) -> Vec<MonitorInfo> {
        let mut discovered = enumerate_all_monitors();
        if !preferred_order.is_empty() {
            discovered.sort_by_key(|m| {
                let key = format!("{} {}", m.info.brand, m.info.name);
                preferred_order
                    .iter()
                    .position(|o| o == &key || o == &m.info.name)
                    .unwrap_or(usize::MAX)
            });
        }
        let mut guard = self.monitors.lock().unwrap();
        *guard = discovered;
        guard.iter().map(|m| m.info.clone()).collect()
    }

    /// Sposta un monitor nell'ordine personalizzato e restituisce la lista aggiornata
    pub fn reorder_monitors(&self, from_idx: usize, to_idx: usize) -> Vec<MonitorInfo> {
        let mut guard = self.monitors.lock().unwrap();
        if from_idx < guard.len() && to_idx < guard.len() && from_idx != to_idx {
            let item = guard.remove(from_idx);
            guard.insert(to_idx, item);
        }
        guard.iter().map(|m| m.info.clone()).collect()
    }

    /// Restituisce il numero di monitor fisici rilevati
    pub fn monitor_count(&self) -> usize {
        self.monitors.lock().unwrap().len()
    }

    /// Restituisce l'elenco dei monitor attualmente in cache senza attendere il bus I2C
    #[allow(dead_code)]
    pub fn get_cached_monitors(&self) -> Vec<MonitorInfo> {
        let guard = self.monitors.lock().unwrap();
        guard.iter().map(|m| m.info.clone()).collect()
    }

    /// Imposta in modo istantaneo (con coalescing) un valore VCP su un monitor (o su tutti se sync è attivo)
    pub fn set_vcp_value(&self, monitor_id: usize, vcp_code: u8, value: u32, sync_all: bool) {
        self.last_write_ms.store(now_epoch_ms(), Ordering::Relaxed);
        let target_ids: Vec<usize> = {
            let mut guard = self.monitors.lock().unwrap();
            let mut ids = Vec::new();
            for m in guard.iter_mut() {
                if sync_all || m.info.id == monitor_id {
                    if m.info.is_internal_wmi && vcp_code != VCP_BRIGHTNESS {
                        continue;
                    }
                    update_cached_vcp(&mut m.info, vcp_code, value);
                    ids.push(m.info.id);
                }
            }
            ids
        };

        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap();
        for id in target_ids {
            q.pending.insert((id, vcp_code), value);
        }
        cvar.notify_one();
    }

    /// Invia un comando discreto non coalescito (es. freccia D-Pad GamePlus, Reset) al monitor selezionato
    pub fn send_discrete_vcp(&self, monitor_id: usize, vcp_code: u8, value: u32) {
        self.last_write_ms.store(now_epoch_ms(), Ordering::Relaxed);
        let valid = {
            let mut guard = self.monitors.lock().unwrap();
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
                if !m.info.is_internal_wmi {
                    update_cached_vcp(&mut m.info, vcp_code, value);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if valid {
            let (lock, cvar) = &*self.queue;
            let mut q = lock.lock().unwrap();
            q.discrete.push_back((monitor_id, vcp_code, value));
            cvar.notify_one();
        }
    }

    /// Esegue in background la scoperta completa delle Capabilities MCCS e di tutti i VCP supportati.
    pub fn probe_capabilities_for_all(&self) -> Vec<MonitorInfo> {
        let targets: Vec<(usize, isize, String, String, bool)> = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .filter(|m| !m.info.is_internal_wmi && m.handle.0 as isize != 0)
                .map(|m| {
                    (
                        m.info.id,
                        m.handle.0 as isize,
                        m.info.brand.clone(),
                        m.info.model_code.clone(),
                        m.info.ddc_supported,
                    )
                })
                .collect()
        };

        // Leggiamo prima le capabilities via Win32 Dxva2; ricorriamo a ddc-hi solo se qualche monitor non le espone
        let mut initial_caps: HashMap<usize, String> = HashMap::new();
        let mut any_missing_caps = false;
        for &(id, h_int, _, _, _) in &targets {
            let s = read_capabilities_string(h_int as HANDLE).unwrap_or_default();
            if s.is_empty() {
                any_missing_caps = true;
            }
            initial_caps.insert(id, s);
        }

        let hi_caps_fallback: Vec<(String, String)> = if any_missing_caps {
            std::panic::catch_unwind(|| {
                ddc_hi::Display::enumerate()
                    .into_iter()
                    .filter_map(|mut d| {
                        let label = format!(
                            "{} {}",
                            d.info.manufacturer_id.clone().unwrap_or_default(),
                            d.info.model_name.clone().unwrap_or_else(|| d.info.id.clone())
                        );
                        d.handle
                            .capabilities_string()
                            .ok()
                            .map(|bytes| (label.to_uppercase(), String::from_utf8_lossy(&bytes).into_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut joins = Vec::new();
        for (id, h_int, brand, model_code, _already_ddc) in targets {
            let fallback_pool = hi_caps_fallback.clone();
            let pre_caps = initial_caps.remove(&id).unwrap_or_default();
            joins.push(thread::spawn(move || {
                let h = h_int as HANDLE;
                let mut raw_caps = pre_caps;
                if raw_caps.is_empty() {
                    let b_up = brand.to_uppercase();
                    if let Some((_, s)) = fallback_pool
                        .iter()
                        .find(|(lbl, _)| !b_up.is_empty() && lbl.contains(&b_up))
                    {
                        raw_caps = s.clone();
                    }
                }

                let (caps_opt, db) = parse_capabilities_resilient(&raw_caps);
                let mccs_ver = caps_opt
                    .as_ref()
                    .and_then(|c| c.mccs_version.as_ref())
                    .map(|v| format!("{}.{}", v.major, v.minor))
                    .unwrap_or_default();

                let probe_codes = collect_probe_codes(caps_opt.as_ref(), &brand, &model_code);
                let mut discovered_vcps = Vec::new();
                let mut asus_readings: Vec<(u8, u32, u32, Vec<u16>)> = Vec::new();

                for code in probe_codes {
                    let cap_values = caps_opt
                        .as_ref()
                        .and_then(|c| c.vcp_features.get(&code))
                        .map(|d| &d.values);
                    let declared_in_caps = caps_opt
                        .as_ref()
                        .is_some_and(|c| c.vcp_features.contains_key(&code));

                    if is_write_only_reset(code) {
                        if declared_in_caps {
                            let meta = describe_vcp(code, &brand, &db, cap_values);
                            discovered_vcps.push(DiscoveredVcp {
                                code,
                                name_it: meta.name_it,
                                name_en: meta.name_en,
                                category: meta.category,
                                is_continuous: false,
                                current: 1,
                                max: 1,
                                is_read_only: false,
                                is_critical: true,
                                from_capabilities: true,
                                options: vec![crate::monitor_profiles::VcpValueOption {
                                    value: 1,
                                    label: "Esegui Reset".to_string(),
                                }],
                            });
                        }
                        continue;
                    }

                    let vcp = read_vcp(h, code, 100);
                    let enums: Vec<u16> = cap_values
                        .map(|m| m.keys().map(|&k| k as u16).collect())
                        .unwrap_or_default();
                    if vcp.supported {
                        asus_readings.push((code, vcp.current, vcp.max.max(1), enums.clone()));
                        let meta = describe_vcp(code, &brand, &db, cap_values);
                        discovered_vcps.push(DiscoveredVcp {
                            code,
                            name_it: meta.name_it,
                            name_en: meta.name_en,
                            category: meta.category,
                            is_continuous: meta.is_continuous,
                            current: vcp.current,
                            max: vcp.max.max(1),
                            is_read_only: meta.is_read_only,
                            is_critical: meta.is_critical,
                            from_capabilities: declared_in_caps,
                            options: meta.options,
                        });
                    } else if declared_in_caps && code >= 0xE0 {
                        // Preserva eventuali VCP ASUS write-only dichiarati nella capability string (es. 0xFA D-pad, 0xE8/0xEB)
                        asus_readings.push((code, 0, enums.iter().copied().max().unwrap_or(1) as u32, enums));
                    }
                }

                discovered_vcps.sort_by_key(|v| {
                    let cat_rank = match v.category.as_str() {
                        "image" => 0,
                        "color" => 1,
                        "gaming" => 2,
                        "audio_input" => 3,
                        _ => 4,
                    };
                    (cat_rank, v.code)
                });

                (id, raw_caps, mccs_ver, discovered_vcps, asus_readings)
            }));
        }

        let mut results = Vec::new();
        for j in joins {
            if let Ok(item) = j.join() {
                results.push(item);
            }
        }

        let mut guard = self.monitors.lock().unwrap();
        for (id, raw_caps, mccs_ver, vcps, asus_readings) in results {
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == id) {
                if !vcps.is_empty() {
                    m.info.ddc_supported = true;
                }
                m.info.capabilities_raw = raw_caps.clone();
                m.info.mccs_version = mccs_ver;
                m.info.discovered_vcps = vcps;
                m.info.asus = crate::asus_vcp::resolve_asus_state(
                    &m.info.brand,
                    &m.info.name,
                    &raw_caps,
                    &asus_readings,
                    m.info.is_internal_wmi,
                );
                m.info.aoc = crate::aoc_vcp::resolve_aoc_state(
                    &m.info.brand,
                    &m.info.name,
                    &m.info.serial_number,
                    &raw_caps,
                    &asus_readings,
                    m.info.is_internal_wmi,
                );
            }
        }
        guard.iter().map(|m| m.info.clone()).collect()
    }

    pub fn set_monitor_refresh_rate(&self, monitor_id: usize, hz: u32) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_refresh_rate(&gdi_device, hz)?;
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let mut guard = self.monitors.lock().unwrap();
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.current_refresh_rate = cur_hz;
            m.info.os_info.available_refresh_rates = avail;
            if let Some((base_res, _)) = m.info.resolution.split_once(" | ") {
                if cur_hz > 0 {
                    m.info.resolution = format!("{} | {}Hz", base_res, cur_hz);
                }
            }
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    pub fn set_monitor_display_mode(
        &self,
        monitor_id: usize,
        width: u32,
        height: u32,
        hz: u32,
    ) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_display_mode(&gdi_device, width, height, hz)?;
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let (cur_w, cur_h, orient_deg, avail_modes) = query_display_modes(&gdi_device);
        let mut guard = self.monitors.lock().unwrap();
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.current_refresh_rate = cur_hz;
            m.info.os_info.available_refresh_rates = avail;
            m.info.os_info.current_width = cur_w;
            m.info.os_info.current_height = cur_h;
            m.info.os_info.orientation_deg = orient_deg;
            m.info.os_info.available_modes = avail_modes;
            if cur_w > 0 && cur_h > 0 {
                m.info.resolution = if cur_hz > 0 {
                    format!("{}×{} | {}Hz", cur_w, cur_h, cur_hz)
                } else {
                    format!("{}×{}", cur_w, cur_h)
                };
            }
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    pub fn set_monitor_orientation(
        &self,
        monitor_id: usize,
        degrees: u32,
    ) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_orientation(&gdi_device, degrees)?;
        let (cur_w, cur_h, orient_deg, avail_modes) = query_display_modes(&gdi_device);
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let mut guard = self.monitors.lock().unwrap();
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.current_width = cur_w;
            m.info.os_info.current_height = cur_h;
            m.info.os_info.orientation_deg = orient_deg;
            m.info.os_info.available_modes = avail_modes;
            m.info.os_info.current_refresh_rate = cur_hz;
            m.info.os_info.available_refresh_rates = avail;
            if cur_w > 0 && cur_h > 0 {
                m.info.resolution = if cur_hz > 0 {
                    format!("{}×{} | {}Hz", cur_w, cur_h, cur_hz)
                } else {
                    format!("{}×{}", cur_w, cur_h)
                };
            }
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    pub fn set_monitor_hdr(&self, monitor_id: usize, enabled: bool) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_hdr_enabled(&gdi_device, enabled)?;
        let hdr_map = query_hdr_map();
        let mut guard = self.monitors.lock().unwrap();
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            if let Some(&(sup, en)) = hdr_map.get(&gdi_device) {
                m.info.os_info.hdr_supported = sup;
                m.info.os_info.hdr_enabled = en;
            } else {
                m.info.os_info.hdr_enabled = enabled;
            }
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    pub fn update_software_lut(&self, monitor_id: usize, cfg: SoftwareLutSettings) -> Vec<MonitorInfo> {
        let gdi_device = {
            let mut guard = self.monitors.lock().unwrap();
            let mut dev = String::new();
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
                m.info.software_lut = cfg.clone();
                dev = m.info.gdi_device.clone();
            }
            dev
        };
        if !gdi_device.is_empty() {
            let _ = apply_software_lut(&gdi_device, &cfg);
        }
        self.get_cached_monitors()
    }

    pub fn reset_monitor_software_lut(&self, monitor_id: usize) -> Vec<MonitorInfo> {
        let gdi_device = {
            let mut guard = self.monitors.lock().unwrap();
            let mut dev = String::new();
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
                m.info.software_lut = SoftwareLutSettings::default();
                dev = m.info.gdi_device.clone();
            }
            dev
        };
        if !gdi_device.is_empty() {
            let _ = reset_software_lut(&gdi_device);
        }
        self.get_cached_monitors()
    }

    pub fn set_monitor_dpi_scale(&self, monitor_id: usize, pct: u32) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap();
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_dpi_scale(&gdi_device, pct)?;
        let (cur_dpi, avail_dpi) = query_dpi_scale(&gdi_device);
        let mut guard = self.monitors.lock().unwrap();
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.dpi_scale_pct = cur_dpi;
            m.info.os_info.available_dpi_scales = avail_dpi;
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    /// Aggiorna istantaneamente la luminosità WMI in cache quando arriva un evento da Fn / Windows
    pub fn update_wmi_brightness_cached(&self, instance_name: &str, level: u32) -> Option<Vec<MonitorInfo>> {
        let mut changed = false;
        let mut guard = self.monitors.lock().unwrap();
        for m in guard.iter_mut() {
            if m.info.is_internal_wmi {
                let matches = instance_name.is_empty()
                    || m.info.wmi_instance.eq_ignore_ascii_case(instance_name)
                    || crate::wmi_brightness::matches_device_path(&m.info.wmi_instance, instance_name);
                if matches && m.info.brightness.current != level {
                    m.info.brightness.current = level.min(m.info.brightness.max.max(100));
                    changed = true;
                }
            }
        }
        if changed {
            Some(guard.iter().map(|m| m.info.clone()).collect())
        } else {
            None
        }
    }

    /// Sincronizza in modo leggero le impostazioni OS/Windows (HDR, Hz, Risoluzione, Orientamento, DPI, WMI brightness)
    pub fn sync_os_display_state(&self) -> Option<Vec<MonitorInfo>> {
        let hdr_map = query_hdr_map();
        let wmi_panels = crate::wmi_brightness::query_wmi_panels();
        let mut guard = self.monitors.lock().unwrap();
        let mut changed = false;

        for m in guard.iter_mut() {
            let gdi = m.info.gdi_device.clone();
            if !gdi.is_empty() {
                if let Some(&(sup, en)) = hdr_map.get(&gdi) {
                    if m.info.os_info.hdr_supported != sup || m.info.os_info.hdr_enabled != en {
                        m.info.os_info.hdr_supported = sup;
                        m.info.os_info.hdr_enabled = en;
                        changed = true;
                    }
                }
                let (cur_hz, _) = query_refresh_rates(&gdi);
                let (cur_w, cur_h, orient_deg, _) = query_display_modes(&gdi);
                let (cur_dpi, _) = query_dpi_scale(&gdi);

                if cur_hz > 0 && m.info.os_info.current_refresh_rate != cur_hz {
                    m.info.os_info.current_refresh_rate = cur_hz;
                    changed = true;
                }
                if cur_w > 0 && cur_h > 0 && (m.info.os_info.current_width != cur_w || m.info.os_info.current_height != cur_h) {
                    m.info.os_info.current_width = cur_w;
                    m.info.os_info.current_height = cur_h;
                    changed = true;
                }
                if m.info.os_info.orientation_deg != orient_deg {
                    m.info.os_info.orientation_deg = orient_deg;
                    changed = true;
                }
                if cur_dpi > 0 && m.info.os_info.dpi_scale_pct != cur_dpi {
                    m.info.os_info.dpi_scale_pct = cur_dpi;
                    changed = true;
                }
                if cur_w > 0 && cur_h > 0 {
                    let expected_res = if cur_hz > 0 {
                        format!("{}×{} | {}Hz", cur_w, cur_h, cur_hz)
                    } else {
                        format!("{}×{}", cur_w, cur_h)
                    };
                    if m.info.resolution != expected_res {
                        m.info.resolution = expected_res;
                        changed = true;
                    }
                }
            }

            if m.info.is_internal_wmi {
                if let Some(panel) = wmi_panels.iter().find(|p| p.instance_name.eq_ignore_ascii_case(&m.info.wmi_instance)) {
                    if m.info.brightness.current != panel.current {
                        m.info.brightness.current = panel.current;
                        changed = true;
                    }
                }
            }
        }

        if changed {
            Some(guard.iter().map(|m| m.info.clone()).collect())
        } else {
            None
        }
    }

    /// Rilegge in modo leggero i registri VCP chiave di un monitor esterno (pausa 2.5s dopo l'ultima scrittura utente)
    pub fn sync_external_monitor_live(&self, monitor_id: usize) -> Option<Vec<MonitorInfo>> {
        let last_w = self.last_write_ms.load(Ordering::Relaxed);
        if now_epoch_ms().saturating_sub(last_w) < 2500 {
            return None;
        }

        let (h_int, is_asus, is_aoc) = {
            let guard = self.monitors.lock().unwrap();
            let m = guard.iter().find(|m| m.info.id == monitor_id)?;
            if m.info.is_internal_wmi || !m.info.ddc_supported || m.handle.0.is_null() {
                return None;
            }
            (m.handle.0 as isize, m.info.asus.is_asus, m.info.aoc.is_aoc)
        };

        let h = h_int as HANDLE;
        let mut codes = vec![
            VCP_BRIGHTNESS,
            VCP_CONTRAST,
            VCP_COLOR_TEMP,
            VCP_RED_GAIN,
            VCP_GREEN_GAIN,
            VCP_BLUE_GAIN,
            VCP_INPUT_SOURCE,
            VCP_VOLUME,
            crate::aoc_vcp::vcp::AUDIO_MUTE,
            crate::asus_vcp::vcp::GAME_VISUAL,
        ];
        if is_asus {
            codes.extend_from_slice(&[
                crate::asus_vcp::vcp::VARIABLE_OD,
                crate::asus_vcp::vcp::BLUE_LIGHT_FILTER,
                crate::asus_vcp::vcp::SHADOW_BOOST,
                crate::asus_vcp::vcp::ELMB,
                crate::asus_vcp::vcp::VRR_ENABLE,
                crate::asus_vcp::vcp::COLOR_SPACE,
                crate::asus_vcp::vcp::ASPECT_CONTROL,
            ]);
        } else if is_aoc {
            codes.extend_from_slice(&[
                crate::aoc_vcp::vcp::DCR,
                crate::aoc_vcp::vcp::IMAGE_RATIO,
            ]);
        }

        let mut readings = Vec::new();
        for c in codes {
            let v = read_vcp(h, c, 100);
            if v.supported {
                readings.push((c, v.current));
            }
        }
        if readings.is_empty() {
            return None;
        }

        let mut guard = self.monitors.lock().unwrap();
        let m = guard.iter_mut().find(|m| m.info.id == monitor_id)?;
        let mut changed = false;
        for (code, val) in readings {
            let prev = match code {
                VCP_BRIGHTNESS => m.info.brightness.current,
                VCP_CONTRAST => m.info.contrast.current,
                VCP_COLOR_TEMP => m.info.color_temp.current,
                VCP_RED_GAIN => m.info.red_gain.current,
                VCP_GREEN_GAIN => m.info.green_gain.current,
                VCP_BLUE_GAIN => m.info.blue_gain.current,
                VCP_INPUT_SOURCE => m.info.input_source.current,
                VCP_VOLUME => m.info.volume.current,
                _ => u32::MAX,
            };
            if prev != u32::MAX && prev != val {
                changed = true;
            }
            if code == crate::asus_vcp::vcp::GAME_VISUAL {
                if m.info.aoc.is_aoc && m.info.aoc.eco_hw {
                    if m.info.aoc.eco_mode != crate::aoc_vcp::AocMonitorState::eco_vcp_to_ui(val) {
                        changed = true;
                    }
                } else if m.info.asus.is_asus {
                    let gv = crate::asus_vcp::GameVisualMode::from_vcp_value(val) as i32;
                    if m.info.asus.gamevisual_mode != gv {
                        changed = true;
                    }
                }
            }
            update_cached_vcp(&mut m.info, code, val);
        }

        if changed {
            Some(guard.iter().map(|m| m.info.clone()).collect())
        } else {
            None
        }
    }
}

fn read_capabilities_string(handle: HANDLE) -> Option<String> {
    if handle.is_null() {
        return None;
    }
    unsafe {
        let mut len: u32 = 0;
        if GetCapabilitiesStringLength(handle, &mut len) == 0 || len == 0 || len > 16384 {
            return None;
        }
        let mut buf: Vec<u8> = vec![0u8; len as usize];
        if CapabilitiesRequestAndCapabilitiesReply(handle, buf.as_mut_ptr(), len) == 0 {
            return None;
        }
        let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let s = String::from_utf8_lossy(&buf[..nul_pos]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn update_cached_vcp(info: &mut MonitorInfo, vcp_code: u8, value: u32) {
    for dv in &mut info.discovered_vcps {
        if dv.code == vcp_code {
            dv.current = if dv.is_continuous {
                value.min(dv.max.max(1))
            } else {
                value
            };
        }
    }
    match vcp_code {
        crate::asus_vcp::vcp::GAME_VISUAL => {
            info.asus.gamevisual_mode =
                crate::asus_vcp::GameVisualMode::from_vcp_value(value) as i32;
            if info.aoc.is_aoc && info.aoc.eco_hw {
                info.aoc.eco_mode = crate::aoc_vcp::AocMonitorState::eco_vcp_to_ui(value);
            }
        }
        crate::asus_vcp::vcp::VARIABLE_OD => info.asus.variable_od = value,
        crate::asus_vcp::vcp::BLUE_LIGHT_FILTER => info.asus.blue_light_filter = value,
        crate::asus_vcp::vcp::ELMB => info.asus.elmb = value,
        crate::asus_vcp::vcp::OLED_ANTI_FLICKER => info.asus.oled_anti_flicker = value,
        crate::asus_vcp::vcp::SHADOW_BOOST | crate::asus_vcp::vcp::SHADOW_BOOST_ALT => {
            if vcp_code == info.asus.shadow_boost_vcp {
                info.asus.shadow_boost = value;
            }
            if vcp_code == crate::aoc_vcp::vcp::OVERDRIVE && info.aoc.overdrive_hw {
                info.aoc.overdrive = value as i32;
            }
        }
        crate::asus_vcp::vcp::DYNAMIC_SHADOW_BOOST => {
            info.asus.dynamic_shadow_boost = value > 0;
        }
        crate::asus_vcp::vcp::FRAME_RATE_BOOST => {
            info.asus.frame_rate_boost = value > 0;
            if info.aoc.low_blue_hw {
                info.aoc.low_blue_mode = value as i32;
            }
        }
        crate::asus_vcp::vcp::VRR_ENABLE => info.asus.vrr_enabled = value > 0,
        crate::asus_vcp::vcp::UNIFORM_BRIGHTNESS => info.asus.uniform_brightness = value > 0,
        crate::asus_vcp::vcp::ASPECT_CONTROL => {
            info.asus.aspect_control = value;
            info.aoc.image_ratio = value;
        }
        crate::asus_vcp::vcp::COLOR_SPACE => info.asus.color_space = value,
        crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR => {
            info.asus.crosshair_style = info.asus.crosshair_vcp_to_ui(value);
        }
        crate::asus_vcp::vcp::GAMEPLUS_TIMER => info.asus.timer_preset = value,
        crate::aoc_vcp::vcp::AUDIO_MUTE => info.aoc.audio_mute = value == 1,
        crate::aoc_vcp::vcp::DCR => {
            if info.aoc.dcr_hw {
                info.aoc.dcr_enabled = value > 0;
            }
        }
        crate::aoc_vcp::vcp::GAMMA => {
            if info.aoc.gamma_hw {
                info.aoc.gamma_mode = value as i32;
            }
        }
        crate::aoc_vcp::vcp::INPUT_SOURCE => {
            info.aoc.dsub_available = value == 1;
        }
        _ => {}
    }
    let feature = match vcp_code {
        VCP_BRIGHTNESS => &mut info.brightness,
        VCP_CONTRAST => &mut info.contrast,
        VCP_SATURATION => &mut info.saturation,
        VCP_SHARPNESS => {
            info.asus.vivid_pixel = value;
            &mut info.sharpness
        }
        VCP_RED_GAIN => &mut info.red_gain,
        VCP_GREEN_GAIN => &mut info.green_gain,
        VCP_BLUE_GAIN => &mut info.blue_gain,
        VCP_COLOR_TEMP => &mut info.color_temp,
        VCP_VOLUME => &mut info.volume,
        VCP_INPUT_SOURCE => &mut info.input_source,
        _ => return,
    };
    feature.current = value.min(feature.max.max(1));
}

fn write_vcp_ddc_hi_fallback(mon_name: &str, vcp_code: u8, value: u32) {
    use ddc::Ddc;
    let needle = mon_name.to_uppercase();
    for mut d in ddc_hi::Display::enumerate() {
        let model = d
            .info
            .model_name
            .as_deref()
            .unwrap_or("")
            .to_uppercase();
        if needle.contains(&model) || model.is_empty() {
            if d.handle.set_vcp_feature(vcp_code, value as u16).is_ok() {
                break;
            }
        }
    }
}

fn readback_picture_and_asus(monitors_ref: &Arc<Mutex<Vec<ManagedMonitor>>>, monitor_id: usize) {
    let h_int = {
        let guard = monitors_ref.lock().unwrap();
        guard
            .iter()
            .find(|m| m.info.id == monitor_id)
            .map(|m| m.handle.0 as isize)
            .unwrap_or(0)
    };
    if h_int == 0 {
        return;
    }
    let h = h_int as HANDLE;
    let codes = [
        VCP_BRIGHTNESS,
        VCP_CONTRAST,
        VCP_COLOR_TEMP,
        VCP_RED_GAIN,
        VCP_GREEN_GAIN,
        VCP_BLUE_GAIN,
        VCP_SHARPNESS,
        VCP_SATURATION,
        VCP_VOLUME,
        VCP_INPUT_SOURCE,
        crate::aoc_vcp::vcp::GAMMA,
        crate::aoc_vcp::vcp::AUDIO_MUTE,
        crate::aoc_vcp::vcp::DCR,
        crate::asus_vcp::vcp::ASPECT_CONTROL,
        crate::asus_vcp::vcp::GAME_VISUAL,
        crate::asus_vcp::vcp::VARIABLE_OD,
        crate::asus_vcp::vcp::FRAME_RATE_BOOST,
        crate::asus_vcp::vcp::SHADOW_BOOST_ALT,
        crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR,
        crate::asus_vcp::vcp::GAMEPLUS_TIMER,
        crate::asus_vcp::vcp::SHADOW_BOOST,
        crate::asus_vcp::vcp::BLUE_LIGHT_FILTER,
        crate::asus_vcp::vcp::DYNAMIC_SHADOW_BOOST,
        crate::asus_vcp::vcp::COLOR_SPACE,
        crate::asus_vcp::vcp::ELMB,
        crate::asus_vcp::vcp::VRR_ENABLE,
        crate::asus_vcp::vcp::OLED_ANTI_FLICKER,
    ];
    let mut updates = Vec::new();
    for code in codes {
        let v = read_vcp(h, code, 100);
        if v.supported {
            updates.push((code, v.current));
        }
    }
    if updates.is_empty() {
        return;
    }
    let mut guard = monitors_ref.lock().unwrap();
    if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
        for (code, val) in updates {
            update_cached_vcp(&mut m.info, code, val);
        }
    }
}

#[derive(Clone, Debug)]
struct EdidDisplayIdentity {
    friendly_name: String,
    device_path: String,
    refresh_hz: u32,
}

/// Usa QueryDisplayConfig per mappare ogni GDI Device (`\\.\DISPLAY1`) al vero nome EDID e produttore
fn query_edid_identities() -> HashMap<String, EdidDisplayIdentity> {
    let mut map = HashMap::new();
    unsafe {
        let mut num_paths: u32 = 0;
        let mut num_modes: u32 = 0;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes) != 0 {
            return map;
        }

        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
            vec![std::mem::zeroed(); num_paths as usize];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
            vec![std::mem::zeroed(); num_modes as usize];

        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        ) != 0
        {
            return map;
        }

        paths.truncate(num_paths as usize);

        for path in paths {
            let mut source_name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            source_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source_name.header.size =
                std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source_name.header.adapterId = path.sourceInfo.adapterId;
            source_name.header.id = path.sourceInfo.id;

            let mut target_name: DISPLAYCONFIG_TARGET_DEVICE_NAME = std::mem::zeroed();
            target_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target_name.header.size =
                std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target_name.header.adapterId = path.targetInfo.adapterId;
            target_name.header.id = path.targetInfo.id;

            if DisplayConfigGetDeviceInfo(&mut source_name.header) == 0
                && DisplayConfigGetDeviceInfo(&mut target_name.header) == 0
            {
                let gdi = wide_to_string(&source_name.viewGdiDeviceName);
                let friendly = wide_to_string(&target_name.monitorFriendlyDeviceName);
                let dev_path = wide_to_string(&target_name.monitorDevicePath);
                let refresh_hz = if path.targetInfo.refreshRate.Denominator > 0 {
                    (path.targetInfo.refreshRate.Numerator as f64
                        / path.targetInfo.refreshRate.Denominator as f64)
                        .round() as u32
                } else {
                    0
                };
                if !gdi.is_empty() {
                    map.insert(
                        gdi,
                        EdidDisplayIdentity {
                            friendly_name: friendly,
                            device_path: dev_path,
                            refresh_hz,
                        },
                    );
                }
            }
        }
    }
    map
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Decodifica il codice PNP a 3 lettere dal device path (`\\?\DISPLAY#AUS27A1#...`)
fn parse_brand_and_model(
    edid: Option<&EdidDisplayIdentity>,
    fallback_desc: &str,
    index: usize,
) -> (String, String, String) {
    let mut pnp_code = String::new();
    let mut raw_model = String::new();

    if let Some(id) = edid {
        raw_model = id.friendly_name.clone();
        // Esempio device_path: \\?\DISPLAY#AUS2792#5&12345...
        let parts: Vec<&str> = id.device_path.split('#').collect();
        if parts.len() >= 2 {
            let hw_id = parts[1].to_uppercase();
            if hw_id.len() >= 3 {
                pnp_code = hw_id[..3].to_string();
                if raw_model.is_empty() && hw_id.len() > 3 {
                    raw_model = hw_id;
                }
            }
        }
    }

    if raw_model.is_empty() {
        raw_model = fallback_desc.trim().to_string();
    }

    let brand = match pnp_code.as_str() {
        "AUS" | "ACI" | "ASU" => "ASUS".to_string(),
        "AOC" => "AOC".to_string(),
        "KTC" => "KTC".to_string(),
        "SAM" | "SDC" => "Samsung".to_string(),
        "GSM" | "LGD" => "LG".to_string(),
        "DEL" => "Dell".to_string(),
        "BNQ" => "BenQ".to_string(),
        "MSI" => "MSI".to_string(),
        "ACR" => "Acer".to_string(),
        "PHL" => "Philips".to_string(),
        "GBT" => "Gigabyte".to_string(),
        "LEN" => "Lenovo".to_string(),
        "HWP" | "HPQ" => "HP".to_string(),
        "VSC" => "ViewSonic".to_string(),
        _ => {
            let up = raw_model.to_uppercase();
            if up.contains("ASUS") || up.starts_with("VG") || up.starts_with("PG") || up.starts_with("XG") || up.starts_with("TUF") {
                "ASUS".to_string()
            } else if up.contains("AOC") || up.starts_with("AG") || up.starts_with("24G") || up.starts_with("27G") || up.starts_with("Q27G") {
                "AOC".to_string()
            } else if up.contains("KTC") || up.starts_with("H27") || up.starts_with("M27") || up.starts_with("G27") {
                "KTC".to_string()
            } else if up.contains("PHILIPS") || up.contains("EVNIA") || up.starts_with("PHL") {
                "Philips".to_string()
            } else if !pnp_code.is_empty() {
                pnp_code.clone()
            } else {
                "Display".to_string()
            }
        }
    };

    let display_name = if raw_model.is_empty()
        || raw_model.eq_ignore_ascii_case("Generic PnP Monitor")
        || raw_model.eq_ignore_ascii_case("Monitor generico Plug and Play")
    {
        if brand != "Display" {
            format!("{} Monitor #{}", brand, index + 1)
        } else {
            format!("Monitor #{}", index + 1)
        }
    } else if raw_model.to_uppercase().starts_with(&brand.to_uppercase()) {
        raw_model.clone()
    } else if brand != "Display" {
        format!("{} {}", brand, raw_model)
    } else {
        raw_model.clone()
    };

    let model_code = if !pnp_code.is_empty() {
        pnp_code
    } else {
        brand.clone()
    };

    (brand, display_name, model_code)
}

fn read_vcp(handle: HANDLE, code: u8, default_max: u32) -> VcpFeatureState {
    unsafe {
        let mut current: u32 = 0;
        let mut max: u32 = 0;
        let ok = GetVCPFeatureAndVCPFeatureReply(
            handle,
            code,
            std::ptr::null_mut(),
            &mut current,
            &mut max,
        );
        if ok != 0 {
            let safe_max = if max == 0 {
                default_max.max(current).max(1)
            } else {
                max.max(current).max(1)
            };
            VcpFeatureState {
                code,
                supported: true,
                current,
                max: safe_max,
            }
        } else {
            VcpFeatureState::unsupported(code, default_max)
        }
    }
}

struct EnumMonitorEntry {
    hmonitor: HMONITOR,
    gdi_device: String,
    resolution: String,
    is_primary: bool,
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam as *mut Vec<EnumMonitorEntry>);
    let mut mi: MONITORINFOEXW = std::mem::zeroed();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

    if GetMonitorInfoW(hmonitor, &mut mi as *mut _ as *mut _) != 0 {
        let gdi_device = wide_to_string(&mi.szDevice);
        let width = (mi.monitorInfo.rcMonitor.right - mi.monitorInfo.rcMonitor.left).abs();
        let height = (mi.monitorInfo.rcMonitor.bottom - mi.monitorInfo.rcMonitor.top).abs();
        let resolution = format!("{}×{}", width, height);
        let is_primary = (mi.monitorInfo.dwFlags & 1) != 0;

        list.push(EnumMonitorEntry {
            hmonitor,
            gdi_device,
            resolution,
            is_primary,
        });
    }
    TRUE
}

fn enumerate_all_monitors() -> Vec<ManagedMonitor> {
    let edid_map = query_edid_identities();
    let mut entries: Vec<EnumMonitorEntry> = Vec::new();

    unsafe {
        let _ = EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(monitor_enum_proc),
            &mut entries as *mut _ as LPARAM,
        );
    }

    // Prepariamo i task di lettura VCP in parallelo per ogni monitor fisico così la scansione è velocissima
    let mut handles_to_probe: Vec<(usize, EnumMonitorEntry, HANDLE, String)> = Vec::new();
    let mut next_id: usize = 1;

    for entry in entries {
        unsafe {
            let mut count: u32 = 0;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(entry.hmonitor, &mut count) != 0
                && count > 0
            {
                let mut phys: Vec<PHYSICAL_MONITOR> = vec![std::mem::zeroed(); count as usize];
                if GetPhysicalMonitorsFromHMONITOR(entry.hmonitor, count, phys.as_mut_ptr()) != 0 {
                    for pm in phys {
                        let desc_arr = pm.szPhysicalMonitorDescription;
                        let desc = wide_to_string(&desc_arr);
                        let handle_val = pm.hPhysicalMonitor;
                        handles_to_probe.push((
                            next_id,
                            EnumMonitorEntry {
                                hmonitor: entry.hmonitor,
                                gdi_device: entry.gdi_device.clone(),
                                resolution: entry.resolution.clone(),
                                is_primary: entry.is_primary,
                            },
                            handle_val,
                            desc,
                        ));
                        next_id += 1;
                    }
                }
            }
        }
    }

    // Interroghiamo ogni monitor in parallelo su thread dedicati per dimezzare i tempi di avvio
    let wmi_panels = crate::wmi_brightness::query_wmi_panels();
    let wmi_identities = crate::wmi_brightness::query_wmi_identities();
    let hdr_map = query_hdr_map();
    let mut join_handles = Vec::new();
    for (idx, (id, entry, raw_handle, desc)) in handles_to_probe.into_iter().enumerate() {
        let edid = edid_map.get(&entry.gdi_device).cloned();
        let edid_path = edid
            .as_ref()
            .map(|e| e.device_path.clone())
            .unwrap_or_default();
        let hdr_entry = hdr_map.get(&entry.gdi_device).copied().unwrap_or((false, false));
        let handle_int = raw_handle as isize;
        let serial_number = wmi_identities
            .iter()
            .find(|wid| {
                (!edid_path.is_empty()
                    && crate::wmi_brightness::matches_device_path(&wid.instance_name, &edid_path))
                    || (!wid.model.is_empty()
                        && edid
                            .as_ref()
                            .is_some_and(|e| e.friendly_name.eq_ignore_ascii_case(&wid.model)))
            })
            .map(|wid| wid.serial.clone())
            .unwrap_or_default();

        join_handles.push(thread::spawn(move || {
            let h = handle_int as HANDLE;
            let (brand, name, model_code) = parse_brand_and_model(edid.as_ref(), &desc, idx);
            let (cur_hz, avail_hz) = query_refresh_rates(&entry.gdi_device);
            let (cur_w, cur_h, orient_deg, avail_modes) = query_display_modes(&entry.gdi_device);
            let (cur_dpi, avail_dpi) = query_dpi_scale(&entry.gdi_device);
            let effective_hz = if cur_hz > 0 {
                cur_hz
            } else {
                edid.as_ref().map(|e| e.refresh_hz).unwrap_or(0)
            };
            let full_resolution = match effective_hz {
                hz if hz > 0 => format!("{} | {}Hz", entry.resolution, hz),
                _ => entry.resolution,
            };

            let brightness = read_vcp(h, VCP_BRIGHTNESS, 100);
            let contrast = read_vcp(h, VCP_CONTRAST, 100);
            let saturation = read_vcp(h, VCP_SATURATION, 100);
            let sharpness = read_vcp(h, VCP_SHARPNESS, 100);
            let red_gain = read_vcp(h, VCP_RED_GAIN, 100);
            let green_gain = read_vcp(h, VCP_GREEN_GAIN, 100);
            let blue_gain = read_vcp(h, VCP_BLUE_GAIN, 100);
            let color_temp = read_vcp(h, VCP_COLOR_TEMP, 20);
            let volume = read_vcp(h, VCP_VOLUME, 100);
            let input_source = read_vcp(h, VCP_INPUT_SOURCE, 30);

            let ddc_supported = brightness.supported
                || contrast.supported
                || volume.supported
                || input_source.supported
                || red_gain.supported;

            let info = MonitorInfo {
                id,
                name,
                brand,
                model_code,
                gdi_device: entry.gdi_device,
                resolution: full_resolution,
                is_primary: entry.is_primary,
                ddc_supported,
                brightness,
                contrast,
                saturation,
                sharpness,
                red_gain,
                green_gain,
                blue_gain,
                color_temp,
                volume,
                input_source,
                is_internal_wmi: false,
                wmi_instance: String::new(),
                os_info: DisplayOsInfo {
                    current_refresh_rate: effective_hz,
                    available_refresh_rates: avail_hz,
                    hdr_supported: hdr_entry.0,
                    hdr_enabled: hdr_entry.1,
                    current_width: cur_w,
                    current_height: cur_h,
                    orientation_deg: orient_deg,
                    available_modes: avail_modes,
                    dpi_scale_pct: cur_dpi,
                    available_dpi_scales: avail_dpi,
                },
                discovered_vcps: Vec::new(),
                capabilities_raw: String::new(),
                mccs_version: String::new(),
                software_lut: SoftwareLutSettings::default(),
                asus: crate::asus_vcp::AsusMonitorState::default(),
                serial_number,
                aoc: crate::aoc_vcp::AocMonitorState::default(),
            };

            (
                ManagedMonitor {
                    info,
                    handle: PhysicalHandleWrap(h),
                },
                edid_path,
            )
        }));
    }

    let mut probed: Vec<(ManagedMonitor, String)> = Vec::new();
    for jh in join_handles {
        if let Ok(item) = jh.join() {
            probed.push(item);
        }
    }

    // Abbiniamo gli schermi integrati dei laptop (eDP/LVDS) tramite WMI quando DDC/CI non è presente
    if !wmi_panels.is_empty() {
        let mut used_wmi = vec![false; wmi_panels.len()];

        // Primo passaggio: abbinamento deterministico EDID device path <-> WMI InstanceName
        for (mon, edid_path) in &mut probed {
            if !mon.info.brightness.supported {
                if let Some((p_idx, panel)) = wmi_panels.iter().enumerate().find(|(idx, p)| {
                    !used_wmi[*idx]
                        && crate::wmi_brightness::matches_device_path(&p.instance_name, edid_path)
                }) {
                    used_wmi[p_idx] = true;
                    mon.info.brightness = VcpFeatureState {
                        code: VCP_BRIGHTNESS,
                        supported: true,
                        current: panel.current.min(panel.max.max(100)),
                        max: panel.max.max(100),
                    };
                    mon.info.is_internal_wmi = true;
                    mon.info.wmi_instance = panel.instance_name.clone();
                }
            }
        }

        // Fallback sicuro: se rimane esattamente 1 pannello WMI e 1 schermo privo di DDC/CI
        let unmatched_wmi: Vec<usize> = used_wmi
            .iter()
            .enumerate()
            .filter_map(|(i, &u)| if !u { Some(i) } else { None })
            .collect();
        let unmatched_non_ddc: Vec<usize> = probed
            .iter()
            .enumerate()
            .filter_map(|(i, (m, _))| {
                if !m.info.ddc_supported && !m.info.is_internal_wmi {
                    Some(i)
                } else {
                    None
                }
            })
            .collect();

        if unmatched_wmi.len() == 1 && unmatched_non_ddc.len() == 1 {
            let panel = &wmi_panels[unmatched_wmi[0]];
            let mon = &mut probed[unmatched_non_ddc[0]].0;
            mon.info.brightness = VcpFeatureState {
                code: VCP_BRIGHTNESS,
                supported: true,
                current: panel.current.min(panel.max.max(100)),
                max: panel.max.max(100),
            };
            mon.info.is_internal_wmi = true;
            mon.info.wmi_instance = panel.instance_name.clone();
        }
    }

    let mut result: Vec<ManagedMonitor> = probed.into_iter().map(|(m, _)| m).collect();
    result.sort_by_key(|m| (!m.info.is_primary, m.info.id));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor(id: usize, name: &str, is_internal_wmi: bool) -> ManagedMonitor {
        ManagedMonitor {
            info: MonitorInfo {
                id,
                name: name.to_string(),
                brand: if is_internal_wmi { "AUO" } else { "AOC" }.to_string(),
                model_code: name.to_string(),
                gdi_device: format!("\\\\.\\DISPLAY{}", id),
                resolution: "1920x1080".to_string(),
                is_primary: id == 1,
                ddc_supported: !is_internal_wmi,
                brightness: VcpFeatureState {
                    code: VCP_BRIGHTNESS,
                    supported: true,
                    current: 70,
                    max: 100,
                },
                contrast: VcpFeatureState::unsupported(VCP_CONTRAST, 100),
                saturation: VcpFeatureState::unsupported(VCP_SATURATION, 100),
                sharpness: VcpFeatureState::unsupported(VCP_SHARPNESS, 100),
                red_gain: VcpFeatureState::unsupported(VCP_RED_GAIN, 100),
                green_gain: VcpFeatureState::unsupported(VCP_GREEN_GAIN, 100),
                blue_gain: VcpFeatureState::unsupported(VCP_BLUE_GAIN, 100),
                color_temp: VcpFeatureState::unsupported(VCP_COLOR_TEMP, 20),
                volume: VcpFeatureState::unsupported(VCP_VOLUME, 100),
                input_source: VcpFeatureState::unsupported(VCP_INPUT_SOURCE, 30),
                is_internal_wmi,
                wmi_instance: if is_internal_wmi {
                    "DISPLAY\\AUOD2A2\\test_0".to_string()
                } else {
                    String::new()
                },
                os_info: DisplayOsInfo::default(),
                discovered_vcps: Vec::new(),
                capabilities_raw: String::new(),
                mccs_version: String::new(),
                software_lut: SoftwareLutSettings::default(),
                asus: crate::asus_vcp::AsusMonitorState::default(),
                serial_number: String::new(),
                aoc: crate::aoc_vcp::AocMonitorState::default(),
            },
            handle: PhysicalHandleWrap(std::ptr::null_mut()),
        }
    }

    #[test]
    fn reorder_monitors_swaps_and_guards_bounds() {
        let engine = DdcEngine::new();
        {
            let mut guard = engine.monitors.lock().unwrap();
            guard.push(sample_monitor(1, "AOC 24G1WG4", false));
            guard.push(sample_monitor(2, "AUO B156HAN15.H", true));
        }

        let after = engine.reorder_monitors(0, 1);
        assert_eq!(after[0].id, 2);
        assert_eq!(after[1].id, 1);

        let unchanged = engine.reorder_monitors(0, 99);
        assert_eq!(unchanged[0].id, 2);
        assert_eq!(unchanged[1].id, 1);

        {
            let mut guard = engine.monitors.lock().unwrap();
            guard.push(sample_monitor(3, "LG UltraGear", false));
        }
        // Sposta #0 (id 2) in coda (#2): deve traslare [1, 3, 2] e non fare semplice swap
        let shifted = engine.reorder_monitors(0, 2);
        assert_eq!(shifted.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 3, 2]);
    }

    #[test]
    fn sync_all_only_updates_brightness_on_wmi_panels() {
        let engine = DdcEngine::new();
        {
            let mut guard = engine.monitors.lock().unwrap();
            guard.push(sample_monitor(1, "AOC 24G1WG4", false));
            let mut laptop = sample_monitor(2, "AUO B156HAN15.H", true);
            laptop.info.contrast.current = 50;
            guard.push(laptop);
        }

        engine.set_vcp_value(1, VCP_BRIGHTNESS, 42, true);
        engine.set_vcp_value(1, VCP_CONTRAST, 80, true);

        let cached = engine.get_cached_monitors();
        assert_eq!(cached[0].brightness.current, 42);
        assert_eq!(cached[1].brightness.current, 42);
        // Il pannello WMI non supporta contrasto DDC/CI, quindi sync_all non deve alterarlo
        assert_eq!(cached[1].contrast.current, 50);
    }
}
