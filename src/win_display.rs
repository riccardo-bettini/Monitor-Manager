use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use windows_sys::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
    QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TOPOLOGY_CLONE,
    DISPLAYCONFIG_TOPOLOGY_EXTERNAL, DISPLAYCONFIG_TOPOLOGY_ID,
    DISPLAYCONFIG_TOPOLOGY_INTERNAL, QDC_DATABASE_CURRENT, QDC_ONLY_ACTIVE_PATHS,
    SDC_APPLY, SDC_TOPOLOGY_CLONE, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_EXTERNAL,
    SDC_TOPOLOGY_INTERNAL,
};
use windows_sys::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, CreateDCW, DeleteDC, EnumDisplaySettingsExW, CDS_UPDATEREGISTRY,
    DEVMODEW, DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS,
};
use windows_sys::Win32::UI::ColorSystem::SetDeviceGammaRamp;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModeOption {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayOsInfo {
    pub current_refresh_rate: u32,
    pub available_refresh_rates: Vec<u32>,
    pub hdr_supported: bool,
    pub hdr_enabled: bool,
    #[serde(default)]
    pub current_width: u32,
    #[serde(default)]
    pub current_height: u32,
    #[serde(default)]
    pub orientation_deg: u32,
    #[serde(default)]
    pub available_modes: Vec<DisplayModeOption>,
    #[serde(default)]
    pub dpi_scale_pct: u32,
    #[serde(default)]
    pub available_dpi_scales: Vec<u32>,
}

impl Default for DisplayOsInfo {
    fn default() -> Self {
        Self {
            current_refresh_rate: 0,
            available_refresh_rates: Vec::new(),
            hdr_supported: false,
            hdr_enabled: false,
            current_width: 0,
            current_height: 0,
            orientation_deg: 0,
            available_modes: Vec::new(),
            dpi_scale_pct: 100,
            available_dpi_scales: vec![100, 125, 150, 175, 200],
        }
    }
}

fn default_shadow_control() -> i32 {
    50
}
fn default_game_color() -> i32 {
    10
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftwareLutSettings {
    pub enabled: bool,
    pub gamma_pct: i32,
    pub warmth: i32,
    pub contrast_pct: i32,
    pub red_pct: i32,
    pub green_pct: i32,
    pub blue_pct: i32,
    #[serde(default = "default_shadow_control")]
    pub shadow_control: i32,
    #[serde(default = "default_game_color")]
    pub game_color: i32,
    #[serde(default)]
    pub dcb_mode: i32,
}

impl Default for SoftwareLutSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            gamma_pct: 100,
            warmth: 0,
            contrast_pct: 100,
            red_pct: 100,
            green_pct: 100,
            blue_pct: 100,
            shadow_control: 50,
            game_color: 10,
            dcb_mode: 0,
        }
    }
}

fn utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

pub fn query_refresh_rates(gdi_device: &str) -> (u32, Vec<u32>) {
    if gdi_device.is_empty() {
        return (0, Vec::new());
    }
    let dev_w = utf16_z(gdi_device);
    let mut current_dm: DEVMODEW = unsafe { std::mem::zeroed() };
    current_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;

    let ok = unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut current_dm, 0) };
    if ok == 0 {
        return (0, Vec::new());
    }

    let cur_w = current_dm.dmPelsWidth;
    let cur_h = current_dm.dmPelsHeight;
    let cur_bpp = current_dm.dmBitsPerPel;
    let cur_hz = current_dm.dmDisplayFrequency;

    let mut rates = BTreeSet::new();
    if cur_hz > 0 {
        rates.insert(cur_hz);
    }

    let mut mode_idx: u32 = 0;
    loop {
        let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), mode_idx, &mut dm, 0) } == 0 {
            break;
        }
        if dm.dmPelsWidth == cur_w
            && dm.dmPelsHeight == cur_h
            && dm.dmBitsPerPel == cur_bpp
            && dm.dmDisplayFrequency > 0
        {
            rates.insert(dm.dmDisplayFrequency);
        }
        mode_idx += 1;
        if mode_idx > 2048 {
            break;
        }
    }

    (cur_hz, rates.into_iter().collect())
}

pub fn set_refresh_rate(gdi_device: &str, hz: u32) -> Result<(), String> {
    if gdi_device.is_empty() || hz == 0 {
        return Err("Dispositivo o frequenza non valida".to_string());
    }
    let dev_w = utf16_z(gdi_device);
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm, 0) } == 0 {
        return Err("Impossibile leggere modalità video corrente".to_string());
    }

    const DM_DISPLAYFREQUENCY_FLAG: u32 = 0x00400000;
    const CDS_TEST_FLAG: u32 = 0x00000002;
    dm.dmDisplayFrequency = hz;
    dm.dmFields |= DM_DISPLAYFREQUENCY_FLAG;

    // Pre-validazione sicura con CDS_TEST per evitare schermate nere su frequenze non supportate
    let test_res = unsafe {
        ChangeDisplaySettingsExW(
            dev_w.as_ptr(),
            &dm,
            std::ptr::null_mut(),
            CDS_TEST_FLAG,
            std::ptr::null(),
        )
    };
    if test_res != DISP_CHANGE_SUCCESSFUL {
        return Err(format!("Frequenza {}Hz non supportata dal driver (test {})", hz, test_res));
    }

    let res = unsafe {
        ChangeDisplaySettingsExW(
            dev_w.as_ptr(),
            &dm,
            std::ptr::null_mut(),
            CDS_UPDATEREGISTRY,
            std::ptr::null(),
        )
    };
    if res == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Cambio refresh rate {}Hz fallito (codice {})", hz, res))
    }
}

/// Lettura ultra-leggera della modalità corrente (1 sola chiamata Win32, zero allocazioni).
pub fn query_current_display_settings(gdi_device: &str) -> Option<(u32, u32, u32, u32)> {
    if gdi_device.is_empty() {
        return None;
    }
    let dev_w = utf16_z(gdi_device);
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm, 0) } == 0 {
        return None;
    }
    let cur_orient = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation };
    let orientation_deg = match cur_orient {
        1 => 90,
        2 => 180,
        3 => 270,
        _ => 0,
    };
    Some((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency, orientation_deg))
}

pub fn query_display_modes(gdi_device: &str) -> (u32, u32, u32, Vec<DisplayModeOption>) {
    if gdi_device.is_empty() {
        return (0, 0, 0, Vec::new());
    }
    let dev_w = utf16_z(gdi_device);
    let mut current_dm: DEVMODEW = unsafe { std::mem::zeroed() };
    current_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut current_dm, 0) } == 0 {
        return (0, 0, 0, Vec::new());
    }

    let cur_w = current_dm.dmPelsWidth;
    let cur_h = current_dm.dmPelsHeight;
    let cur_orient = unsafe { current_dm.Anonymous1.Anonymous2.dmDisplayOrientation };
    let orientation_deg = match cur_orient {
        1 => 90,
        2 => 180,
        3 => 270,
        _ => 0,
    };

    let mut seen: BTreeSet<(u32, u32, u32)> = BTreeSet::new();
    let mut mode_idx: u32 = 0;
    loop {
        let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), mode_idx, &mut dm, 0) } == 0 {
            break;
        }
        if dm.dmBitsPerPel >= 32
            && dm.dmPelsWidth.max(dm.dmPelsHeight) >= 800
            && dm.dmPelsWidth.min(dm.dmPelsHeight) >= 600
            && dm.dmDisplayFrequency > 0
        {
            seen.insert((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency));
        }
        mode_idx += 1;
        if mode_idx > 4096 {
            break;
        }
    }

    let mut list: Vec<DisplayModeOption> = seen
        .into_iter()
        .map(|(w, h, hz)| DisplayModeOption {
            width: w,
            height: h,
            hz,
            label: format!("{}x{}-{}HZ", w, h, hz),
        })
        .collect();
    // Sort largest area first, then highest refresh rate
    list.sort_by(|a, b| {
        let area_a = (a.width as u64) * (a.height as u64);
        let area_b = (b.width as u64) * (b.height as u64);
        area_b
            .cmp(&area_a)
            .then_with(|| b.hz.cmp(&a.hz))
            .then_with(|| b.width.cmp(&a.width))
    });

    (cur_w, cur_h, orientation_deg, list)
}

pub fn set_display_mode(gdi_device: &str, width: u32, height: u32, hz: u32) -> Result<(), String> {
    if gdi_device.is_empty() || width == 0 || height == 0 || hz == 0 {
        return Err("Parametri modalità video non validi".to_string());
    }
    let dev_w = utf16_z(gdi_device);
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm, 0) } == 0 {
        return Err("Impossibile leggere modalità video corrente".to_string());
    }

    const DM_PELSWIDTH_FLAG: u32 = 0x00080000;
    const DM_PELSHEIGHT_FLAG: u32 = 0x00100000;
    const DM_DISPLAYFREQUENCY_FLAG: u32 = 0x00400000;
    const CDS_TEST_FLAG: u32 = 0x00000002;
    dm.dmPelsWidth = width;
    dm.dmPelsHeight = height;
    dm.dmDisplayFrequency = hz;
    dm.dmFields |= DM_PELSWIDTH_FLAG | DM_PELSHEIGHT_FLAG | DM_DISPLAYFREQUENCY_FLAG;

    let test_res = unsafe {
        ChangeDisplaySettingsExW(
            dev_w.as_ptr(),
            &dm,
            std::ptr::null_mut(),
            CDS_TEST_FLAG,
            std::ptr::null(),
        )
    };
    if test_res != DISP_CHANGE_SUCCESSFUL {
        return Err(format!("Modalità {}x{} {}Hz non supportata (test {})", width, height, hz, test_res));
    }

    let res = unsafe {
        ChangeDisplaySettingsExW(
            dev_w.as_ptr(),
            &dm,
            std::ptr::null_mut(),
            CDS_UPDATEREGISTRY,
            std::ptr::null(),
        )
    };
    if res == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Cambio risoluzione {}x{} {}Hz fallito ({})", width, height, hz, res))
    }
}

pub(crate) fn query_active_display_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    unsafe {
        for _ in 0..4 {
            let mut num_paths: u32 = 0;
            let mut num_modes: u32 = 0;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes) != 0 {
                return None;
            }
            if num_paths == 0 {
                return Some(Vec::new());
            }
            let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![std::mem::zeroed(); num_paths as usize];
            let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![std::mem::zeroed(); num_modes as usize];
            let rc = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            );
            if rc == 0 {
                paths.truncate(num_paths as usize);
                return Some(paths);
            }
            if rc != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
    }
    None
}

pub fn set_orientation(gdi_device: &str, degrees: u32) -> Result<(), String> {
    if gdi_device.is_empty() {
        return Err("Dispositivo GDI non valido".to_string());
    }
    let target_orient: u32 = match degrees {
        0 => 0,
        90 => 1,
        180 => 2,
        270 => 3,
        _ => return Err(format!("Orientamento non valido: {}°", degrees)),
    };

    let dev_w = utf16_z(gdi_device);
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm, 0) } == 0 {
        return Err("Impossibile leggere orientamento corrente".to_string());
    }

    let cur_orient = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation };
    if cur_orient == target_orient {
        return Ok(());
    }

    let cur_portrait = cur_orient == 1 || cur_orient == 3;
    let target_portrait = target_orient == 1 || target_orient == 3;
    if cur_portrait != target_portrait {
        std::mem::swap(&mut dm.dmPelsWidth, &mut dm.dmPelsHeight);
    }

    const DM_DISPLAYORIENTATION_FLAG: u32 = 0x00000080;
    const DM_PELSWIDTH_FLAG: u32 = 0x00080000;
    const DM_PELSHEIGHT_FLAG: u32 = 0x00100000;
    dm.Anonymous1.Anonymous2.dmDisplayOrientation = target_orient;
    dm.dmFields |= DM_DISPLAYORIENTATION_FLAG | DM_PELSWIDTH_FLAG | DM_PELSHEIGHT_FLAG;

    let res = unsafe {
        ChangeDisplaySettingsExW(
            dev_w.as_ptr(),
            &dm,
            std::ptr::null_mut(),
            CDS_UPDATEREGISTRY,
            std::ptr::null(),
        )
    };
    if res == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Cambio orientamento {}° fallito ({})", degrees, res))
    }
}

const DPI_SCALE_TABLE: &[u32] = &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: windows_sys::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: windows_sys::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

pub fn query_dpi_scale(gdi_device: &str) -> (u32, Vec<u32>) {
    if gdi_device.is_empty() {
        return (100, vec![100, 125, 150, 175]);
    }
    let Some(paths) = query_active_display_paths() else {
        return (100, vec![100, 125, 150, 175]);
    };
    unsafe {
        for path in paths {
            let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = path.sourceInfo.adapterId;
            src.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            if wide_to_string(&src.viewGdiDeviceName) != gdi_device {
                continue;
            }

            let mut pkt: DisplayConfigSourceDpiScaleGet = std::mem::zeroed();
            pkt.header.r#type = -3; // DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE
            pkt.header.size = std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32;
            pkt.header.adapterId = path.sourceInfo.adapterId;
            pkt.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut pkt.header) == 0 {
                let min_r = pkt.min_scale_rel.clamp(-12, 12);
                let max_r = pkt.max_scale_rel.clamp(min_r, 12);
                let zero_idx = min_r.saturating_neg().clamp(0, (DPI_SCALE_TABLE.len() as i32) - 1);
                let cur_idx = zero_idx
                    .saturating_add(pkt.cur_scale_rel)
                    .clamp(0, (DPI_SCALE_TABLE.len() as i32) - 1) as usize;
                let cur_pct = DPI_SCALE_TABLE[cur_idx];

                let mut avail = Vec::new();
                for rel in min_r..=max_r {
                    let idx = zero_idx
                        .saturating_add(rel)
                        .clamp(0, (DPI_SCALE_TABLE.len() as i32) - 1) as usize;
                    let pct = DPI_SCALE_TABLE[idx];
                    if pct <= 500 && !avail.contains(&pct) {
                        avail.push(pct);
                    }
                }
                if avail.is_empty() {
                    avail = vec![100, 125, 150, 175];
                }
                return (cur_pct, avail);
            }
        }
    }
    (100, vec![100, 125, 150, 175])
}

pub fn set_dpi_scale(gdi_device: &str, target_pct: u32) -> Result<(), String> {
    if gdi_device.is_empty() {
        return Err("Dispositivo GDI non valido".to_string());
    }
    let Some(target_pos) = DPI_SCALE_TABLE.iter().position(|&p| p == target_pct) else {
        return Err(format!("Scala DPI non supportata: {}%", target_pct));
    };
    let paths = query_active_display_paths().ok_or_else(|| "QueryDisplayConfig fallita".to_string())?;
    unsafe {
        for path in paths {
            let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = path.sourceInfo.adapterId;
            src.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            if wide_to_string(&src.viewGdiDeviceName) != gdi_device {
                continue;
            }

            let mut get_pkt: DisplayConfigSourceDpiScaleGet = std::mem::zeroed();
            get_pkt.header.r#type = -3;
            get_pkt.header.size = std::mem::size_of::<DisplayConfigSourceDpiScaleGet>() as u32;
            get_pkt.header.adapterId = path.sourceInfo.adapterId;
            get_pkt.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut get_pkt.header) != 0 {
                return Err("Lettura scala DPI fallita".to_string());
            }

            let zero_idx = get_pkt.min_scale_rel.saturating_neg().clamp(0, (DPI_SCALE_TABLE.len() as i32) - 1);
            let target_idx = target_pos as i32;
            let rel = (target_idx - zero_idx).clamp(get_pkt.min_scale_rel, get_pkt.max_scale_rel);

            let mut set_pkt: DisplayConfigSourceDpiScaleSet = std::mem::zeroed();
            set_pkt.header.r#type = -4; // DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE
            set_pkt.header.size = std::mem::size_of::<DisplayConfigSourceDpiScaleSet>() as u32;
            set_pkt.header.adapterId = path.sourceInfo.adapterId;
            set_pkt.header.id = path.sourceInfo.id;
            set_pkt.scale_rel = rel;
            let rc = DisplayConfigSetDeviceInfo(&set_pkt.header);
            if rc == 0 {
                return Ok(());
            }
            return Err(format!("Impostazione scala DPI {}% fallita ({})", target_pct, rc));
        }
    }
    Err("Monitor non trovato".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NightLightState {
    pub enabled: bool,
    pub strength_pct: i32,
}

const NL_STATE_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.bluelightreductionstate\\windows.data.bluelightreduction.bluelightreductionstate";
const NL_SETTINGS_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.settings\\windows.data.bluelightreduction.settings";

fn read_reg_binary(subkey: &str, value_name: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };
    let sk_w = utf16_z(subkey);
    let vn_w = utf16_z(value_name);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, sk_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut len: u32 = 0;
        let mut kind: u32 = 0;
        if RegQueryValueExW(
            hkey,
            vn_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut len,
        ) != 0
            || kind != windows_sys::Win32::System::Registry::REG_BINARY
            || len == 0
            || len > 65_536
        {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let rc = RegQueryValueExW(
            hkey,
            vn_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr(),
            &mut len,
        );
        let _ = RegCloseKey(hkey);
        if rc == 0 {
            buf.truncate(len as usize);
            Some(buf)
        } else {
            None
        }
    }
}

fn write_reg_binary(subkey: &str, value_name: &str, data: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_BINARY,
    };
    let sk_w = utf16_z(subkey);
    let vn_w = utf16_z(value_name);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, sk_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW CloudStore failed ({})", rc));
        }
        let wrc = RegSetValueExW(
            hkey,
            vn_w.as_ptr(),
            0,
            REG_BINARY,
            data.as_ptr(),
            data.len() as u32,
        );
        let _ = RegCloseKey(hkey);
        if wrc == 0 {
            Ok(())
        } else {
            Err(format!("RegSetValueExW CloudStore failed ({})", wrc))
        }
    }
}

fn bump_cloudstore_timestamp(data: &mut [u8]) {
    // I timestamp CloudStore sono varint protobuf 7-bit (bit 7 = flag di continuazione).
    // Preserviamo intatto il bit 7 di ogni byte per non corrompere il framing protobuf.
    if data.len() >= 15 {
        for b in &mut data[10..15] {
            let cont = *b & 0x80;
            let low7 = *b & 0x7F;
            if low7 < 0x7F {
                *b = cont | (low7 + 1);
                break;
            } else {
                *b = cont;
            }
        }
    }
}

pub fn parse_night_light_state_bytes(data: &[u8]) -> bool {
    data.len() > 24 && data[23] == 0x10 && data[24] == 0x00
}

pub fn build_night_light_state_bytes(current: &[u8], enable: bool) -> Option<Vec<u8>> {
    if current.len() < 25 {
        return None;
    }
    let currently_on = parse_night_light_state_bytes(current);
    let mut out = if enable == currently_on {
        current.to_vec()
    } else if enable {
        let mut v = Vec::with_capacity(current.len() + 2);
        v.extend_from_slice(&current[..23]);
        v.push(0x10);
        v.push(0x00);
        v.extend_from_slice(&current[23..]);
        if v.len() > 18 {
            v[18] = v[18].saturating_add(2);
        }
        v
    } else {
        let mut v = Vec::with_capacity(current.len() - 2);
        v.extend_from_slice(&current[..23]);
        v.extend_from_slice(&current[25..]);
        if v.len() > 18 {
            v[18] = v[18].saturating_sub(2);
        }
        v
    };
    bump_cloudstore_timestamp(&mut out);
    Some(out)
}

pub fn parse_night_light_strength_bytes(data: &[u8]) -> i32 {
    for i in 0..data.len().saturating_sub(3) {
        if data[i] == 0xCF && data[i + 1] == 0x28 {
            let b0 = data[i + 2] as u32;
            let b1 = data[i + 3] as u32;
            let raw = (b0 & 0x7F) | ((b1 & 0x7F) << 7);
            let kelvin = (raw / 2).clamp(1200, 6500);
            let pct = (((6500 - kelvin) as f64) / (6500.0 - 1200.0) * 100.0).round() as i32;
            return pct.clamp(0, 100);
        }
    }
    40
}

pub fn build_night_light_strength_bytes(current: &[u8], strength_pct: i32) -> Option<Vec<u8>> {
    let pct = strength_pct.clamp(0, 100) as f64;
    let kelvin = (6500.0 - (pct / 100.0) * (6500.0 - 1200.0)).round() as u32;
    let raw = kelvin * 2;
    let b0 = ((raw & 0x7F) | 0x80) as u8;
    let b1 = ((raw >> 7) & 0x7F) as u8;

    let mut out = current.to_vec();
    for i in 0..out.len().saturating_sub(3) {
        if out[i] == 0xCF && out[i + 1] == 0x28 {
            out[i + 2] = b0;
            out[i + 3] = b1;
            bump_cloudstore_timestamp(&mut out);
            return Some(out);
        }
    }
    None
}

pub fn get_windows_night_light() -> NightLightState {
    let enabled = read_reg_binary(NL_STATE_SUBKEY, "Data")
        .map(|b| parse_night_light_state_bytes(&b))
        .unwrap_or(false);
    let strength_pct = read_reg_binary(NL_SETTINGS_SUBKEY, "Data")
        .map(|b| parse_night_light_strength_bytes(&b))
        .unwrap_or(40);
    NightLightState {
        enabled,
        strength_pct,
    }
}

pub fn set_windows_night_light(enabled: bool, strength_pct: i32) -> Result<(), String> {
    let cur_state = read_reg_binary(NL_STATE_SUBKEY, "Data")
        .ok_or_else(|| "Registro Night Light State non disponibile".to_string())?;
    let next_state = build_night_light_state_bytes(&cur_state, enabled)
        .ok_or_else(|| "Formato Night Light State non valido".to_string())?;
    write_reg_binary(NL_STATE_SUBKEY, "Data", &next_state)?;

    if let Some(cur_set) = read_reg_binary(NL_SETTINGS_SUBKEY, "Data") {
        if let Some(next) = build_night_light_strength_bytes(&cur_set, strength_pct) {
            write_reg_binary(NL_SETTINGS_SUBKEY, "Data", &next)?;
        }
    }
    Ok(())
}

pub fn query_hdr_map() -> HashMap<String, (bool, bool)> {
    let mut map = HashMap::new();
    let Some(paths) = query_active_display_paths() else {
        return map;
    };
    unsafe {
        for path in paths {
            let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = path.sourceInfo.adapterId;
            src.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let gdi = wide_to_string(&src.viewGdiDeviceName);
            if gdi.is_empty() {
                continue;
            }

            let mut adv: DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO = std::mem::zeroed();
            adv.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
            adv.header.size = std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
            adv.header.adapterId = path.targetInfo.adapterId;
            adv.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut adv.header) == 0 {
                let val = adv.Anonymous.value;
                let supported = (val & 0x1) != 0;
                let enabled = (val & 0x2) != 0;
                map.insert(gdi, (supported, enabled));
            }
        }
    }
    map
}

pub fn set_hdr_enabled(gdi_device: &str, enabled: bool) -> Result<(), String> {
    if gdi_device.is_empty() {
        return Err("Dispositivo GDI non valido".to_string());
    }
    let paths = query_active_display_paths().ok_or_else(|| "QueryDisplayConfig fallita".to_string())?;
    unsafe {
        for path in paths {
            let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = path.sourceInfo.adapterId;
            src.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            if wide_to_string(&src.viewGdiDeviceName) != gdi_device {
                continue;
            }

            let mut set_pkt: DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE = std::mem::zeroed();
            set_pkt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE;
            set_pkt.header.size =
                std::mem::size_of::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>() as u32;
            set_pkt.header.adapterId = path.targetInfo.adapterId;
            set_pkt.header.id = path.targetInfo.id;
            set_pkt.Anonymous.value = if enabled { 1 } else { 0 };

            let rc = DisplayConfigSetDeviceInfo(&set_pkt.header);
            if rc == 0 {
                return Ok(());
            } else {
                return Err(format!("Impossibile cambiare HDR (errore {})", rc));
            }
        }
    }
    Err("Monitor non trovato nei path attivi".to_string())
}

pub fn build_gamma_ramp(cfg: &SoftwareLutSettings) -> [u16; 768] {
    let mut ramp = [0u16; 768];
    if !cfg.enabled {
        for i in 0..256 {
            let val = ((i as u32) * 257).min(65535) as u16;
            ramp[i] = val;
            ramp[256 + i] = val;
            ramp[512 + i] = val;
        }
        return ramp;
    }

    let gamma = (cfg.gamma_pct.clamp(50, 220) as f64) / 100.0;
    let inv_gamma = 1.0 / gamma;
    let contrast = (cfg.contrast_pct.clamp(50, 150) as f64) / 100.0;
    let warmth = (cfg.warmth.clamp(0, 100) as f64) / 100.0;
    let shadow_delta = ((cfg.shadow_control.clamp(0, 100) - 50) as f64) / 50.0;
    let game_color_delta = ((cfg.game_color.clamp(0, 20) - 10) as f64) / 10.0;

    // DCB subtle color balance multipliers
    let (dcb_r, dcb_g, dcb_b) = match cfg.dcb_mode {
        1 => (1.03, 1.03, 1.03), // Miglioramento completo
        2 => (1.04, 1.01, 0.97), // Interfaccia naturale (incarnato caldo)
        3 => (0.97, 1.05, 0.97), // Verde prato
        4 => (0.96, 1.00, 1.06), // Blu cielo
        5 => (1.02, 1.02, 1.02), // Rilevamento automatico
        6 => (1.06, 1.04, 1.06), // Dimostrazione
        _ => (1.0, 1.0, 1.0),
    };

    // Filtro luce blu morbido (riduce gradualmente B e leggermente G)
    let r_mult = ((cfg.red_pct.clamp(20, 150) as f64 / 100.0) * (1.0 - warmth * 0.02) * dcb_r).min(1.35);
    let g_mult = ((cfg.green_pct.clamp(20, 150) as f64 / 100.0) * (1.0 - warmth * 0.22) * dcb_g).min(1.35);
    let b_mult = ((cfg.blue_pct.clamp(20, 150) as f64 / 100.0) * (1.0 - warmth * 0.48) * dcb_b).min(1.35);

    for i in 0..256 {
        let norm = (i as f64) / 255.0;
        let mut adj = norm.powf(inv_gamma);

        // Shadow Control: non-linear lift/crush focused on shadows while keeping pure black (i=0) anchored at 0
        if shadow_delta.abs() > 0.001 && adj > 0.0 {
            let shadow_weight = adj.powf(0.45) * (1.0 - adj).powf(2.1);
            adj = (adj + shadow_delta * 0.28 * shadow_weight).clamp(0.0, 1.0);
        }

        // Game Color: S-curve punch around midpoint
        if game_color_delta.abs() > 0.001 {
            let s_curve = adj - 0.5;
            adj = (adj + game_color_delta * 0.14 * s_curve * (1.0 - 4.0 * s_curve * s_curve).max(0.0)).clamp(0.0, 1.0);
        }

        let contrast_adj = ((adj - 0.5) * contrast + 0.5).clamp(0.0, 1.0);

        let r = (contrast_adj * r_mult * 65535.0).round().clamp(0.0, 65535.0) as u16;
        let g = (contrast_adj * g_mult * 65535.0).round().clamp(0.0, 65535.0) as u16;
        let b = (contrast_adj * b_mult * 65535.0).round().clamp(0.0, 65535.0) as u16;

        ramp[i] = r;
        ramp[256 + i] = g;
        ramp[512 + i] = b;
    }
    ramp
}

pub fn apply_software_lut(gdi_device: &str, cfg: &SoftwareLutSettings) -> bool {
    if gdi_device.is_empty() {
        return false;
    }
    let ramp = build_gamma_ramp(cfg);
    let drv_w = utf16_z("DISPLAY");
    let dev_w = utf16_z(gdi_device);
    unsafe {
        let mut hdc = CreateDCW(
            drv_w.as_ptr(),
            dev_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
        );
        if hdc.is_null() {
            hdc = CreateDCW(
                std::ptr::null(),
                dev_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            );
        }
        if hdc.is_null() {
            return false;
        }
        let ok = SetDeviceGammaRamp(hdc, ramp.as_ptr() as *const _);
        let _ = DeleteDC(hdc);
        ok != 0
    }
}

pub fn reset_software_lut(gdi_device: &str) -> bool {
    apply_software_lut(gdi_device, &SoftwareLutSettings::default())
}

pub fn query_display_topology() -> &'static str {
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    unsafe {
        for _ in 0..4 {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            if GetDisplayConfigBufferSizes(QDC_DATABASE_CURRENT, &mut path_count, &mut mode_count) != 0
                || path_count == 0
            {
                return "extend";
            }
            let mut paths = vec![std::mem::zeroed::<DISPLAYCONFIG_PATH_INFO>(); path_count as usize];
            let mut modes = vec![std::mem::zeroed::<DISPLAYCONFIG_MODE_INFO>(); mode_count as usize];
            let mut topology_id: DISPLAYCONFIG_TOPOLOGY_ID = 0;
            let status = QueryDisplayConfig(
                QDC_DATABASE_CURRENT,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                &mut topology_id,
            );
            if status == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if status != 0 {
                return "extend";
            }
            return if topology_id == DISPLAYCONFIG_TOPOLOGY_INTERNAL {
                "internal"
            } else if topology_id == DISPLAYCONFIG_TOPOLOGY_CLONE {
                "clone"
            } else if topology_id == DISPLAYCONFIG_TOPOLOGY_EXTERNAL {
                "external"
            } else {
                "extend"
            };
        }
        "extend"
    }
}

pub fn set_display_topology(mode: &str) -> Result<(), String> {
    let flag = match mode {
        "internal" => SDC_TOPOLOGY_INTERNAL,
        "clone" => SDC_TOPOLOGY_CLONE,
        "extend" => SDC_TOPOLOGY_EXTEND,
        "external" => SDC_TOPOLOGY_EXTERNAL,
        _ => return Err(format!("Topologia non valida: {}", mode)),
    };
    let status = unsafe { SetDisplayConfig(0, std::ptr::null(), 0, std::ptr::null(), SDC_APPLY | flag) };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("SetDisplayConfig fallito (codice {})", status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_ramp_when_disabled() {
        let ramp = build_gamma_ramp(&SoftwareLutSettings::default());
        assert_eq!(ramp[0], 0);
        assert_eq!(ramp[255], 65535);
        assert_eq!(ramp[256 + 128], 128 * 257);
        assert_eq!(ramp[512 + 255], 65535);
    }

    #[test]
    fn warmth_reduces_blue_more_than_red() {
        let cfg = SoftwareLutSettings {
            enabled: true,
            warmth: 80,
            ..Default::default()
        };
        let ramp = build_gamma_ramp(&cfg);
        assert!(ramp[255] > ramp[256 + 255]);
        assert!(ramp[256 + 255] > ramp[512 + 255]);
    }

    #[test]
    fn shadow_control_lifts_darks_without_clipping_white() {
        let base = build_gamma_ramp(&SoftwareLutSettings {
            enabled: true,
            ..Default::default()
        });
        let lifted = build_gamma_ramp(&SoftwareLutSettings {
            enabled: true,
            shadow_control: 90,
            ..Default::default()
        });
        assert!(lifted[32] > base[32]);
        assert_eq!(lifted[255], 65535);
    }

    #[test]
    fn night_light_cloudstore_roundtrip_matches_real_windows_blobs() {
        let real_on = vec![
            0x43, 0x42, 0x01, 0x00, 0x0A, 0x02, 0x01, 0x00, 0x2A, 0x06, 0xAB, 0xA4, 0xE5, 0xD0, 0x06,
            0x2A, 0x2B, 0x0E, 0x15, 0x43, 0x42, 0x01, 0x00, 0x10, 0x00, 0xD0, 0x0A, 0x02, 0xC6, 0x14,
            0xEF, 0x9A, 0xCC, 0x90, 0xF8, 0xE8, 0xBB, 0xEE, 0x01, 0x00, 0x00, 0x00, 0x00,
        ];
        assert!(parse_night_light_state_bytes(&real_on));
        let turned_off = build_night_light_state_bytes(&real_on, false).unwrap();
        assert!(!parse_night_light_state_bytes(&turned_off));
        assert_eq!(turned_off.len(), 41);
        let turned_on_again = build_night_light_state_bytes(&turned_off, true).unwrap();
        assert!(parse_night_light_state_bytes(&turned_on_again));
        assert_eq!(turned_on_again.len(), 43);

        let real_settings = vec![
            0x43, 0x42, 0x01, 0x00, 0x0A, 0x02, 0x01, 0x00, 0x2A, 0x06, 0xB8, 0xE7, 0xFE, 0xCF, 0x06,
            0x2A, 0x2B, 0x0E, 0x19, 0x43, 0x42, 0x01, 0x00, 0xCA, 0x14, 0x0E, 0x15, 0x00, 0xCA, 0x1E,
            0x0E, 0x07, 0x00, 0xCF, 0x28, 0xDC, 0x4C, 0xCA, 0x32, 0x00, 0xCA, 0x3C, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let pct = parse_night_light_strength_bytes(&real_settings);
        assert!(pct > 25 && pct < 50);
        let updated = build_night_light_strength_bytes(&real_settings, 80).unwrap();
        assert!((parse_night_light_strength_bytes(&updated) - 80).abs() <= 1);
    }

    #[test]
    fn invalid_night_light_and_orientation_inputs_return_err() {
        assert!(build_night_light_state_bytes(&[0u8; 5], true).is_none());
        assert!(build_night_light_strength_bytes(&[0u8; 8], 50).is_none());
        assert!(set_orientation(r"\\.\DISPLAY999", 45).is_err());
    }
}
