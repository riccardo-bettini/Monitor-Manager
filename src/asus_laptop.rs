//! Native ASUS TUF / ROG Laptop Hardware Integration (`\\.\ATKACPI` + BIOS identity)
//! Supports reading & toggling ASUS Panel Overdrive (`0x00050019`) without requiring Armoury Crate.

use std::ffi::c_void;

const IOCTL_ATKACPI_METHOD: u32 = 0x0022_240C;
const ASUS_METHOD_DSTS: u32 = 0x5354_5344; // "DSTS"
const ASUS_METHOD_DEVS: u32 = 0x5356_4544; // "DEVS"
const DEV_PANEL_OVERDRIVE: u32 = 0x0005_0019;

const GENERIC_READ_WRITE: u32 = 0xC000_0000;
const FILE_SHARE_READ_WRITE: u32 = 0x0000_0003;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE_VALUE: isize = -1;

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: isize,
    ) -> isize;
    fn DeviceIoControl(
        h_device: isize,
        dw_io_control_code: u32,
        lp_in_buffer: *const c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(h_object: isize) -> i32;
}

#[derive(Debug, Clone)]
pub struct AsusLaptopInfo {
    pub is_asus_laptop: bool,
    pub model_name: String,
    pub panel_overdrive_supported: bool,
    pub panel_overdrive_enabled: bool,
}

impl Default for AsusLaptopInfo {
    fn default() -> Self {
        Self {
            is_asus_laptop: false,
            model_name: String::new(),
            panel_overdrive_supported: false,
            panel_overdrive_enabled: false,
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_bios_string(value_name: &str) -> String {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    let subkey = to_wide_null("HARDWARE\\DESCRIPTION\\System\\BIOS");
    let vname = to_wide_null(value_name);
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return String::new();
        }
        let mut buf = vec![0u16; 128];
        let mut bytes: u32 = (buf.len() * 2) as u32;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            vname.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr() as *mut u8,
            &mut bytes,
        );
        let _ = RegCloseKey(hkey);
        if rc == 0 {
            let chars = (bytes as usize) / 2;
            let end = buf[..chars.min(buf.len())]
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(chars.min(buf.len()));
            String::from_utf16_lossy(&buf[..end]).trim().to_string()
        } else {
            String::new()
        }
    }
}

pub fn build_atk_dsts_packet(device_id: u32) -> [u8; 16] {
    let mut pkt = [0u8; 16];
    pkt[0..4].copy_from_slice(&ASUS_METHOD_DSTS.to_le_bytes());
    pkt[4..8].copy_from_slice(&4u32.to_le_bytes());
    pkt[8..12].copy_from_slice(&device_id.to_le_bytes());
    pkt
}

pub fn build_atk_devs_packet(device_id: u32, value: u32) -> [u8; 16] {
    let mut pkt = [0u8; 16];
    pkt[0..4].copy_from_slice(&ASUS_METHOD_DEVS.to_le_bytes());
    pkt[4..8].copy_from_slice(&8u32.to_le_bytes());
    pkt[8..12].copy_from_slice(&device_id.to_le_bytes());
    pkt[12..16].copy_from_slice(&value.to_le_bytes());
    pkt
}

fn call_atk_acpi(in_buf: &[u8]) -> Option<u32> {
    let dev_w = to_wide_null("\\\\.\\ATKACPI");
    unsafe {
        let handle = CreateFileW(
            dev_w.as_ptr(),
            GENERIC_READ_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if handle == 0 || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut out_buf = [0u8; 32];
        let mut bytes_ret = 0u32;
        let ok = DeviceIoControl(
            handle,
            IOCTL_ATKACPI_METHOD,
            in_buf.as_ptr().cast::<c_void>(),
            in_buf.len() as u32,
            out_buf.as_mut_ptr().cast::<c_void>(),
            out_buf.len() as u32,
            &mut bytes_ret,
            std::ptr::null_mut(),
        );
        CloseHandle(handle);
        if ok != 0 && bytes_ret >= 4 {
            Some(u32::from_le_bytes([out_buf[0], out_buf[1], out_buf[2], out_buf[3]]))
        } else {
            None
        }
    }
}

pub fn query_asus_panel_overdrive() -> Option<bool> {
    let status = call_atk_acpi(&build_atk_dsts_packet(DEV_PANEL_OVERDRIVE))?;
    // Rigetta codici errore BIOS ATKACPI (0xFFFF_FFFE / 0xFFFF_FFFF) che hanno il bit 16 alto
    if status == 0xFFFF_FFFE || status == 0xFFFF_FFFF {
        return None;
    }
    // Bit 16 (0x0001_0000) indica presenza/supporto in ASUS ATK DSTS (high word == 0x0001)
    if (status & 0xFFFF_0000) == 0x0001_0000 {
        Some((status & 0x1) != 0)
    } else {
        None
    }
}

pub fn set_asus_panel_overdrive(enabled: bool) -> Result<(), String> {
    let val = if enabled { 1 } else { 0 };
    match call_atk_acpi(&build_atk_devs_packet(DEV_PANEL_OVERDRIVE, val)) {
        Some(res) if res != 0 && res < 0x8000_0000 => Ok(()),
        Some(_) => Err("ASUS ATKACPI ha rifiutato il comando Panel Overdrive".to_string()),
        None => Err("Interfaccia ASUS ATKACPI non accessibile".to_string()),
    }
}

pub fn detect_asus_laptop_info() -> AsusLaptopInfo {
    let mfr = read_bios_string("SystemManufacturer").to_uppercase();
    let prod = read_bios_string("SystemProductName");
    let is_asus_mfr = mfr.contains("ASUSTEK") || mfr.contains("ASUS");
    let has_internal_wmi = !crate::wmi_brightness::query_wmi_panels().is_empty();
    let (panel_overdrive_supported, panel_overdrive_enabled) = if is_asus_mfr && has_internal_wmi {
        match query_asus_panel_overdrive() {
            Some(en) => (true, en),
            None => (false, false),
        }
    } else {
        (false, false)
    };
    let is_asus_laptop = is_asus_mfr && has_internal_wmi;
    AsusLaptopInfo {
        is_asus_laptop,
        model_name: prod,
        panel_overdrive_supported,
        panel_overdrive_enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_atk_dsts_and_devs_packets_correctly() {
        let dsts = build_atk_dsts_packet(DEV_PANEL_OVERDRIVE);
        assert_eq!(&dsts[0..4], b"DSTS");
        assert_eq!(u32::from_le_bytes([dsts[4], dsts[5], dsts[6], dsts[7]]), 4);
        assert_eq!(
            u32::from_le_bytes([dsts[8], dsts[9], dsts[10], dsts[11]]),
            0x0005_0019
        );

        let devs = build_atk_devs_packet(DEV_PANEL_OVERDRIVE, 1);
        assert_eq!(&devs[0..4], b"DEVS");
        assert_eq!(u32::from_le_bytes([devs[4], devs[5], devs[6], devs[7]]), 8);
        assert_eq!(
            u32::from_le_bytes([devs[12], devs[13], devs[14], devs[15]]),
            1
        );
    }

    #[test]
    fn detect_asus_laptop_info_does_not_panic() {
        let _ = detect_asus_laptop_info();
    }
}
