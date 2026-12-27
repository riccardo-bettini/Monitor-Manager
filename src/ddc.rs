use crate::capabilities_cache::{monitor_cache_key, CachedMonitorCapabilities, CapabilitiesCache};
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
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitors, DisplayConfigGetDeviceInfo,
    GetCapabilitiesStringLength, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, PHYSICAL_MONITOR,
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

impl Drop for PhysicalHandleWrap {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let pm = PHYSICAL_MONITOR {
                    hPhysicalMonitor: self.0,
                    szPhysicalMonitorDescription: [0; 128],
                };
                let _ = DestroyPhysicalMonitors(1, &pm);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

struct ManagedMonitor {
    pub info: MonitorInfo,
    pub handle: Arc<Mutex<PhysicalHandleWrap>>,
}

/// Coda per-monitor con coalescenza latest-wins ordinata per inserimento e priorità mode-switch
struct MonitorActorQueue {
    /// Coppie ordinate per inserimento (vcp_code, valore_piu_recente)
    pending: Vec<(u8, u32)>,
    /// Comandi discreti ordinati che non vanno coalesciti (es. D-Pad GamePlus, Reset)
    discrete: VecDeque<(u8, u32)>,
    shutdown: bool,
}

fn is_mode_or_reset_vcp(code: u8) -> bool {
    matches!(
        code,
        crate::asus_vcp::vcp::FACTORY_RESET
            | crate::asus_vcp::vcp::COLOR_RESET
            | 0x05 // Brightness/Contrast Reset
            | crate::asus_vcp::vcp::COLOR_PRESET
            | crate::asus_vcp::vcp::GAME_VISUAL
            | crate::asus_vcp::vcp::COLOR_SPACE
            | crate::aoc_vcp::vcp::GAME_MODE
    )
}

#[derive(Clone)]
struct MonitorActor {
    queue: Arc<(Mutex<MonitorActorQueue>, Condvar)>,
}

impl MonitorActor {
    fn spawn(
        monitor_id: usize,
        monitors_ref: Arc<Mutex<Vec<ManagedMonitor>>>,
        resync_ref: Arc<Mutex<Option<ResyncCallback>>>,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(MonitorActorQueue {
                pending: Vec::new(),
                discrete: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_queue = Arc::clone(&queue);
        let _ = thread::Builder::new()
            .name(format!("ddc-actor-{}", monitor_id))
            .spawn(move || {
                let mut last_i2c_write: Option<Instant> = None;
                loop {
                    let (next_discrete, next_batch) = {
                        let (lock, cvar) = &*worker_queue;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while q.pending.is_empty() && q.discrete.is_empty() && !q.shutdown {
                            q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        if q.shutdown {
                            return;
                        }
                        let discrete: Vec<(u8, u32)> = q.discrete.drain(..).collect();
                        let coalesced: Vec<(u8, u32)> = q.pending.drain(..).collect();
                        (discrete, coalesced)
                    };

                    // Esegui SEMPRE i cambi modalità/preset/reset PRIMA degli slider continui
                    // così un preset (es. GameVisual 0xDC + Luminosità 0x10) non sovrascrive gli slider!
                    let mut mode_ops = Vec::new();
                    let mut normal_ops = Vec::new();
                    for item in next_discrete.into_iter().chain(next_batch) {
                        if is_mode_or_reset_vcp(item.0) {
                            mode_ops.push(item);
                        } else {
                            normal_ops.push(item);
                        }
                    }
                    let has_both = !mode_ops.is_empty() && !normal_ops.is_empty();

                    let mut need_resync = false;
                    let mut factory_reset_sent = false;
                    for (idx, (vcp_code, value)) in mode_ops
                        .into_iter()
                        .chain(normal_ops)
                        .enumerate()
                    {
                        if let Some(prev) = last_i2c_write {
                            let elapsed = prev.elapsed();
                            let min_gap = Duration::from_millis(45);
                            if elapsed < min_gap {
                                thread::sleep(min_gap - elapsed);
                            }
                        }

                        let target = {
                            let guard = monitors_ref.lock().unwrap_or_else(|e| e.into_inner());
                            guard.iter().find(|m| m.info.id == monitor_id).map(|m| {
                                (
                                    Arc::clone(&m.handle),
                                    m.info.is_internal_wmi,
                                    m.info.name.clone(),
                                )
                            })
                        };

                        if let Some((handle_arc, is_wmi, mon_name)) = target {
                            if !is_wmi {
                                let ok = {
                                    let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
                                    if !h_guard.0.is_null() {
                                        unsafe { SetVCPFeature(h_guard.0, vcp_code, value) != 0 }
                                    } else {
                                        false
                                    }
                                };
                                if !ok {
                                    write_vcp_ddc_hi_fallback(&mon_name, vcp_code, value);
                                }
                                last_i2c_write = Some(Instant::now());
                                if vcp_code == crate::asus_vcp::vcp::FACTORY_RESET {
                                    factory_reset_sent = true;
                                    need_resync = true;
                                } else if is_mode_or_reset_vcp(vcp_code) {
                                    need_resync = true;
                                    // Lascia assestare il firmware del monitor prima di scrivere slider successivi
                                    if has_both && idx == 0 {
                                        thread::sleep(Duration::from_millis(180));
                                    }
                                }
                            }
                        }
                    }

                    if need_resync {
                        thread::sleep(Duration::from_millis(if factory_reset_sent { 1500 } else { 220 }));
                        readback_picture_and_asus(&monitors_ref, monitor_id);
                        let snapshot = {
                            let guard = monitors_ref.lock().unwrap_or_else(|e| e.into_inner());
                            guard.iter().map(|m| m.info.clone()).collect::<Vec<_>>()
                        };
                        let cb_opt = resync_ref.lock().ok().and_then(|g| g.clone());
                        if let Some(cb) = cb_opt {
                            cb(snapshot);
                        }
                    }
                }
            });
        Self { queue }
    }

    fn enqueue_coalesced(&self, vcp_code: u8, value: u32) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = q.pending.iter_mut().find(|(c, _)| *c == vcp_code) {
            entry.1 = value;
        } else {
            q.pending.push((vcp_code, value));
        }
        cvar.notify_one();
    }

    fn enqueue_discrete(&self, vcp_code: u8, value: u32) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.discrete.push_back((vcp_code, value));
        cvar.notify_one();
    }

    fn shutdown(&self) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.shutdown = true;
        cvar.notify_all();
    }
}

type ResyncCallback = Arc<dyn Fn(Vec<MonitorInfo>) + Send + Sync>;

struct WmiCoalescedQueue {
    pending: HashMap<String, u32>,
    shutdown: bool,
}

pub struct DdcEngine {
    monitors: Arc<Mutex<Vec<ManagedMonitor>>>,
    actors: Arc<Mutex<HashMap<usize, MonitorActor>>>,
    wmi_queue: Arc<(Mutex<WmiCoalescedQueue>, Condvar)>,
    on_resync: Arc<Mutex<Option<ResyncCallback>>>,
    last_write_ms: Arc<AtomicU64>,
    last_wmi_write_ms: Arc<AtomicU64>,
}

fn now_epoch_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl DdcEngine {
    pub fn new() -> Self {
        let monitors: Arc<Mutex<Vec<ManagedMonitor>>> = Arc::new(Mutex::new(Vec::new()));
        let actors: Arc<Mutex<HashMap<usize, MonitorActor>>> = Arc::new(Mutex::new(HashMap::new()));
        let wmi_queue = Arc::new((
            Mutex::new(WmiCoalescedQueue {
                pending: HashMap::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let on_resync = Arc::new(Mutex::new(None));
        let last_write_ms = Arc::new(AtomicU64::new(0));
        let last_wmi_write_ms = Arc::new(AtomicU64::new(0));

        let engine = Self {
            monitors: Arc::clone(&monitors),
            actors: Arc::clone(&actors),
            wmi_queue: Arc::clone(&wmi_queue),
            on_resync: Arc::clone(&on_resync),
            last_write_ms: Arc::clone(&last_write_ms),
            last_wmi_write_ms: Arc::clone(&last_wmi_write_ms),
        };

        engine.spawn_wmi_worker();
        engine
    }

    fn get_or_spawn_actor(&self, monitor_id: usize) -> MonitorActor {
        let mut guard = self.actors.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(actor) = guard.get(&monitor_id) {
            return actor.clone();
        }
        let actor = MonitorActor::spawn(
            monitor_id,
            Arc::clone(&self.monitors),
            Arc::clone(&self.on_resync),
        );
        guard.insert(monitor_id, actor.clone());
        actor
    }
}

impl Drop for DdcEngine {
    fn drop(&mut self) {
        {
            let guard = self.actors.lock().unwrap_or_else(|e| e.into_inner());
            for actor in guard.values() {
                actor.shutdown();
            }
        }
        {
            let (lock, cvar) = &*self.wmi_queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.shutdown = true;
            cvar.notify_all();
        }
    }
}

impl DdcEngine {
    pub fn set_resync_callback(&self, cb: ResyncCallback) {
        if let Ok(mut g) = self.on_resync.lock() {
            *g = Some(cb);
        }
    }

    fn spawn_wmi_worker(&self) {
        let wmi_queue_ref = Arc::clone(&self.wmi_queue);
        let last_wmi_write_ref = Arc::clone(&self.last_wmi_write_ms);

        let _ = thread::Builder::new()
            .name("wmi-brightness-worker".into())
            .spawn(move || {
                let mut wmi_session: Option<crate::wmi_brightness::WmiSession> = None;

                loop {
                    let batch: Vec<(String, u32)> = {
                        let (lock, cvar) = &*wmi_queue_ref;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while q.pending.is_empty() && !q.shutdown {
                            q = cvar.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        if q.shutdown {
                            return;
                        }
                        q.pending.drain().collect()
                    };

                    for (wmi_instance, value) in batch {
                        last_wmi_write_ref.store(now_epoch_ms(), Ordering::Relaxed);
                        if wmi_session.is_none() {
                            wmi_session = crate::wmi_brightness::WmiSession::connect();
                        }
                        let failed = if let Some(ref mut session) = wmi_session {
                            !session.set_brightness(&wmi_instance, value)
                        } else {
                            false
                        };
                        if failed {
                            wmi_session = crate::wmi_brightness::WmiSession::connect();
                            if let Some(ref mut session) = wmi_session {
                                let _ = session.set_brightness(&wmi_instance, value);
                            }
                        }
                        last_wmi_write_ref.store(now_epoch_ms(), Ordering::Relaxed);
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
        self.scan_monitors_ordered_with_cache(preferred_order).0
    }

    /// Scansiona i monitor in Fase 1 idratando subito eventuali capability già salvate su disco.
    /// Restituisce `(monitors, all_capabilities_cached)`.
    pub fn scan_monitors_ordered_with_cache(&self, preferred_order: &[String]) -> (Vec<MonitorInfo>, bool) {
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

        let cache = CapabilitiesCache::load();
        let mut all_cached = true;
        for m in &mut discovered {
            if !m.info.is_internal_wmi {
                let has_handle = !m
                    .handle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .0
                    .is_null();
                if has_handle {
                    let key = monitor_cache_key(&m.info);
                    if let Some(entry) = cache.entries.get(&key) {
                        entry.apply_to_monitor(&mut m.info);
                    } else {
                        all_cached = false;
                    }
                }
            }
        }

        {
            let mut actors_guard = self.actors.lock().unwrap_or_else(|e| e.into_inner());
            for (_, actor) in actors_guard.drain() {
                actor.shutdown();
            }
        }
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        *guard = discovered;
        let snapshot = guard.iter().map(|m| m.info.clone()).collect();
        (snapshot, all_cached)
    }

    /// Sposta un monitor nell'ordine personalizzato e restituisce la lista aggiornata
    pub fn reorder_monitors(&self, from_idx: usize, to_idx: usize) -> Vec<MonitorInfo> {
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        if from_idx < guard.len() && to_idx < guard.len() && from_idx != to_idx {
            let item = guard.remove(from_idx);
            guard.insert(to_idx, item);
        }
        guard.iter().map(|m| m.info.clone()).collect()
    }

    /// Restituisce il numero di monitor fisici rilevati
    pub fn monitor_count(&self) -> usize {
        self.monitors.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Restituisce l'elenco dei monitor attualmente in cache senza attendere il bus I2C
    #[allow(dead_code)]
    pub fn get_cached_monitors(&self) -> Vec<MonitorInfo> {
        let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().map(|m| m.info.clone()).collect()
    }

    /// Aggiorna in-place lo stato AOC di un monitor in cache e applica l'eventuale Software LUT
    pub fn update_aoc_state<F>(&self, monitor_id: usize, f: F) -> Vec<MonitorInfo>
    where
        F: FnOnce(&mut crate::aoc_vcp::AocMonitorState) -> Option<SoftwareLutSettings>,
    {
        let mut gdi_and_lut: Option<(String, SoftwareLutSettings)> = None;
        {
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
                if let Some(lut) = f(&mut m.info.aoc) {
                    m.info.software_lut = lut.clone();
                    if !m.info.gdi_device.is_empty() {
                        gdi_and_lut = Some((m.info.gdi_device.clone(), lut));
                    }
                }
            }
        }
        if let Some((gdi, lut)) = gdi_and_lut {
            let _ = apply_software_lut(&gdi, &lut);
        }
        self.get_cached_monitors()
    }

    /// Imposta in modo istantaneo (con coalescing) un valore VCP su un monitor (o su tutti se sync è attivo)
    pub fn set_vcp_value(&self, monitor_id: usize, vcp_code: u8, value: u32, sync_all: bool) {
        self.last_write_ms.store(now_epoch_ms(), Ordering::Relaxed);
        let mut ddc_ids: Vec<usize> = Vec::new();
        let mut wmi_targets: Vec<String> = Vec::new();
        {
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            let source_brand = guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.brand.clone())
                .unwrap_or_default();
            let is_vendor_or_preset = vcp_code >= 0xDC;
            for m in guard.iter_mut() {
                let matched = if m.info.id == monitor_id {
                    true
                } else if sync_all {
                    if is_vendor_or_preset
                        && !source_brand.is_empty()
                        && !m.info.brand.eq_ignore_ascii_case(&source_brand)
                    {
                        false
                    } else {
                        true
                    }
                } else {
                    false
                };
                if !matched {
                    continue;
                }
                if m.info.is_internal_wmi {
                    if vcp_code == VCP_BRIGHTNESS {
                        update_cached_vcp(&mut m.info, vcp_code, value);
                        wmi_targets.push(m.info.wmi_instance.clone());
                    }
                } else {
                    update_cached_vcp(&mut m.info, vcp_code, value);
                    ddc_ids.push(m.info.id);
                }
            }
        }

        if !wmi_targets.is_empty() {
            self.last_wmi_write_ms.store(now_epoch_ms(), Ordering::Relaxed);
            let (lock, cvar) = &*self.wmi_queue;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            for inst in wmi_targets {
                q.pending.insert(inst, value.min(100));
            }
            cvar.notify_one();
        }

        for id in ddc_ids {
            self.get_or_spawn_actor(id).enqueue_coalesced(vcp_code, value);
        }
    }

    /// Invia un comando discreto non coalescito (es. freccia D-Pad GamePlus, Reset) al monitor selezionato
    pub fn send_discrete_vcp(&self, monitor_id: usize, vcp_code: u8, value: u32) {
        self.last_write_ms.store(now_epoch_ms(), Ordering::Relaxed);
        let valid = {
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            self.get_or_spawn_actor(monitor_id).enqueue_discrete(vcp_code, value);
        }
    }

    /// Esegue in background la scoperta completa delle Capabilities MCCS e di tutti i VCP supportati.
    pub fn probe_capabilities_for_all(&self) -> Vec<MonitorInfo> {
        self.probe_capabilities_for_all_checked().0
    }

    /// Esegue il probing completo delle Capabilities MCCS/VCP, aggiorna la cache su disco se necessario
    /// e restituisce `(monitors, any_ui_changed)`.
    pub fn probe_capabilities_for_all_checked(&self) -> (Vec<MonitorInfo>, bool) {
        let targets: Vec<(usize, Arc<Mutex<PhysicalHandleWrap>>, String, String, bool)> = {
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|m| !m.info.is_internal_wmi)
                .filter_map(|m| {
                    let has_handle = !m
                        .handle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                        .is_null();
                    if has_handle {
                        Some((
                            m.info.id,
                            Arc::clone(&m.handle),
                            m.info.brand.clone(),
                            m.info.model_code.clone(),
                            m.info.ddc_supported,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };

        // Leggiamo prima le capabilities via Win32 Dxva2; ricorriamo a ddc-hi solo se qualche monitor non le espone
        let mut initial_caps: HashMap<usize, String> = HashMap::new();
        let mut any_missing_caps = false;
        for (id, handle_arc, _, _, _) in &targets {
            let s = {
                let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
                read_capabilities_string(h_guard.0).unwrap_or_default()
            };
            if s.is_empty() {
                any_missing_caps = true;
            }
            initial_caps.insert(*id, s);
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
        for (id, handle_arc, brand, model_code, _already_ddc) in targets {
            let fallback_pool = hi_caps_fallback.clone();
            let pre_caps = initial_caps.remove(&id).unwrap_or_default();
            joins.push(thread::spawn(move || {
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

                    let (vcp, raw_max) = {
                        let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
                        read_vcp_raw(h_guard.0, code, 100)
                    };
                    let enums: Vec<u16> = cap_values
                        .map(|m| m.keys().map(|&k| k as u16).collect())
                        .unwrap_or_default();
                    if vcp.supported {
                        asus_readings.push((code, vcp.current, raw_max, enums.clone()));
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

        let mut disk_cache = CapabilitiesCache::load();
        let mut any_ui_changed = false;
        let mut cache_dirty = false;

        let snapshot: Vec<MonitorInfo> = {
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            for (id, raw_caps, mccs_ver, vcps, asus_readings) in results {
                if let Some(m) = guard.iter_mut().find(|m| m.info.id == id) {
                    let prev_snapshot = CachedMonitorCapabilities::from_monitor(&m.info);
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

                    if !prev_snapshot.matches_monitor(&m.info) {
                        any_ui_changed = true;
                    }

                    let key = monitor_cache_key(&m.info);
                    let disk_matches = disk_cache
                        .entries
                        .get(&key)
                        .is_some_and(|existing| existing.matches_monitor(&m.info));
                    if !disk_matches {
                        disk_cache
                            .entries
                            .insert(key, CachedMonitorCapabilities::from_monitor(&m.info));
                        cache_dirty = true;
                    }
                }
            }
            guard.iter().map(|m| m.info.clone()).collect()
        };

        if cache_dirty {
            let _ = disk_cache.save();
        }
        (snapshot, any_ui_changed)
    }

    pub fn set_monitor_refresh_rate(&self, monitor_id: usize, hz: u32) -> Result<Vec<MonitorInfo>, String> {
        let gdi_device = {
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_refresh_rate(&gdi_device, hz)?;
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.current_refresh_rate = cur_hz;
            m.info.os_info.available_refresh_rates = avail;
            if cur_hz > 0 {
                let base_res = m
                    .info
                    .resolution
                    .split_once(" | ")
                    .map(|(b, _)| b)
                    .unwrap_or(&m.info.resolution)
                    .to_string();
                m.info.resolution = format!("{} | {}Hz", base_res, cur_hz);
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
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_display_mode(&gdi_device, width, height, hz)?;
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let (cur_w, cur_h, orient_deg, avail_modes) = query_display_modes(&gdi_device);
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_orientation(&gdi_device, degrees)?;
        let (cur_w, cur_h, orient_deg, avail_modes) = query_display_modes(&gdi_device);
        let (cur_hz, avail) = query_refresh_rates(&gdi_device);
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_hdr_enabled(&gdi_device, enabled)?;
        let hdr_map = query_hdr_map();
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|m| m.info.id == monitor_id)
                .map(|m| m.info.gdi_device.clone())
                .ok_or_else(|| "Monitor non trovato".to_string())?
        };
        set_dpi_scale(&gdi_device, pct)?;
        let (cur_dpi, avail_dpi) = query_dpi_scale(&gdi_device);
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = guard.iter_mut().find(|m| m.info.id == monitor_id) {
            m.info.os_info.dpi_scale_pct = cur_dpi;
            m.info.os_info.available_dpi_scales = avail_dpi;
        }
        Ok(guard.iter().map(|m| m.info.clone()).collect())
    }

    /// Aggiorna istantaneamente la luminosità WMI in cache quando arriva un evento da Fn / Windows
    pub fn update_wmi_brightness_cached(&self, instance_name: &str, level: u32) -> Option<Vec<(usize, u32)>> {
        if now_epoch_ms().saturating_sub(self.last_wmi_write_ms.load(Ordering::Relaxed)) < 750 {
            return None;
        }
        let mut updates = Vec::new();
        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        for m in guard.iter_mut() {
            if m.info.is_internal_wmi {
                let matches = instance_name.is_empty()
                    || m.info.wmi_instance.eq_ignore_ascii_case(instance_name)
                    || crate::wmi_brightness::matches_device_path(&m.info.wmi_instance, instance_name);
                let clamped = level.min(m.info.brightness.max.max(100));
                if matches && m.info.brightness.current != clamped {
                    m.info.brightness.current = clamped;
                    updates.push((m.info.id, clamped));
                }
            }
        }
        if updates.is_empty() {
            None
        } else {
            Some(updates)
        }
    }

    /// Sincronizza in modo leggero le impostazioni OS/Windows (HDR, Hz, Risoluzione, Orientamento, DPI, WMI brightness)
    pub fn sync_os_display_state(&self) -> Option<Vec<MonitorInfo>> {
        let (gdi_targets, has_wmi): (Vec<(usize, String)>, bool) = {
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            let targets = guard
                .iter()
                .filter(|m| !m.info.gdi_device.is_empty())
                .map(|m| (m.info.id, m.info.gdi_device.clone()))
                .collect();
            let wmi = guard.iter().any(|m| m.info.is_internal_wmi);
            (targets, wmi)
        };

        let hdr_map = query_hdr_map();
        let wmi_panels = if has_wmi {
            crate::wmi_brightness::query_wmi_panels()
        } else {
            Vec::new()
        };

        let mut os_snapshots: HashMap<usize, (u32, u32, u32, u32, u32)> = HashMap::new();
        for (id, gdi) in gdi_targets {
            // Lettura ultra-leggera (1 sola EnumDisplaySettingsExW, zero enumerazione 4096 modalità!)
            let (cur_w, cur_h, cur_hz, orient_deg) =
                crate::win_display::query_current_display_settings(&gdi).unwrap_or((0, 0, 0, 0));
            let (cur_dpi, _) = query_dpi_scale(&gdi);
            os_snapshots.insert(id, (cur_hz, cur_w, cur_h, orient_deg, cur_dpi));
        }

        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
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
                if let Some(&(cur_hz, cur_w, cur_h, orient_deg, cur_dpi)) = os_snapshots.get(&m.info.id) {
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
            }

            if m.info.is_internal_wmi {
                let recently_written = now_epoch_ms()
                    .saturating_sub(self.last_wmi_write_ms.load(Ordering::Relaxed))
                    < 1500;
                if !recently_written {
                    if let Some(panel) = wmi_panels.iter().find(|p| {
                        p.instance_name.eq_ignore_ascii_case(&m.info.wmi_instance)
                            || crate::wmi_brightness::matches_device_path(
                                &p.instance_name,
                                &m.info.wmi_instance,
                            )
                    }) {
                        if m.info.brightness.current != panel.current {
                            m.info.brightness.current = panel.current;
                            changed = true;
                        }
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

        let (handle_arc, codes) = {
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            let m = guard.iter().find(|m| m.info.id == monitor_id)?;
            if m.info.is_internal_wmi || !m.info.ddc_supported {
                return None;
            }
            if m.handle.lock().unwrap_or_else(|e| e.into_inner()).0.is_null() {
                return None;
            }
            // Interroga SOLO i VCP realmente supportati sul monitor (zero timeout I2C su registri inesistenti)
            let mut codes = Vec::with_capacity(20);
            if m.info.brightness.supported { codes.push(VCP_BRIGHTNESS); }
            if m.info.contrast.supported { codes.push(VCP_CONTRAST); }
            if m.info.color_temp.supported { codes.push(VCP_COLOR_TEMP); }
            if m.info.red_gain.supported { codes.push(VCP_RED_GAIN); }
            if m.info.green_gain.supported { codes.push(VCP_GREEN_GAIN); }
            if m.info.blue_gain.supported { codes.push(VCP_BLUE_GAIN); }
            if m.info.input_source.supported { codes.push(VCP_INPUT_SOURCE); }
            if m.info.volume.supported { codes.push(VCP_VOLUME); }
            if m.info.sharpness.supported { codes.push(VCP_SHARPNESS); }
            if m.info.saturation.supported { codes.push(VCP_SATURATION); }
            if m.info.asus.is_asus {
                if m.info.asus.gamevisual_supported { codes.push(crate::asus_vcp::vcp::GAME_VISUAL); }
                if m.info.asus.aspect_control_supported { codes.push(crate::asus_vcp::vcp::ASPECT_CONTROL); }
                if m.info.asus.variable_od_supported { codes.push(crate::asus_vcp::vcp::VARIABLE_OD); }
                if m.info.asus.blue_light_supported { codes.push(m.info.asus.blue_light_vcp); }
                if m.info.asus.shadow_boost_supported { codes.push(m.info.asus.shadow_boost_vcp); }
                if m.info.asus.dynamic_shadow_boost_supported { codes.push(m.info.asus.dynamic_shadow_boost_vcp); }
                if m.info.asus.elmb_supported { codes.push(crate::asus_vcp::vcp::ELMB); }
                if m.info.asus.vrr_supported { codes.push(m.info.asus.vrr_vcp); }
                if m.info.asus.color_space_supported { codes.push(crate::asus_vcp::vcp::COLOR_SPACE); }
                if m.info.asus.uniform_brightness_supported { codes.push(crate::asus_vcp::vcp::UNIFORM_BRIGHTNESS); }
                if m.info.asus.oled_anti_flicker_supported { codes.push(crate::asus_vcp::vcp::OLED_ANTI_FLICKER); }
            } else if m.info.aoc.is_aoc {
                if m.info.aoc.eco_hw { codes.push(crate::aoc_vcp::vcp::ECO_MODE); }
                if m.info.aoc.gamma_hw { codes.push(crate::aoc_vcp::vcp::GAMMA); }
                if m.info.aoc.dcr_hw { codes.push(crate::aoc_vcp::vcp::DCR); }
                if m.info.aoc.game_mode_hw { codes.push(crate::aoc_vcp::vcp::GAME_MODE); }
                if m.info.aoc.shadow_control_hw { codes.push(crate::aoc_vcp::vcp::SHADOW_CONTROL); }
                if m.info.aoc.low_blue_hw { codes.push(crate::aoc_vcp::vcp::LOW_BLUE); }
                if m.info.aoc.overdrive_hw { codes.push(crate::aoc_vcp::vcp::OVERDRIVE); }
                codes.push(crate::aoc_vcp::vcp::AUDIO_MUTE);
            }
            (Arc::clone(&m.handle), codes)
        };

        let mut readings = Vec::new();
        {
            let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
            if h_guard.0.is_null() {
                return None;
            }
            for c in codes {
                // Bail early if a user write started while we were polling
                if self.last_write_ms.load(Ordering::Relaxed) != last_w {
                    return None;
                }
                let v = read_vcp(h_guard.0, c, 100);
                if v.supported {
                    readings.push((c, v.current));
                }
            }
        }
        if readings.is_empty() || self.last_write_ms.load(Ordering::Relaxed) != last_w {
            return None;
        }

        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        let m = guard.iter_mut().find(|m| m.info.id == monitor_id)?;
        let mut changed = false;
        for (code, val) in readings {
            if update_cached_vcp(&mut m.info, code, val) {
                changed = true;
            }
        }

        if changed {
            Some(guard.iter().map(|m| m.info.clone()).collect())
        } else {
            None
        }
    }

    /// Forza una rilettura hardware completa (OS + DDC/CI) di tutti i monitor, ignorando debounce `last_write_ms`.
    pub fn refresh_all_monitors_live(&self) -> Vec<MonitorInfo> {
        let _ = self.sync_os_display_state();

        let targets: Vec<(usize, Arc<Mutex<PhysicalHandleWrap>>, bool, bool, u8, u8, u8, Vec<u8>)> = {
            let guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter(|m| !m.info.is_internal_wmi && m.info.ddc_supported)
                .map(|m| {
                    let extra_codes: Vec<u8> = m
                        .info
                        .discovered_vcps
                        .iter()
                        .filter(|v| !matches!(v.code, 0x04 | 0x05 | 0x06 | 0x08 | 0x0A | 0xFA))
                        .map(|v| v.code)
                        .collect();
                    (
                        m.info.id,
                        Arc::clone(&m.handle),
                        m.info.asus.is_asus,
                        m.info.aoc.is_aoc,
                        m.info.asus.vrr_vcp,
                        m.info.asus.shadow_boost_vcp,
                        m.info.asus.blue_light_vcp,
                        extra_codes,
                    )
                })
                .collect()
        };

        let mut all_readings: Vec<(usize, Vec<(u8, u32)>)> = Vec::with_capacity(targets.len());
        for (mid, handle_arc, is_asus, is_aoc, asus_vrr_vcp, asus_sb_vcp, asus_bl_vcp, extra_codes) in targets {
            let mut codes = vec![
                VCP_BRIGHTNESS,
                VCP_CONTRAST,
                VCP_COLOR_TEMP,
                VCP_RED_GAIN,
                VCP_GREEN_GAIN,
                VCP_BLUE_GAIN,
                VCP_INPUT_SOURCE,
                VCP_VOLUME,
                VCP_SHARPNESS,
                VCP_SATURATION,
                crate::asus_vcp::vcp::GAMMA,
                crate::asus_vcp::vcp::ASPECT_CONTROL,
                crate::aoc_vcp::vcp::AUDIO_MUTE,
                crate::asus_vcp::vcp::GAME_VISUAL,
            ];
            if is_asus {
                codes.extend_from_slice(&[
                    crate::asus_vcp::vcp::VARIABLE_OD,
                    asus_bl_vcp,
                    asus_sb_vcp,
                    crate::asus_vcp::vcp::DYNAMIC_SHADOW_BOOST,
                    crate::asus_vcp::vcp::ELMB,
                    asus_vrr_vcp,
                    crate::asus_vcp::vcp::COLOR_SPACE,
                    crate::asus_vcp::vcp::UNIFORM_BRIGHTNESS,
                    crate::asus_vcp::vcp::OLED_ANTI_FLICKER,
                    crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR,
                ]);
            } else if is_aoc {
                codes.extend_from_slice(&[
                    crate::aoc_vcp::vcp::DCR,
                    crate::aoc_vcp::vcp::GAME_MODE,
                    crate::aoc_vcp::vcp::SHADOW_CONTROL,
                    crate::aoc_vcp::vcp::LOW_BLUE,
                    crate::aoc_vcp::vcp::OVERDRIVE,
                ]);
            }
            for c in extra_codes {
                if !codes.contains(&c) {
                    codes.push(c);
                }
            }

            let mut readings = Vec::new();
            let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
            if !h_guard.0.is_null() {
                for c in codes {
                    let v = read_vcp(h_guard.0, c, 100);
                    if v.supported {
                        readings.push((c, v.current));
                    }
                }
            }
            all_readings.push((mid, readings));
        }

        let mut guard = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        for (mid, readings) in all_readings {
            if let Some(m) = guard.iter_mut().find(|m| m.info.id == mid) {
                for (code, val) in readings {
                    update_cached_vcp(&mut m.info, code, val);
                }
            }
        }
        guard.iter().map(|m| m.info.clone()).collect()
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

fn update_cached_vcp(info: &mut MonitorInfo, vcp_code: u8, value: u32) -> bool {
    let mut changed = false;
    for dv in &mut info.discovered_vcps {
        if dv.code == vcp_code {
            let next_val = if dv.is_continuous {
                value.min(dv.max.max(1))
            } else {
                value
            };
            if dv.current != next_val {
                dv.current = next_val;
                changed = true;
            }
        }
    }

    if info.asus.is_asus {
        match vcp_code {
            crate::asus_vcp::vcp::GAME_VISUAL => {
                let gv = crate::asus_vcp::GameVisualMode::from_vcp_value(value) as i32;
                if info.asus.gamevisual_mode != gv {
                    info.asus.gamevisual_mode = gv;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::VARIABLE_OD => {
                if info.asus.variable_od != value {
                    info.asus.variable_od = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::BLUE_LIGHT_FILTER => {
                if info.asus.blue_light_filter != value {
                    info.asus.blue_light_filter = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::ELMB => {
                if info.asus.elmb != value {
                    info.asus.elmb = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::OLED_ANTI_FLICKER => {
                if info.asus.oled_anti_flicker != value {
                    info.asus.oled_anti_flicker = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::SHADOW_BOOST | crate::asus_vcp::vcp::SHADOW_BOOST_ALT => {
                if vcp_code == info.asus.shadow_boost_vcp && info.asus.shadow_boost != value {
                    info.asus.shadow_boost = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::DYNAMIC_SHADOW_BOOST => {
                let next = value > 0;
                if info.asus.dynamic_shadow_boost != next {
                    info.asus.dynamic_shadow_boost = next;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::FRAME_RATE_BOOST => {
                let next = value > 0;
                if info.asus.frame_rate_boost != next {
                    info.asus.frame_rate_boost = next;
                    changed = true;
                }
            }
            code if code == info.asus.vrr_vcp => {
                let next = (value & 0xFF) > 0;
                if info.asus.vrr_enabled != next {
                    info.asus.vrr_enabled = next;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::UNIFORM_BRIGHTNESS => {
                let next = value > 0;
                if info.asus.uniform_brightness != next {
                    info.asus.uniform_brightness = next;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::ASPECT_CONTROL => {
                if info.asus.aspect_control != value {
                    info.asus.aspect_control = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::COLOR_SPACE => {
                if info.asus.color_space != value {
                    info.asus.color_space = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR => {
                let next = info.asus.crosshair_vcp_to_ui(value);
                if info.asus.crosshair_style != next {
                    info.asus.crosshair_style = next;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::GAMEPLUS_TIMER => {
                if info.asus.timer_preset != value {
                    info.asus.timer_preset = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::GAMEPLUS_FPS_COUNTER => {
                if info.asus.fps_counter_mode != value {
                    info.asus.fps_counter_mode = value;
                    changed = true;
                }
            }
            crate::asus_vcp::vcp::GAMEPLUS_ALIGNMENT => {
                let next = value > 0;
                if info.asus.alignment_enabled != next {
                    info.asus.alignment_enabled = next;
                    changed = true;
                }
            }
            _ => {}
        }
    }

    if info.aoc.is_aoc {
        match vcp_code {
            crate::aoc_vcp::vcp::ECO_MODE => {
                if info.aoc.eco_hw {
                    let next = info.aoc.eco_vcp_to_ui_instance(value);
                    if info.aoc.eco_mode != next {
                        info.aoc.eco_mode = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::LOW_BLUE => {
                if info.aoc.low_blue_hw {
                    let next = value as i32;
                    if info.aoc.low_blue_mode != next {
                        info.aoc.low_blue_mode = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::OVERDRIVE => {
                if info.aoc.overdrive_hw {
                    let next = value as i32;
                    if info.aoc.overdrive != next {
                        info.aoc.overdrive = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::GAME_MODE => {
                if info.aoc.game_mode_hw {
                    let next = value as i32;
                    if info.aoc.game_mode != next {
                        info.aoc.game_mode = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::DCB_MODE => {
                if info.aoc.dcb_hw {
                    let next = value as i32;
                    if info.aoc.dcb_mode != next {
                        info.aoc.dcb_mode = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::SHADOW_CONTROL => {
                if info.aoc.shadow_control_hw {
                    let next = value as i32;
                    if info.aoc.shadow_control != next {
                        info.aoc.shadow_control = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::DIAL_POINT => {
                if info.aoc.dial_point_hw {
                    let next = value > 0;
                    if info.aoc.dial_point_enabled != next {
                        info.aoc.dial_point_enabled = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::IMAGE_RATIO => {
                if info.aoc.image_ratio != value {
                    info.aoc.image_ratio = value;
                    changed = true;
                }
            }
            crate::aoc_vcp::vcp::DCR => {
                if info.aoc.dcr_hw {
                    let next = value > 0;
                    if info.aoc.dcr_enabled != next {
                        info.aoc.dcr_enabled = next;
                        changed = true;
                    }
                }
            }
            crate::aoc_vcp::vcp::GAMMA => {
                if info.aoc.gamma_hw {
                    let next = crate::aoc_vcp::AocMonitorState::decode_gamma_vcp(value);
                    if info.aoc.gamma_mode != next {
                        info.aoc.gamma_mode = next;
                        changed = true;
                    }
                }
            }
            _ => {}
        }
    }

    match vcp_code {
        crate::aoc_vcp::vcp::AUDIO_MUTE => {
            let next = (value & 0xFF) == 1;
            if info.aoc.audio_mute != next {
                info.aoc.audio_mute = next;
                changed = true;
            }
        }
        crate::aoc_vcp::vcp::INPUT_SOURCE if info.aoc.is_aoc => {
            let next = (value & 0xFF) == 1;
            if info.aoc.dsub_available != next {
                info.aoc.dsub_available = next;
                changed = true;
            }
        }
        _ => {}
    }

    let is_discrete_std = matches!(vcp_code, VCP_INPUT_SOURCE | VCP_COLOR_TEMP);
    let feature = match vcp_code {
        VCP_BRIGHTNESS => &mut info.brightness,
        VCP_CONTRAST => &mut info.contrast,
        VCP_SATURATION => &mut info.saturation,
        VCP_SHARPNESS => {
            if info.asus.is_asus && info.asus.vivid_pixel != value {
                info.asus.vivid_pixel = value;
                changed = true;
            }
            &mut info.sharpness
        }
        VCP_RED_GAIN => &mut info.red_gain,
        VCP_GREEN_GAIN => &mut info.green_gain,
        VCP_BLUE_GAIN => &mut info.blue_gain,
        VCP_COLOR_TEMP => &mut info.color_temp,
        VCP_VOLUME => &mut info.volume,
        VCP_INPUT_SOURCE => &mut info.input_source,
        _ => return changed,
    };
    let next_val = if is_discrete_std {
        value
    } else {
        value.min(feature.max.max(1))
    };
    if feature.current != next_val {
        feature.current = next_val;
        changed = true;
    }
    changed
}

fn write_vcp_ddc_hi_fallback(mon_name: &str, vcp_code: u8, value: u32) {
    use ddc::Ddc;
    let Ok(val_u16) = u16::try_from(value) else {
        return;
    };
    let needle = mon_name.to_uppercase();
    let _ = std::panic::catch_unwind(|| {
        for mut d in ddc_hi::Display::enumerate() {
            let model = d
                .info
                .model_name
                .as_deref()
                .unwrap_or("")
                .to_uppercase();
            if !model.is_empty() && needle.contains(&model) {
                if d.handle.set_vcp_feature(vcp_code, val_u16).is_ok() {
                    break;
                }
            }
        }
    });
}

fn readback_picture_and_asus(monitors_ref: &Arc<Mutex<Vec<ManagedMonitor>>>, monitor_id: usize) {
    let info_tuple = {
        let guard = monitors_ref.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().find(|m| m.info.id == monitor_id).map(|m| {
            (
                Arc::clone(&m.handle),
                m.info.asus.is_asus,
                m.info.aoc.is_aoc,
                m.info.asus.vrr_vcp,
                m.info.asus.shadow_boost_vcp,
                m.info.asus.blue_light_vcp,
            )
        })
    };
    let Some((handle_arc, is_asus, is_aoc, asus_vrr_vcp, asus_sb_vcp, asus_bl_vcp)) = info_tuple else {
        return;
    };
    let mut codes = vec![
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
        crate::asus_vcp::vcp::ASPECT_CONTROL,
        crate::asus_vcp::vcp::GAME_VISUAL,
    ];
    if is_asus {
        codes.extend_from_slice(&[
            crate::asus_vcp::vcp::VARIABLE_OD,
            crate::asus_vcp::vcp::FRAME_RATE_BOOST,
            asus_sb_vcp,
            crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR,
            crate::asus_vcp::vcp::GAMEPLUS_TIMER,
            asus_bl_vcp,
            crate::asus_vcp::vcp::DYNAMIC_SHADOW_BOOST,
            crate::asus_vcp::vcp::COLOR_SPACE,
            crate::asus_vcp::vcp::ELMB,
            asus_vrr_vcp,
            crate::asus_vcp::vcp::OLED_ANTI_FLICKER,
        ]);
    } else if is_aoc {
        codes.extend_from_slice(&[
            crate::aoc_vcp::vcp::DCR,
            crate::aoc_vcp::vcp::LOW_BLUE,
            crate::aoc_vcp::vcp::OVERDRIVE,
            crate::aoc_vcp::vcp::GAME_MODE,
            crate::aoc_vcp::vcp::DCB_MODE,
            crate::aoc_vcp::vcp::SHADOW_CONTROL,
        ]);
    }
    let mut updates = Vec::new();
    {
        let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
        if h_guard.0.is_null() {
            return;
        }
        for code in codes {
            let v = read_vcp(h_guard.0, code, 100);
            if v.supported {
                updates.push((code, v.current));
            }
        }
    }
    if updates.is_empty() {
        return;
    }
    let mut guard = monitors_ref.lock().unwrap_or_else(|e| e.into_inner());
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
    let Some(paths) = crate::win_display::query_active_display_paths() else {
        return map;
    };
    unsafe {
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
            if hw_id.chars().count() >= 3 {
                pnp_code = hw_id.chars().take(3).collect();
                if raw_model.is_empty() && hw_id.chars().count() > 3 {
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

fn read_vcp_raw(handle: HANDLE, code: u8, default_max: u32) -> (VcpFeatureState, u32) {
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
            // Molti firmware restituiscono flag ausiliari nel byte alto (SH) per codici discreti/vendor 8-bit.
            // Preserviamo i 16-bit solo sui codici nativamente 16-bit (0x0C, 0x72, 0xAC, 0xAE, 0xDF).
            let is_16bit_code = matches!(code, 0x0C | 0x72 | 0xAC | 0xAE | 0xDF);
            let clean_cur = if !is_16bit_code
                && matches!(code, 0x14 | 0x60 | 0x86 | 0x8D | 0xDC | 0xE0..=0xFF)
            {
                current & 0xFF
            } else {
                current
            };
            let safe_max = if max == 0 {
                default_max.max(clean_cur).max(1)
            } else if clean_cur == 0xFE || clean_cur == 0xFFFF {
                // Non gonfiare max su valori sentinella di non-supporto (es. 0xFE su ASUS ELMB)
                max.max(1)
            } else {
                max.max(clean_cur).max(1)
            };
            (
                VcpFeatureState {
                    code,
                    supported: true,
                    current: clean_cur,
                    max: safe_max,
                },
                max,
            )
        } else {
            (VcpFeatureState::unsupported(code, default_max), 0)
        }
    }
}

fn read_vcp(handle: HANDLE, code: u8, default_max: u32) -> VcpFeatureState {
    read_vcp_raw(handle, code, default_max).0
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
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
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
    }));
    res.unwrap_or(0)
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
    let mut handles_to_probe: Vec<(usize, EnumMonitorEntry, Arc<Mutex<PhysicalHandleWrap>>, String)> = Vec::new();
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
                        let handle_arc = Arc::new(Mutex::new(PhysicalHandleWrap(pm.hPhysicalMonitor)));
                        handles_to_probe.push((
                            next_id,
                            EnumMonitorEntry {
                                hmonitor: entry.hmonitor,
                                gdi_device: entry.gdi_device.clone(),
                                resolution: entry.resolution.clone(),
                                is_primary: entry.is_primary,
                            },
                            handle_arc,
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
    for (idx, (id, entry, handle_arc, desc)) in handles_to_probe.into_iter().enumerate() {
        let edid = edid_map.get(&entry.gdi_device).cloned();
        let edid_path = edid
            .as_ref()
            .map(|e| e.device_path.clone())
            .unwrap_or_default();
        let hdr_entry = hdr_map.get(&entry.gdi_device).copied().unwrap_or((false, false));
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

        let is_known_wmi_panel = !edid_path.is_empty()
            && wmi_panels
                .iter()
                .any(|p| crate::wmi_brightness::matches_device_path(&p.instance_name, &edid_path));

        join_handles.push(thread::spawn(move || {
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

            // Salta i 10 probe I2C DDC/CI sui pannelli laptop interni WMI (evita 300-1000ms di timeout all'avvio!)
            let (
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
            ) = if is_known_wmi_panel {
                (
                    VcpFeatureState::unsupported(VCP_BRIGHTNESS, 100),
                    VcpFeatureState::unsupported(VCP_CONTRAST, 100),
                    VcpFeatureState::unsupported(VCP_SATURATION, 100),
                    VcpFeatureState::unsupported(VCP_SHARPNESS, 100),
                    VcpFeatureState::unsupported(VCP_RED_GAIN, 100),
                    VcpFeatureState::unsupported(VCP_GREEN_GAIN, 100),
                    VcpFeatureState::unsupported(VCP_BLUE_GAIN, 100),
                    VcpFeatureState::unsupported(VCP_COLOR_TEMP, 20),
                    VcpFeatureState::unsupported(VCP_VOLUME, 100),
                    VcpFeatureState::unsupported(VCP_INPUT_SOURCE, 30),
                )
            } else {
                let h_guard = handle_arc.lock().unwrap_or_else(|e| e.into_inner());
                let h = h_guard.0;
                (
                    read_vcp(h, VCP_BRIGHTNESS, 100),
                    read_vcp(h, VCP_CONTRAST, 100),
                    read_vcp(h, VCP_SATURATION, 100),
                    read_vcp(h, VCP_SHARPNESS, 100),
                    read_vcp(h, VCP_RED_GAIN, 100),
                    read_vcp(h, VCP_GREEN_GAIN, 100),
                    read_vcp(h, VCP_BLUE_GAIN, 100),
                    read_vcp(h, VCP_COLOR_TEMP, 20),
                    read_vcp(h, VCP_VOLUME, 100),
                    read_vcp(h, VCP_INPUT_SOURCE, 30),
                )
            };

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
                    handle: handle_arc,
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
        // WmiMonitorBrightness espone esclusivamente i pannelli interni (eDP/LVDS), quindi
        // il match deterministico ha precedenza anche se il driver GPU risponde in modo fittizio al DDC/CI.
        for (mon, edid_path) in &mut probed {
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
            handle: Arc::new(Mutex::new(PhysicalHandleWrap(std::ptr::null_mut()))),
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

    #[test]
    fn update_cached_vcp_skips_input_clamping_and_isolates_brands() {
        let mut aoc = sample_monitor(1, "AOC 24G1WG4", false);
        aoc.info.aoc.is_aoc = true;
        aoc.info.asus.is_asus = false;
        aoc.info.input_source.max = 4; // non-continuous max count, must NOT clamp 0x11 (HDMI-1)
        update_cached_vcp(&mut aoc.info, VCP_INPUT_SOURCE, 0x11);
        assert_eq!(aoc.info.input_source.current, 0x11);

        // ASUS VCP 0xDC on an AOC monitor must update AOC eco_mode, not ASUS gamevisual_mode
        aoc.info.asus.gamevisual_mode = 2;
        aoc.info.aoc.eco_hw = true;
        update_cached_vcp(&mut aoc.info, 0xDC, 0x0B);
        assert_eq!(aoc.info.asus.gamevisual_mode, 2);
        assert_eq!(aoc.info.aoc.eco_mode, 1);
    }

    #[test]
    fn update_aoc_state_and_sync_all_isolate_brands() {
        let engine = DdcEngine::new();
        {
            let mut guard = engine.monitors.lock().unwrap();
            let mut aoc = sample_monitor(1, "AOC 24G1WG4", false);
            aoc.info.aoc.is_aoc = true;
            let mut asus = sample_monitor(2, "ASUS VG27WQ3B", false);
            asus.info.brand = "ASUS".to_string();
            asus.info.asus.is_asus = true;
            asus.info.asus.gamevisual_mode = 2;
            guard.push(aoc);
            guard.push(asus);
        }

        engine.update_aoc_state(1, |st| {
            st.low_blue_mode = 3;
            None
        });
        let cached = engine.get_cached_monitors();
        assert_eq!(cached[0].aoc.low_blue_mode, 3);

        // sync_all with vendor VCP >= 0xDC from AOC must NOT overwrite ASUS monitor state
        engine.set_vcp_value(1, 0xDC, 0x0C, true);
        let after = engine.get_cached_monitors();
        assert_eq!(after[1].asus.gamevisual_mode, 2);
    }
}
