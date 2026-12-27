use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;
static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_language() -> String {
    "it".to_string()
}
fn default_layout_mode() -> String {
    "single".to_string()
}
fn default_true() -> bool {
    true
}
fn default_accent_palette() -> String {
    "coral".to_string()
}
fn default_glow_style() -> String {
    "subtle".to_string()
}
fn default_layout_density() -> String {
    "standard".to_string()
}

fn default_perf_layout() -> String {
    "horizontal".to_string()
}
fn default_perf_position() -> String {
    "top_right".to_string()
}
fn default_perf_offset() -> i32 {
    16
}
fn default_perf_opacity() -> u8 {
    78
}
fn default_perf_scale() -> u8 {
    100
}
fn default_perf_refresh_ms() -> u32 {
    1000
}
fn default_perf_accent() -> String {
    "nvidia_green".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PerfOverlayConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_perf_layout")]
    pub layout: String,
    #[serde(default = "default_perf_position")]
    pub position: String,
    #[serde(default = "default_perf_offset")]
    pub offset_x: i32,
    #[serde(default = "default_perf_offset")]
    pub offset_y: i32,
    #[serde(default = "default_perf_opacity")]
    pub opacity: u8,
    #[serde(default = "default_perf_scale")]
    pub scale: u8,
    #[serde(default = "default_perf_refresh_ms")]
    pub refresh_ms: u32,
    #[serde(default = "default_perf_accent")]
    pub accent_color: String,
    #[serde(default = "default_true")]
    pub show_fps: bool,
    #[serde(default = "default_true")]
    pub show_cpu_usage: bool,
    #[serde(default)]
    pub show_cpu_temp: bool,
    #[serde(default = "default_true")]
    pub show_gpu_usage: bool,
    #[serde(default = "default_true")]
    pub show_gpu_temp: bool,
    #[serde(default = "default_true")]
    pub show_gpu_vram: bool,
    #[serde(default = "default_true")]
    pub show_ram: bool,
}

impl Default for PerfOverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            layout: default_perf_layout(),
            position: default_perf_position(),
            offset_x: default_perf_offset(),
            offset_y: default_perf_offset(),
            opacity: default_perf_opacity(),
            scale: default_perf_scale(),
            refresh_ms: default_perf_refresh_ms(),
            accent_color: default_perf_accent(),
            show_fps: true,
            show_cpu_usage: true,
            show_cpu_temp: false,
            show_gpu_usage: true,
            show_gpu_temp: true,
            show_gpu_vram: true,
            show_ram: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// Lingua interfaccia: "it" (Italiano) | "en" (English)
    #[serde(default = "default_language")]
    pub language: String,
    /// "single" (Dashboard Monitor Singolo) | "multi" (Tutti i Monitor Affiancati)
    #[serde(default = "default_layout_mode")]
    pub layout_mode: String,
    /// Nasconde i controlli VCP non supportati dal singolo monitor
    #[serde(default)]
    pub hide_unsupported: bool,
    /// Sincronizza le modifiche su tutti i monitor collegati
    #[serde(default)]
    pub sync_monitors: bool,
    /// Avvia automaticamente Monitor Manager all'avvio di Windows
    #[serde(default)]
    pub start_with_windows: bool,
    /// Controlla automaticamente gli aggiornamenti su GitHub all'apertura
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    /// Minimizza nella System Tray invece di chiudere quando si preme la X
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// Palette colore d'accento Dark Matte Titanium: "coral" | "cyan" | "emerald" | "violet" | "amber"
    #[serde(default = "default_accent_palette")]
    pub accent_palette: String,
    /// Stile Glow dei bordi: "none" | "subtle" | "intense"
    #[serde(default = "default_glow_style")]
    pub glow_style: String,
    /// Densità del layout: "standard" | "compact"
    #[serde(default = "default_layout_density")]
    pub layout_density: String,
    /// Elenco ordinato dei monitor per memorizzare l'ordinamento manuale utente
    #[serde(default)]
    pub monitor_order: Vec<String>,
    /// Animazioni fluide a molla (Spring animations) in tutta l'applicazione
    #[serde(default = "default_true")]
    pub animations_enabled: bool,
    /// Configurazione HUD Overlay prestazioni stile NVIDIA
    #[serde(default)]
    pub perf_overlay: PerfOverlayConfig,
    /// Preset rapidi di luminosità individuali per singolo monitor (chiave = nome monitor)
    #[serde(default)]
    pub monitor_brightness_presets: HashMap<String, Vec<u8>>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: default_language(),
            layout_mode: default_layout_mode(),
            hide_unsupported: false,
            sync_monitors: false,
            start_with_windows: false,
            auto_check_updates: true,
            close_to_tray: true,
            accent_palette: default_accent_palette(),
            glow_style: default_glow_style(),
            layout_density: default_layout_density(),
            monitor_order: Vec::new(),
            animations_enabled: true,
            perf_overlay: PerfOverlayConfig::default(),
            monitor_brightness_presets: HashMap::new(),
        }
    }
}

impl PerfOverlayConfig {
    /// Normalizza e limita tutti i parametri dell'HUD per prevenire busy-loop (refresh_ms=0)
    /// o allocazioni GDI anomale (scale=0/255).
    pub fn sanitize(&mut self) {
        if !matches!(self.layout.as_str(), "horizontal" | "vertical") {
            self.layout = default_perf_layout();
        }
        if !matches!(
            self.position.as_str(),
            "top_left" | "top_right" | "bottom_left" | "bottom_right"
        ) {
            self.position = default_perf_position();
        }
        if !matches!(
            self.accent_color.as_str(),
            "nvidia_green" | "coral" | "cyan" | "white"
        ) {
            self.accent_color = default_perf_accent();
        }
        self.offset_x = self.offset_x.clamp(-4000, 4000);
        self.offset_y = self.offset_y.clamp(-4000, 4000);
        self.opacity = self.opacity.clamp(10, 100);
        self.scale = self.scale.clamp(50, 200);
        self.refresh_ms = self.refresh_ms.clamp(100, 10_000);
    }
}

impl AppSettings {
    fn settings_path() -> PathBuf {
        let base = env::var("APPDATA")
            .or_else(|_| env::var("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::temp_dir());
        let dir = base.join("MonitorManager");
        let _ = fs::create_dir_all(&dir);
        dir.join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::settings_path();
        match fs::metadata(&path) {
            Ok(meta) if meta.len() > MAX_CONFIG_FILE_BYTES => {
                // File anomalo/corrotto (>4 MB): salva backup senza OOM e usa default in memoria
                let _ = fs::copy(&path, path.with_extension("json.corrupt.bak"));
                let mut d = Self::default();
                d.start_with_windows = Self::has_autostart_registry();
                return d;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut default = Self::default();
                default.start_with_windows = Self::has_autostart_registry();
                let _ = default.save();
                return default;
            }
            Err(_) => {
                // Errore I/O transitorio (es. lock antivirus/daemon): NON sovrascrivere su disco!
                let mut d = Self::default();
                d.start_with_windows = Self::has_autostart_registry();
                return d;
            }
            Ok(_) => {}
        }

        match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<AppSettings>(&content) {
                Ok(mut settings) => {
                    // Normalizza eventuali valori legacy o fuori range
                    if settings.accent_palette == "purple" {
                        settings.accent_palette = "violet".to_string();
                    } else if !matches!(
                        settings.accent_palette.as_str(),
                        "coral" | "cyan" | "emerald" | "violet" | "amber"
                    ) {
                        settings.accent_palette = "coral".to_string();
                    }
                    if !matches!(settings.glow_style.as_str(), "none" | "subtle" | "intense") {
                        settings.glow_style = "subtle".to_string();
                    }
                    if !matches!(settings.layout_density.as_str(), "standard" | "compact") {
                        settings.layout_density = "standard".to_string();
                    }
                    if !matches!(settings.language.as_str(), "it" | "en") {
                        settings.language = "it".to_string();
                    }
                    if !matches!(settings.layout_mode.as_str(), "single" | "multi") {
                        settings.layout_mode = "single".to_string();
                    }
                    settings.perf_overlay.sanitize();
                    for vals in settings.monitor_brightness_presets.values_mut() {
                        for v in vals.iter_mut() {
                            *v = (*v).min(100);
                        }
                    }
                    settings
                }
                Err(_) => {
                    // JSON corrotto: preserva copia di sicurezza prima di tornare ai default
                    let _ = fs::copy(&path, path.with_extension("json.corrupt.bak"));
                    let mut d = Self::default();
                    d.start_with_windows = Self::has_autostart_registry();
                    d
                }
            },
            Err(_) => {
                // Errore lettura transitorio: non sovrascrivere il file dell'utente
                let mut d = Self::default();
                d.start_with_windows = Self::has_autostart_registry();
                d
            }
        }
    }

    fn read_autostart_registry_value() -> Option<String> {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
            REG_SZ,
        };
        let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
            .encode_utf16()
            .collect();
        let value_name: Vec<u16> = "MonitorManager\0".encode_utf16().collect();
        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) == 0
                && !hkey.is_null()
            {
                let mut kind: u32 = 0;
                let mut size: u32 = 0;
                let query_res = RegQueryValueExW(
                    hkey,
                    value_name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut size,
                );
                let result = if query_res == 0 && kind == REG_SZ && size >= 2 {
                    let mut buf = vec![0u16; (size as usize + 1) / 2];
                    let mut out_size = size;
                    if RegQueryValueExW(
                        hkey,
                        value_name.as_ptr(),
                        std::ptr::null_mut(),
                        &mut kind,
                        buf.as_mut_ptr() as *mut u8,
                        &mut out_size,
                    ) == 0
                    {
                        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        Some(String::from_utf16_lossy(&buf[..len]))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let _ = RegCloseKey(hkey);
                return result;
            }
        }
        None
    }

    fn has_autostart_registry() -> bool {
        Self::read_autostart_registry_value().is_some()
    }

    fn format_autostart_command(exe_path: &std::path::Path) -> String {
        format!("\"{}\" --minimized", exe_path.display())
    }

    /// Salva `settings.json` su disco senza toccare il Registro di Windows.
    /// Per sincronizzare l'avvio automatico chiamare `apply_autostart()` solo quando
    /// l'utente modifica esplicitamente `start_with_windows`.
    pub fn save(&self) -> Result<(), String> {
        let path = Self::settings_path();
        self.save_to_path(&path)
    }

    fn save_to_path(&self, path: &std::path::Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let seq = SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            "{}.{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("settings.json"),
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
            .unwrap_or_else(|| "Impossibile rinominare settings.json".to_string()))
    }

    pub fn apply_autostart(&self) {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
            KEY_SET_VALUE, REG_SZ,
        };

        // Controllo preventivo in sola lettura: evita aperture KEY_SET_VALUE superflue
        // (riduce falsi positivi euristici di System Watcher/antivirus).
        let current = Self::read_autostart_registry_value();
        let expected_cmd = if self.start_with_windows {
            let Ok(exe_path) = env::current_exe() else {
                return;
            };
            let cmd = Self::format_autostart_command(&exe_path);
            if current.as_deref() == Some(cmd.as_str()) {
                return;
            }
            Some(cmd)
        } else {
            if current.is_none() {
                return;
            }
            None
        };

        let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
            .encode_utf16()
            .collect();
        let value_name: Vec<u16> = "MonitorManager\0".encode_utf16().collect();

        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            let status = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            );
            if status == 0 && !hkey.is_null() {
                if let Some(cmd) = expected_cmd {
                    let wide: Vec<u16> = format!("{}\0", cmd).encode_utf16().collect();
                    let _ = RegSetValueExW(
                        hkey,
                        value_name.as_ptr(),
                        0,
                        REG_SZ,
                        wide.as_ptr() as *const u8,
                        (wide.len() * 2) as u32,
                    );
                } else {
                    let _ = RegDeleteValueW(hkey, value_name.as_ptr());
                }
                let _ = RegCloseKey(hkey);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_to_path_roundtrip_preserves_accent_and_autostart() {
        let mut s = AppSettings::default();
        s.accent_palette = "cyan".to_string();
        s.start_with_windows = false;

        let dir = env::temp_dir().join(format!("mm_settings_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("settings.json");

        s.save_to_path(&path).expect("save_to_path should succeed");
        let raw = fs::read_to_string(&path).expect("saved json readable");
        let parsed: AppSettings = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed.accent_palette, "cyan");
        assert!(!parsed.start_with_windows);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_autostart_command_quotes_exe_path() {
        let p = PathBuf::from(r"C:\Program Files\Monitor Manager\monitor-manager.exe");
        assert_eq!(
            AppSettings::format_autostart_command(&p),
            r#""C:\Program Files\Monitor Manager\monitor-manager.exe" --minimized"#
        );
    }
}
