use crate::ddc::{
    MonitorInfo, VCP_BLUE_GAIN, VCP_BRIGHTNESS, VCP_COLOR_TEMP, VCP_CONTRAST, VCP_GREEN_GAIN,
    VCP_INPUT_SOURCE, VCP_RED_GAIN, VCP_SATURATION, VCP_SHARPNESS, VCP_VOLUME,
};
use crate::monitor_profiles::DiscoveredVcp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedMonitorCapabilities {
    #[serde(default)]
    pub capabilities_raw: String,
    #[serde(default)]
    pub mccs_version: String,
    #[serde(default)]
    pub discovered_vcps: Vec<DiscoveredVcp>,
    #[serde(default)]
    pub asus: crate::asus_vcp::AsusMonitorState,
    #[serde(default)]
    pub aoc: crate::aoc_vcp::AocMonitorState,
    #[serde(default)]
    pub ddc_supported: bool,
    #[serde(default)]
    pub updated_at_epoch_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilitiesCache {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub entries: HashMap<String, CachedMonitorCapabilities>,
}

impl Default for CapabilitiesCache {
    fn default() -> Self {
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            entries: HashMap::new(),
        }
    }
}

/// Genera una chiave stabile per il monitor basata su brand, modello e seriale EDID
/// (con fallback sul nome se il seriale non è disponibile).
pub fn monitor_cache_key(info: &MonitorInfo) -> String {
    let brand = info.brand.trim().to_uppercase();
    let model = info.model_code.trim().to_uppercase();
    let serial = info.serial_number.trim().to_uppercase();
    if !serial.is_empty() {
        format!("{}|{}|{}", brand, model, serial)
    } else {
        let name = info.name.trim().to_uppercase();
        format!("{}|{}|{}", brand, model, name)
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl CachedMonitorCapabilities {
    pub fn from_monitor(info: &MonitorInfo) -> Self {
        Self {
            capabilities_raw: info.capabilities_raw.clone(),
            mccs_version: info.mccs_version.clone(),
            discovered_vcps: info.discovered_vcps.clone(),
            asus: info.asus.clone(),
            aoc: info.aoc.clone(),
            ddc_supported: info.ddc_supported,
            updated_at_epoch_secs: now_epoch_secs(),
        }
    }

    pub fn apply_to_monitor(&self, info: &mut MonitorInfo) {
        info.capabilities_raw = self.capabilities_raw.clone();
        info.mccs_version = self.mccs_version.clone();
        info.discovered_vcps = self.discovered_vcps.clone();
        info.asus = self.asus.clone();
        info.aoc = self.aoc.clone();
        if self.ddc_supported {
            info.ddc_supported = true;
        }

        // Riallinea i valori live dei VCP standard appena letti in Fase 1
        // per evitare che la UI mostri valori stantii della sessione precedente.
        let live_std = [
            &info.brightness,
            &info.contrast,
            &info.color_temp,
            &info.red_gain,
            &info.green_gain,
            &info.blue_gain,
            &info.input_source,
            &info.volume,
            &info.sharpness,
            &info.saturation,
        ];
        for vcp in &mut info.discovered_vcps {
            if let Some(live) = live_std.iter().find(|s| s.code == vcp.code && s.supported) {
                vcp.current = live.current;
                vcp.max = live.max.max(1);
            }
        }
        let _ = (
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
        );
    }

    pub fn matches_monitor(&self, info: &MonitorInfo) -> bool {
        let mut lhs = self.clone();
        lhs.updated_at_epoch_secs = 0;

        let mut rhs = Self::from_monitor(info);
        rhs.updated_at_epoch_secs = 0;

        match (serde_json::to_vec(&lhs), serde_json::to_vec(&rhs)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

impl CapabilitiesCache {
    pub fn cache_path() -> PathBuf {
        let base = env::var("APPDATA")
            .or_else(|_| env::var("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::temp_dir());
        let dir = base.join("MonitorManager");
        let _ = fs::create_dir_all(&dir);
        dir.join("capabilities_cache.json")
    }

    pub fn load() -> Self {
        let path = Self::cache_path();
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Self {
        const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() > MAX_CACHE_BYTES {
                return Self::default();
            }
        }
        if let Ok(content) = fs::read_to_string(path) {
            if let Ok(cache) = serde_json::from_str::<CapabilitiesCache>(&content) {
                if cache.schema_version == CACHE_SCHEMA_VERSION {
                    return cache;
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::cache_path();
        self.save_to_path(&path)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            "{}.{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("capabilities_cache.json"),
            std::process::id(),
            seq
        );
        let tmp_path = path.with_file_name(tmp_name);
        {
            let mut f = fs::File::create(&tmp_path).map_err(|e| e.to_string())?;
            f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
            let _ = f.sync_all();
        }
        let mut last_err = None;
        for _ in 0..4 {
            match fs::rename(&tmp_path, path) {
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
            .unwrap_or_else(|| "Impossibile salvare capabilities_cache.json".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddc::VcpFeatureState;
    use crate::win_display::{DisplayOsInfo, SoftwareLutSettings};

    fn sample_info(serial: &str) -> MonitorInfo {
        MonitorInfo {
            id: 1,
            name: "ROG PG27AQDM".to_string(),
            brand: "asus ".to_string(),
            model_code: "aus27b1".to_string(),
            gdi_device: "\\\\.\\DISPLAY1".to_string(),
            resolution: "2560x1440".to_string(),
            is_primary: true,
            ddc_supported: true,
            brightness: VcpFeatureState {
                code: VCP_BRIGHTNESS,
                supported: true,
                current: 80,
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
            is_internal_wmi: false,
            wmi_instance: String::new(),
            os_info: DisplayOsInfo::default(),
            discovered_vcps: vec![DiscoveredVcp {
                code: VCP_BRIGHTNESS,
                name_it: "Luminosità".to_string(),
                name_en: "Brightness".to_string(),
                category: "image".to_string(),
                is_continuous: true,
                current: 40,
                max: 100,
                is_read_only: false,
                is_critical: false,
                from_capabilities: true,
                options: Vec::new(),
            }],
            capabilities_raw: "(prot(monitor)vcp(10))".to_string(),
            mccs_version: "2.2".to_string(),
            software_lut: SoftwareLutSettings::default(),
            asus: crate::asus_vcp::AsusMonitorState::default(),
            serial_number: serial.to_string(),
            aoc: crate::aoc_vcp::AocMonitorState::default(),
        }
    }

    #[test]
    fn monitor_cache_key_uses_serial_or_name_fallback() {
        let with_serial = sample_info(" sn12345 ");
        assert_eq!(monitor_cache_key(&with_serial), "ASUS|AUS27B1|SN12345");

        let without_serial = sample_info("");
        assert_eq!(
            monitor_cache_key(&without_serial),
            "ASUS|AUS27B1|ROG PG27AQDM"
        );
    }

    #[test]
    fn cache_roundtrip_and_schema_version_invalidation() {
        let dir = env::temp_dir().join(format!("mm_caps_cache_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("capabilities_cache.json");

        let info = sample_info("SN999");
        let mut cache = CapabilitiesCache::default();
        cache.entries.insert(
            monitor_cache_key(&info),
            CachedMonitorCapabilities::from_monitor(&info),
        );
        cache.save_to_path(&path).expect("save cache");

        let loaded = CapabilitiesCache::load_from_path(&path);
        assert_eq!(loaded.schema_version, CACHE_SCHEMA_VERSION);
        assert_eq!(loaded.entries.len(), 1);

        let mut wrong_schema = loaded.clone();
        wrong_schema.schema_version = 999;
        wrong_schema.save_to_path(&path).expect("save wrong schema");
        let invalidated = CapabilitiesCache::load_from_path(&path);
        assert!(invalidated.entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_to_monitor_syncs_live_standard_vcp_values() {
        let source = sample_info("SN1");
        let cached = CachedMonitorCapabilities::from_monitor(&source);

        let mut target = sample_info("SN1");
        target.capabilities_raw.clear();
        target.mccs_version.clear();
        target.discovered_vcps.clear();
        target.brightness.current = 77;

        cached.apply_to_monitor(&mut target);
        assert_eq!(target.capabilities_raw, "(prot(monitor)vcp(10))");
        assert_eq!(target.discovered_vcps.len(), 1);
        assert_eq!(target.discovered_vcps[0].current, 77);
    }

    #[test]
    fn matches_monitor_ignores_timestamp_and_detects_changes() {
        let info = sample_info("SN2");
        let mut cached = CachedMonitorCapabilities::from_monitor(&info);
        cached.updated_at_epoch_secs = 123;
        assert!(cached.matches_monitor(&info));

        let mut modified = info.clone();
        modified.capabilities_raw = "(prot(monitor)vcp(10 12))".to_string();
        assert!(!cached.matches_monitor(&modified));
    }
}
