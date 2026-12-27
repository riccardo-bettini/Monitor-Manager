//! Local session-isolated Named Pipe IPC between `--ui` and `--daemon`.

use crate::automation::HotkeyBinding;
use crate::settings::PerfOverlayConfig;
use serde::{Deserialize, Serialize};
use std::os::windows::process::CommandExt;
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_PIPE_BUSY, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, WaitForSingleObject,
};

const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_ANONYMOUS: u32 = 0x0000_0000;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IPC_IO_TIMEOUT_MS: u32 = 1500;
const MAX_IPC_MSG_BYTES: usize = 65_536;

#[repr(C)]
#[derive(Default)]
pub(crate) struct Overlapped {
    pub internal: usize,
    pub internal_high: usize,
    pub offset: u32,
    pub offset_high: u32,
    pub h_event: HANDLE,
}

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dw_process_id: u32, p_session_id: *mut u32) -> i32;
    fn ReadFile(
        h_file: HANDLE,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn WriteFile(
        h_file: HANDLE,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn GetOverlappedResult(
        h_file: HANDLE,
        lp_overlapped: *const Overlapped,
        lp_number_of_bytes_transferred: *mut u32,
        b_wait: i32,
    ) -> i32;
    fn CancelIo(h_file: HANDLE) -> i32;
}

static RESOLVED_PIPE_NAME: OnceLock<String> = OnceLock::new();
static ASYNC_IPC_TX: OnceLock<mpsc::Sender<DaemonCommand>> = OnceLock::new();

fn fnv1a_32(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Restituisce il nome della Named Pipe isolato per sessione Windows e utente corrente.
pub fn pipe_name() -> &'static str {
    RESOLVED_PIPE_NAME.get_or_init(|| {
        let mut session_id: u32 = 0;
        unsafe {
            let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id);
        }
        let user = std::env::var("USERNAME").unwrap_or_default().to_ascii_uppercase();
        let domain = std::env::var("USERDOMAIN").unwrap_or_default().to_ascii_uppercase();
        let tag = format!("{}\\{}", domain, user);
        format!("\\\\.\\pipe\\MonitorManagerV2_S{}_{:08x}", session_id, fnv1a_32(&tag))
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonCommand {
    Ping,
    UpdatePerfOverlay(PerfOverlayConfig),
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

/// Scrive tutti i byte su un handle `FILE_FLAG_OVERLAPPED` con timeout rigido.
pub(crate) unsafe fn write_all_overlapped(handle: HANDLE, mut data: &[u8], timeout_ms: u32) -> bool {
    let ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if ev.is_null() {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    let mut ok = true;

    while !data.is_empty() {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if remaining_ms == 0 {
            ok = false;
            break;
        }
        let mut ov = Overlapped {
            h_event: ev,
            ..Default::default()
        };
        let mut written: u32 = 0;
        let res = WriteFile(
            handle,
            data.as_ptr(),
            data.len().min(u32::MAX as usize) as u32,
            &mut written,
            &mut ov,
        );
        if res == 0 {
            if GetLastError() != ERROR_IO_PENDING {
                ok = false;
                break;
            }
            if WaitForSingleObject(ev, remaining_ms) != WAIT_OBJECT_0 {
                let _ = CancelIo(handle);
                ok = false;
                break;
            }
            if GetOverlappedResult(handle, &ov, &mut written, 0) == 0 {
                ok = false;
                break;
            }
        }
        if written == 0 {
            ok = false;
            break;
        }
        data = &data[written as usize..];
    }

    CloseHandle(ev);
    ok
}

/// Legge una riga terminata da `\n` (fino a `max_bytes`) da un handle `FILE_FLAG_OVERLAPPED` con timeout.
pub(crate) unsafe fn read_line_overlapped(
    handle: HANDLE,
    max_bytes: usize,
    timeout_ms: u32,
) -> Option<Vec<u8>> {
    let ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
    if ev.is_null() {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    let mut acc = Vec::with_capacity(512);
    let mut buf = [0u8; 4096];

    loop {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if remaining_ms == 0 {
            break;
        }
        let mut ov = Overlapped {
            h_event: ev,
            ..Default::default()
        };
        let mut read_len: u32 = 0;
        let res = ReadFile(
            handle,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut read_len,
            &mut ov,
        );
        if res == 0 {
            if GetLastError() != ERROR_IO_PENDING {
                break;
            }
            if WaitForSingleObject(ev, remaining_ms) != WAIT_OBJECT_0 {
                let _ = CancelIo(handle);
                acc.clear();
                break;
            }
            if GetOverlappedResult(handle, &ov, &mut read_len, 0) == 0 {
                break;
            }
        }
        if read_len == 0 {
            break;
        }
        let slice = &buf[..read_len as usize];
        let nl_pos = slice.iter().position(|&b| b == b'\n');
        let to_take = nl_pos.map(|p| p + 1).unwrap_or(slice.len());
        if acc.len().saturating_add(to_take) > max_bytes {
            acc.clear();
            break;
        }
        acc.extend_from_slice(&slice[..to_take]);
        if nl_pos.is_some() {
            break;
        }
    }

    CloseHandle(ev);
    if acc.is_empty() {
        None
    } else {
        Some(acc)
    }
}

pub fn send_daemon_command(cmd: &DaemonCommand) -> Option<DaemonResponse> {
    let payload = match serde_json::to_string(cmd) {
        Ok(mut s) => {
            s.push('\n');
            s
        }
        Err(_) => return None,
    };

    let pipe_w = to_wide_null(pipe_name());
    unsafe {
        let mut handle = INVALID_HANDLE_VALUE;
        for _attempt in 0..3 {
            let h = CreateFileW(
                pipe_w.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_OVERLAPPED
                    | SECURITY_SQOS_PRESENT
                    | SECURITY_ANONYMOUS,
                std::ptr::null_mut(),
            );
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                handle = h;
                break;
            }
            if GetLastError() == ERROR_PIPE_BUSY {
                let _ = WaitNamedPipeW(pipe_w.as_ptr(), 150);
            } else {
                break;
            }
        }
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }

        let wrote = write_all_overlapped(handle, payload.as_bytes(), IPC_IO_TIMEOUT_MS);
        let resp = if wrote {
            read_line_overlapped(handle, MAX_IPC_MSG_BYTES, IPC_IO_TIMEOUT_MS).and_then(|acc| {
                let line = std::str::from_utf8(&acc).ok()?.trim();
                serde_json::from_str::<DaemonResponse>(line).ok()
            })
        } else {
            None
        };
        CloseHandle(handle);
        resp
    }
}

/// Fire-and-forget IPC helper backed by a single ordered worker thread (zero thread storms).
pub fn send_daemon_command_async(cmd: DaemonCommand) {
    let tx = ASYNC_IPC_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<DaemonCommand>();
        let _ = std::thread::Builder::new()
            .name("ipc-async-worker".into())
            .spawn(move || {
                while let Ok(command) = rx.recv() {
                    let _ = send_daemon_command(&command);
                }
            });
        tx
    });
    let _ = tx.send(cmd);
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
