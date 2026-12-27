//! Multi-Monitor Selective Presets (`%APPDATA%\MonitorManager\presets.json`).
//! Each preset has a custom name, a standard vector icon id, and per-monitor selective settings.

use crate::ddc::{
    DdcEngine, MonitorInfo, VCP_BRIGHTNESS, VCP_CONTRAST, VCP_INPUT_SOURCE, VCP_SHARPNESS,
    VCP_VOLUME,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

pub const PRESET_ICONS: &[&str] = &[
    "monitor", "gaming", "work", "cinema", "moon", "sun", "bolt", "star",
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MonitorPresetTarget {
    pub monitor_name: String,
    pub enabled: bool,

    pub brightness_on: bool,
    pub brightness: u32,

    pub contrast_on: bool,
    pub contrast: u32,

    pub sharpness_on: bool,
    pub sharpness: u32,

    pub volume_on: bool,
    pub volume: u32,

    pub input_source_on: bool,
    pub input_source: u32,

    pub game_visual_on: bool,
    pub game_visual: u32,

    pub blue_light_on: bool,
    pub blue_light: u32,

    pub aspect_control_on: bool,
    pub aspect_control: u32,

    pub hdr_on: bool,
    pub hdr_enabled: bool,

    pub refresh_rate_on: bool,
    pub refresh_rate: u32,

    pub orientation_on: bool,
    pub orientation_deg: u32,

    pub dpi_scale_on: bool,
    pub dpi_scale_pct: u32,
}

impl MonitorPresetTarget {
    pub fn from_live_monitor(m: &MonitorInfo) -> Self {
        Self {
            monitor_name: m.name.clone(),
            enabled: true,
            brightness_on: m.brightness.supported,
            brightness: m.brightness.current.min(100),
            contrast_on: false,
            contrast: m.contrast.current.min(100),
            sharpness_on: false,
            sharpness: m.sharpness.current.min(100),
            volume_on: false,
            volume: m.volume.current.min(100),
            input_source_on: false,
            input_source: m.input_source.current,
            game_visual_on: false,
            game_visual: m.asus.gamevisual_mode.max(1) as u32,
            blue_light_on: false,
            blue_light: m.asus.blue_light_filter.min(4),
            aspect_control_on: false,
            aspect_control: if m.asus.aspect_control > 0 {
                m.asus.aspect_control
            } else {
                2
            },
            hdr_on: false,
            hdr_enabled: m.os_info.hdr_enabled,
            refresh_rate_on: false,
            refresh_rate: m.os_info.current_refresh_rate,
            orientation_on: false,
            orientation_deg: m.os_info.orientation_deg,
            dpi_scale_on: false,
            dpi_scale_pct: if m.os_info.dpi_scale_pct > 0 {
                m.os_info.dpi_scale_pct
            } else {
                100
            },
        }
    }

    pub fn active_param_count(&self) -> usize {
        if !self.enabled {
            return 0;
        }
        [
            self.brightness_on,
            self.contrast_on,
            self.sharpness_on,
            self.volume_on,
            self.input_source_on,
            self.game_visual_on,
            self.blue_light_on,
            self.aspect_control_on,
            self.hdr_on,
            self.refresh_rate_on,
            self.orientation_on,
            self.dpi_scale_on,
        ]
        .into_iter()
        .filter(|&b| b)
        .count()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MultiMonitorPreset {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub targets: Vec<MonitorPresetTarget>,
}

impl Default for MultiMonitorPreset {
    fn default() -> Self {
        Self {
            id: "preset_default".to_string(),
            name: "Nuovo Preset".to_string(),
            icon: "monitor".to_string(),
            targets: Vec::new(),
        }
    }
}

impl MultiMonitorPreset {
    pub fn summary_text(&self, is_en: bool) -> String {
        let active_mons = self
            .targets
            .iter()
            .filter(|t| t.enabled && t.active_param_count() > 0)
            .count();
        let total_params: usize = self.targets.iter().map(|t| t.active_param_count()).sum();
        if is_en {
            format!("{} display(s) · {} setting(s)", active_mons, total_params)
        } else {
            format!("{} schermo/i · {} impostazioni", active_mons, total_params)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PresetStore {
    pub presets: Vec<MultiMonitorPreset>,
}

impl PresetStore {
    fn store_path() -> PathBuf {
        let base = env::var("APPDATA")
            .or_else(|_| env::var("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::temp_dir());
        let dir = base.join("MonitorManager");
        let _ = fs::create_dir_all(&dir);
        dir.join("presets.json")
    }

    pub fn load() -> Self {
        const MAX_PRESETS_FILE_BYTES: u64 = 4 * 1024 * 1024;
        let path = Self::store_path();
        match fs::metadata(&path) {
            Ok(meta) if meta.len() > MAX_PRESETS_FILE_BYTES => {
                let _ = fs::copy(&path, path.with_extension("json.corrupt.bak"));
                return Self::default();
            }
            Err(_) => return Self::default(),
            Ok(_) => {}
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            match serde_json::from_str::<Self>(&raw) {
                Ok(store) => return store,
                Err(_) => {
                    let _ = fs::copy(&path, path.with_extension("json.corrupt.bak"));
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<(), String> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static PRESET_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let path = Self::store_path();
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let seq = PRESET_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_file_name(format!("presets.{}.{}.tmp", std::process::id(), seq));
        {
            let mut f = fs::File::create(&tmp_path).map_err(|e| e.to_string())?;
            f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
            let _ = f.sync_all();
        }
        let mut last_err = None;
        for _ in 0..4 {
            match fs::rename(&tmp_path, &path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        Err(last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "Impossibile salvare presets.json".to_string()))
    }

    pub fn next_id(&self) -> String {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("preset_{}_{}", ts, self.presets.len() + 1)
    }

    pub fn capture_from_monitors(
        &self,
        name: String,
        icon: String,
        monitors: &[MonitorInfo],
    ) -> MultiMonitorPreset {
        MultiMonitorPreset {
            id: self.next_id(),
            name,
            icon: if PRESET_ICONS.contains(&icon.as_str()) {
                icon
            } else {
                "monitor".to_string()
            },
            targets: monitors
                .iter()
                .map(MonitorPresetTarget::from_live_monitor)
                .collect(),
        }
    }

    /// Ensures every currently connected monitor has a target row in the preset (preserving existing ones).
    pub fn ensure_connected_monitors(preset: &mut MultiMonitorPreset, monitors: &[MonitorInfo]) {
        for m in monitors {
            if !preset.targets.iter().any(|t| t.monitor_name == m.name) {
                let mut t = MonitorPresetTarget::from_live_monitor(m);
                t.enabled = false;
                t.brightness_on = false;
                preset.targets.push(t);
            }
        }
    }
}

/// Applies a MultiMonitorPreset across all connected target monitors safely.
/// Returns `(applied_monitors, applied_settings, missing_monitors)`.
pub fn apply_preset_to_hardware(
    ddc: &DdcEngine,
    preset: &MultiMonitorPreset,
) -> (usize, usize, usize) {
    let monitors = ddc.get_cached_monitors();
    let mut applied_mons = 0usize;
    let mut applied_params = 0usize;
    let mut missing_mons = 0usize;

    for target in &preset.targets {
        if !target.enabled || target.active_param_count() == 0 {
            continue;
        }
        let Some(mon) = monitors.iter().find(|m| m.name == target.monitor_name) else {
            missing_mons += 1;
            continue;
        };

        applied_mons += 1;
        let mid = mon.id;

        if target.brightness_on {
            ddc.set_vcp_value(mid, VCP_BRIGHTNESS, target.brightness.min(100), false);
            applied_params += 1;
        }
        if target.contrast_on && mon.ddc_supported {
            ddc.set_vcp_value(mid, VCP_CONTRAST, target.contrast.min(100), false);
            applied_params += 1;
        }
        if target.sharpness_on && mon.ddc_supported {
            ddc.set_vcp_value(mid, VCP_SHARPNESS, target.sharpness.min(100), false);
            applied_params += 1;
        }
        if target.volume_on && mon.ddc_supported {
            ddc.set_vcp_value(mid, VCP_VOLUME, target.volume.min(100), false);
            applied_params += 1;
        }
        if target.input_source_on && mon.ddc_supported && target.input_source > 0 {
            ddc.send_discrete_vcp(mid, VCP_INPUT_SOURCE, target.input_source);
            applied_params += 1;
        }
        if target.game_visual_on
            && mon.ddc_supported
            && mon.asus.is_asus
            && mon.asus.gamevisual_supported
            && target.game_visual > 0
        {
            ddc.send_discrete_vcp(mid, crate::asus_vcp::vcp::GAME_VISUAL, target.game_visual);
            applied_params += 1;
        }
        if target.blue_light_on && mon.ddc_supported {
            let bl_vcp = if mon.asus.is_asus && mon.asus.blue_light_supported {
                Some(mon.asus.blue_light_vcp)
            } else if mon.aoc.is_aoc && mon.aoc.low_blue_hw {
                Some(crate::aoc_vcp::vcp::LOW_BLUE)
            } else {
                None
            };
            if let Some(code) = bl_vcp {
                ddc.set_vcp_value(mid, code, target.blue_light.min(4), false);
                applied_params += 1;
            }
        }
        if target.aspect_control_on
            && mon.ddc_supported
            && mon.asus.is_asus
            && mon.asus.aspect_control_supported
            && target.aspect_control > 0
        {
            ddc.send_discrete_vcp(
                mid,
                crate::asus_vcp::vcp::ASPECT_CONTROL,
                target.aspect_control,
            );
            applied_params += 1;
        }
        if target.hdr_on && mon.os_info.hdr_supported {
            if ddc.set_monitor_hdr(mid, target.hdr_enabled).is_ok() {
                applied_params += 1;
            }
        }
        if target.refresh_rate_on && target.refresh_rate > 0 {
            if ddc.set_monitor_refresh_rate(mid, target.refresh_rate).is_ok() {
                applied_params += 1;
            }
        }
        if target.orientation_on && matches!(target.orientation_deg, 0 | 90 | 180 | 270) {
            if ddc.set_monitor_orientation(mid, target.orientation_deg).is_ok() {
                applied_params += 1;
            }
        }
        if target.dpi_scale_on && (100..=300).contains(&target.dpi_scale_pct) {
            if ddc.set_monitor_dpi_scale(mid, target.dpi_scale_pct).is_ok() {
                applied_params += 1;
            }
        }

        // Small spacing between monitors on the DDC/CI bus
        std::thread::sleep(Duration::from_millis(30));
    }

    (applied_mons, applied_params, missing_mons)
}
