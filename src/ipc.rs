//! Local Named Pipe IPC (`\\.\pipe\MonitorManagerV2`) between `--ui` and `--daemon`.

use crate::automation::HotkeyBinding;
use crate::gameplus_overlay::OverlayConfig;
use crate::settings::PerfOverlayConfig;
use serde::{Deserialize, Serialize};
use std::os::windows::process::CommandExt;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

#[link(name = "kernel32")]
extern "system" {
    fn ReadFile(
        h_file: HANDLE,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut std::ffi::c_void,
    ) -> i32;
    fn WriteFile(
        h_file: HANDLE,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut std::ffi::c_void,
    ) -> i32;
}

pub const PIPE_NAME: &str = "\\\\.\\pipe\\MonitorManagerV2";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonCommand {
    Ping,
    UpdatePerfOverlay(PerfOverlayConfig),
    UpdateGamePlusOverlay(OverlayConfig),
    UpdateHotkeys {
        enabled: bool,
        bindings: Vec<HotkeyBinding>,
    },
    SetBrightness {
        monitor_id: usize,
        value: u32,
    },
    SetVcp {
        monitor_id: usize,
        code: u8,
        value: u32,
    },
    ToggleNightLight,
    ReloadSettings,
    ShutdownDaemon,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    pub daemon_pid: u32,
    pub message: String,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn send_daemon_command(cmd: &DaemonCommand) -> Option<DaemonResponse> {
    let payload = match serde_json::to_string(cmd) {
        Ok(mut s) => {
            s.push('\n');
            s
        }
        Err(_) => return None,
    };

    let pipe_w = to_wide_null(PIPE_NAME);
    unsafe {
        // Quick wait up to 150ms if pipe is momentarily busy
        let _ = WaitNamedPipeW(pipe_w.as_ptr(), 150);
        let handle = CreateFileW(
            pipe_w.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }

        let bytes = payload.as_bytes();
        let mut written: u32 = 0;
        let write_ok = WriteFile(
            handle,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        );
        if write_ok == 0 {
            CloseHandle(handle);
            return None;
        }

        let mut buf = [0u8; 4096];
        let mut read_len: u32 = 0;
        let read_ok = ReadFile(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut read_len,
            std::ptr::null_mut(),
        );
        CloseHandle(handle);

        if read_ok != 0 && read_len > 0 {
            let line = std::str::from_utf8(&buf[..read_len as usize]).ok()?.trim();
            serde_json::from_str::<DaemonResponse>(line).ok()
        } else {
            None
        }
    }
}

pub fn is_daemon_running() -> bool {
    send_daemon_command(&DaemonCommand::Ping)
        .map(|r| r.ok)
        .unwrap_or(false)
}

pub fn ensure_daemon_running() -> bool {
    if is_daemon_running() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let spawn_res = std::process::Command::new(exe)
        .arg("--daemon")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if spawn_res.is_err() {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if is_daemon_running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    false
}
