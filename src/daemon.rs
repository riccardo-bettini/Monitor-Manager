//! Zero-Impact Background Daemon (`monitor-manager.exe --daemon`).
//! Pure Win32: NO Slint, NO winit, NO OpenGL, 0 MB VRAM, 0 wakeups/sec in idle.

use crate::asus_vcp::DwcConfig;
use crate::automation::GlobalHotkeyService;
use crate::ddc::{DdcEngine, VCP_BRIGHTNESS, VCP_INPUT_SOURCE};
use crate::ipc::{self, DaemonCommand, DaemonResponse};
use crate::perf_overlay::PerfOverlayEngine;
use crate::settings::{AppSettings, PerfOverlayConfig};
use crate::win_display;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED,
    HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};

const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const SDDL_REVISION_1: u32 = 1;

#[link(name = "kernel32")]
extern "system" {
    fn ConnectNamedPipe(h_named_pipe: HANDLE, lp_overlapped: *mut ipc::Overlapped) -> i32;
    fn CancelIo(h_file: HANDLE) -> i32;
    fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut std::ffi::c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
}
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, KillTimer, LoadIconW,
    LoadImageW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetTimer, TrackPopupMenuEx, TranslateMessage, IDI_APPLICATION,
    IMAGE_ICON, LR_SHARED, MF_SEPARATOR, MF_STRING, MSG, PBT_APMRESUMEAUTOMATIC, SM_CXSMICON,
    SM_CYSMICON, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST,
    WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY_CALLBACK: u32 = WM_USER + 101;
const WM_APP_SHUTDOWN: u32 = WM_USER + 102;
const WM_APP_SYNC_TIMER: u32 = WM_USER + 103;
const TRAY_UID: u32 = 1;
const TIMER_ID_SCHEDULES: usize = 1;
const TIMER_ID_RESCAN: usize = 2;
const SCHEDULE_POLL_MS: u32 = 60_000;

const IDM_OPEN_UI: u32 = 1001;
const IDM_NIGHT_LIGHT: u32 = 1002;
const IDM_EXIT: u32 = 1003;
const IDM_PRESET_BASE: u32 = 2000;

static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RESCAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub const DAEMON_MUTEX_NAME: &str = "Local\\MonitorManager_Demo_Daemon_Mutex_v2";
pub const UI_WAKE_EVENT_NAME: &str = "Local\\MonitorManager_Demo_UI_Wake_v2";

fn utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn trim_process_working_set() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(
            hProcess: isize,
            dwMinimumWorkingSetSize: usize,
            dwMaximumWorkingSetSize: usize,
        ) -> i32;
    }
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

struct DaemonState {
    ddc: Arc<DdcEngine>,
    perf: Arc<PerfOverlayEngine>,
    hotkeys: GlobalHotkeyService,
    settings: Arc<Mutex<AppSettings>>,
    dwc: Arc<Mutex<DwcConfig>>,
    perf_cfg: Arc<Mutex<PerfOverlayConfig>>,
    shutting_down: Arc<AtomicBool>,
    msg_hwnd: Arc<AtomicIsize>,
    night_care_applied: Arc<Mutex<Option<bool>>>,
}

fn launch_or_wake_ui() {
    unsafe {
        let ev_name = utf16_z(UI_WAKE_EVENT_NAME);
        let ev = OpenEventW(EVENT_MODIFY_STATE, 0, ev_name.as_ptr());
        if !ev.is_null() {
            let _ = SetEvent(ev);
            CloseHandle(ev);
            return;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--ui").spawn();
    }
}

fn handle_hotkey_action(state: &DaemonState, action: &str) {
    match action {
        "brightness_up" | "brightness_down" => {
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons.first() {
                let cur = m.brightness.current as i32;
                let next = if action == "brightness_up" {
                    (cur + 10).min(100) as u32
                } else {
                    (cur - 10).max(0) as u32
                };
                let sync = state.settings.lock().unwrap_or_else(|e| e.into_inner()).sync_monitors;
                state.ddc.set_vcp_value(m.id, VCP_BRIGHTNESS, next, sync);
            }
        }
        "toggle_crosshair" => {
            let preferred = state
                .dwc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clamped_preferred_crosshair();
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons
                .iter()
                .find(|m| m.asus.is_asus && m.ddc_supported)
            {
                let next_ui = if m.asus.crosshair_style > 0 { 0 } else { preferred };
                let vcp_val = m.asus.crosshair_ui_to_vcp(next_ui);
                state.ddc.send_discrete_vcp(
                    m.id,
                    crate::asus_vcp::vcp::GAMEPLUS_CROSSHAIR,
                    vcp_val,
                );
            } else if let Some(m) = mons
                .iter()
                .find(|m| m.aoc.is_aoc && m.aoc.dial_point_hw && m.ddc_supported)
            {
                let next = if m.aoc.dial_point_enabled { 0 } else { 1 };
                state.ddc.send_discrete_vcp(
                    m.id,
                    crate::aoc_vcp::vcp::DIAL_POINT,
                    next,
                );
            }
        }
        "cycle_gamevisual" => {
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons
                .iter()
                .find(|m| m.asus.is_asus && m.asus.gamevisual_supported && m.ddc_supported)
            {
                let next_mode = if m.asus.gamevisual_mode >= 9 || m.asus.gamevisual_mode < 1 {
                    1
                } else {
                    (m.asus.gamevisual_mode + 1) as u32
                };
                state
                    .ddc
                    .send_discrete_vcp(m.id, crate::asus_vcp::vcp::GAME_VISUAL, next_mode);
            }
        }
        "cycle_input" => {
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons.iter().find(|m| m.ddc_supported && !m.asus.input_options.is_empty())
            {
                let cur = m.input_source.current;
                let opts = &m.asus.input_options;
                let idx = opts.iter().position(|o| o.value == cur).unwrap_or(0);
                let next = opts[(idx + 1) % opts.len()].value;
                state.ddc.send_discrete_vcp(m.id, VCP_INPUT_SOURCE, next);
            }
        }
        "night_care" => {
            let nl = win_display::get_windows_night_light();
            let _ = win_display::set_windows_night_light(!nl.enabled, nl.strength_pct);
        }
        "toggle_hdr" => {
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons.first() {
                if m.os_info.hdr_supported {
                    let hdr_map = win_display::query_hdr_map();
                    let live_enabled = hdr_map
                        .get(&m.gdi_device)
                        .map(|(_, en)| *en)
                        .unwrap_or(m.os_info.hdr_enabled);
                    let _ = win_display::set_hdr_enabled(&m.gdi_device, !live_enabled);
                }
            }
        }
        _ => {}
    }
}

fn tick_daemon_schedules(state: &DaemonState) {
    let dwc = state.dwc.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if dwc.ai_night_schedule {
        let hour = crate::automation::current_local_hour();
        let active = crate::automation::is_night_care_hour(
            hour,
            dwc.ai_night_start_hour as u8,
            dwc.ai_night_end_hour as u8,
        );
        let mut last = state
            .night_care_applied
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *last != Some(active) {
            *last = Some(active);
            let nl = win_display::get_windows_night_light();
            if nl.enabled != active {
                let _ = win_display::set_windows_night_light(active, nl.strength_pct);
            }
            let level = if active { 3 } else { 0 };
            for m in state.ddc.get_cached_monitors() {
                if m.asus.is_asus && m.asus.blue_light_supported && m.ddc_supported {
                    state
                        .ddc
                        .set_vcp_value(m.id, m.asus.blue_light_vcp, level, false);
                }
            }
        }
    }
}

fn handle_ipc_command(state: &DaemonState, cmd: DaemonCommand) -> DaemonResponse {
    let pid = std::process::id();
    match cmd {
        DaemonCommand::Ping => DaemonResponse {
            ok: true,
            daemon_pid: pid,
            message: "pong".into(),
        },
        DaemonCommand::UpdatePerfOverlay(mut cfg) => {
            cfg.sanitize();
            *state.perf_cfg.lock().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
            {
                let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                s.perf_overlay = cfg.clone();
                // UI is the sole writer of settings.json to prevent cross-process clobbering.
            }
            state.perf.update_config(cfg);
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "perf_updated".into(),
            }
        }
        DaemonCommand::UpdateHotkeys { enabled, bindings } => {
            state.hotkeys.update_bindings(enabled, bindings);
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "hotkeys_updated".into(),
            }
        }
        DaemonCommand::SetBrightness { monitor_id, value } => {
            let sync = state.settings.lock().unwrap_or_else(|e| e.into_inner()).sync_monitors;
            state.ddc.set_vcp_value(monitor_id, VCP_BRIGHTNESS, value, sync);
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "brightness_set".into(),
            }
        }
        DaemonCommand::SetVcp {
            monitor_id,
            code,
            value,
        } => {
            let sync = state.settings.lock().unwrap_or_else(|e| e.into_inner()).sync_monitors;
            state.ddc.set_vcp_value(monitor_id, code, value, sync);
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "vcp_set".into(),
            }
        }
        DaemonCommand::ToggleNightLight => {
            let nl = win_display::get_windows_night_light();
            let res = win_display::set_windows_night_light(!nl.enabled, nl.strength_pct);
            DaemonResponse {
                ok: res.is_ok(),
                daemon_pid: pid,
                message: "night_light_toggled".into(),
            }
        }
        DaemonCommand::ReloadSettings => {
            let s = AppSettings::load();
            let perf = s.perf_overlay.clone();
            *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = s;
            *state.perf_cfg.lock().unwrap_or_else(|e| e.into_inner()) = perf.clone();
            state.perf.update_config(perf);
            let dwc = DwcConfig::load();
            state
                .hotkeys
                .update_bindings(dwc.hotkeys_enabled, dwc.hotkeys.clone());
            *state.dwc.lock().unwrap_or_else(|e| e.into_inner()) = dwc;
            // Riallinea lo stato del timer schedule sul thread finestra del daemon (0 wakeup se disattivo)
            let hwnd = state.msg_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                unsafe {
                    PostMessageW(hwnd as HWND, WM_APP_SYNC_TIMER, 0, 0);
                }
            }
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "settings_reloaded".into(),
            }
        }
        DaemonCommand::ShutdownDaemon => {
            request_daemon_shutdown(state);
            DaemonResponse {
                ok: true,
                daemon_pid: pid,
                message: "shutting_down".into(),
            }
        }
    }
}

fn request_daemon_shutdown(state: &DaemonState) {
    state.shutting_down.store(true, Ordering::SeqCst);
    let hwnd = state.msg_hwnd.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd as HWND, WM_APP_SHUTDOWN, 0, 0);
        }
    }
}

fn spawn_pipe_server(state: Arc<DaemonState>) {
    let _ = thread::Builder::new()
        .name("daemon-ipc-pipe".into())
        .spawn(move || unsafe {
            let pipe_name = utf16_z(ipc::pipe_name());
            // DACL owner-only: consente accesso completo esclusivamente all'utente proprietario.
            let sddl = utf16_z("D:(A;;GA;;;OW)");
            let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
            let has_sd = ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) != 0
                && !sd.is_null();

            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };

            let pipe = CreateNamedPipeW(
                pipe_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                if has_sd { &sa } else { std::ptr::null() },
            );
            if has_sd {
                let _ = LocalFree(sd);
            }
            if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                return;
            }

            let connect_ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if connect_ev.is_null() {
                CloseHandle(pipe);
                return;
            }

            while !state.shutting_down.load(Ordering::Relaxed) {
                let mut ov = ipc::Overlapped {
                    h_event: connect_ev,
                    ..Default::default()
                };
                let mut connected = ConnectNamedPipe(pipe, &mut ov) != 0;
                if !connected {
                    let err = GetLastError();
                    if err == ERROR_PIPE_CONNECTED {
                        connected = true;
                    } else if err == ERROR_IO_PENDING {
                        while !state.shutting_down.load(Ordering::Relaxed) {
                            if WaitForSingleObject(connect_ev, 250) == WAIT_OBJECT_0 {
                                connected = true;
                                break;
                            }
                        }
                        if !connected {
                            let _ = CancelIo(pipe);
                            break;
                        }
                    } else {
                        thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                }

                if state.shutting_down.load(Ordering::Relaxed) {
                    let _ = DisconnectNamedPipe(pipe);
                    break;
                }

                if connected {
                    if let Some(acc) = ipc::read_line_overlapped(pipe, 65_536, 2000) {
                        if let Ok(text) = std::str::from_utf8(&acc) {
                            let line = text.trim();
                            let resp = match serde_json::from_str::<DaemonCommand>(line) {
                                Ok(cmd) => handle_ipc_command(&state, cmd),
                                Err(_) => DaemonResponse {
                                    ok: false,
                                    daemon_pid: std::process::id(),
                                    message: "invalid_command".into(),
                                },
                            };
                            if let Ok(mut out) = serde_json::to_string(&resp) {
                                out.push('\n');
                                if ipc::write_all_overlapped(pipe, out.as_bytes(), 2000) {
                                    let _ = FlushFileBuffers(pipe);
                                }
                            }
                        }
                    }
                    let _ = DisconnectNamedPipe(pipe);
                }
            }

            CloseHandle(connect_ev);
            CloseHandle(pipe);
        });
}

static TRAY_MENU_OPEN: AtomicBool = AtomicBool::new(false);

unsafe fn build_tray_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let hinst = GetModuleHandleW(std::ptr::null());
    let cx = GetSystemMetrics(SM_CXSMICON).max(16);
    let cy = GetSystemMetrics(SM_CYSMICON).max(16);
    let mut hicon = LoadImageW(hinst, std::ptr::without_provenance::<u16>(1), IMAGE_ICON, cx, cy, LR_SHARED);
    if hicon.is_null() {
        hicon = LoadIconW(hinst, std::ptr::without_provenance::<u16>(1)) as _;
    }
    if hicon.is_null() {
        hicon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) as _;
    }
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = hicon as _;
    let tip_str = format!("Monitor Manager v{}", crate::updater::APP_VERSION);
    let tip = utf16_z(&tip_str);
    for (dst, src) in nid.szTip.iter_mut().zip(tip.iter()) {
        *dst = *src;
    }
    nid
}

unsafe fn sync_schedule_timer(hwnd: HWND, state: &DaemonState) {
    let need_timer = state
        .dwc
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ai_night_schedule;
    if need_timer {
        SetTimer(hwnd, TIMER_ID_SCHEDULES, SCHEDULE_POLL_MS, None);
    } else {
        KillTimer(hwnd, TIMER_ID_SCHEDULES);
    }
}

unsafe fn show_right_tray_menu(hwnd: HWND, state: &DaemonState) {
    if TRAY_MENU_OPEN
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let menu = CreatePopupMenu();
    if menu.is_null() {
        TRAY_MENU_OPEN.store(false, Ordering::Release);
        return;
    }

    let is_en = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .language
        == "en";

    let open_lbl = utf16_z(if is_en { "Open Monitor Manager" } else { "Apri Monitor Manager" });
    AppendMenuW(menu, MF_STRING, IDM_OPEN_UI as usize, open_lbl.as_ptr());

    // Preset Multi-Monitor rapidi direttamente dalla tray (0 MB VRAM!)
    let store = crate::presets::PresetStore::load();
    let presets_snapshot: Vec<crate::presets::MultiMonitorPreset> =
        store.presets.into_iter().take(10).collect();
    if !presets_snapshot.is_empty() {
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        for (idx, p) in presets_snapshot.iter().enumerate() {
            let lbl = utf16_z(&format!("★ {}", p.name));
            AppendMenuW(menu, MF_STRING, (IDM_PRESET_BASE as usize) + idx, lbl.as_ptr());
        }
    }

    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let nl_lbl = utf16_z(if is_en { "Toggle Night Light" } else { "Attiva/Disattiva Luce Notturna" });
    AppendMenuW(menu, MF_STRING, IDM_NIGHT_LIGHT as usize, nl_lbl.as_ptr());

    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let exit_lbl = utf16_z(if is_en { "Exit" } else { "Esci" });
    AppendMenuW(menu, MF_STRING, IDM_EXIT as usize, exit_lbl.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenuEx(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    TRAY_MENU_OPEN.store(false, Ordering::Release);

    execute_menu_cmd(cmd as u32, state, &presets_snapshot);
}

fn execute_menu_cmd(cmd: u32, state: &DaemonState, presets: &[crate::presets::MultiMonitorPreset]) {
    if cmd >= IDM_PRESET_BASE && ((cmd - IDM_PRESET_BASE) as usize) < presets.len() {
        let preset = presets[(cmd - IDM_PRESET_BASE) as usize].clone();
        let ddc = Arc::clone(&state.ddc);
        thread::spawn(move || {
            let _ = crate::presets::apply_preset_to_hardware(&ddc, &preset);
            trim_process_working_set();
        });
        return;
    }
    match cmd {
        IDM_OPEN_UI => launch_or_wake_ui(),
        IDM_NIGHT_LIGHT => {
            thread::spawn(|| {
                let nl = win_display::get_windows_night_light();
                let _ = win_display::set_windows_night_light(!nl.enabled, nl.strength_pct);
            });
        }
        IDM_EXIT => request_daemon_shutdown(state),
        _ => {}
    }
}

static GLOBAL_DAEMON_STATE: Mutex<Option<Arc<DaemonState>>> = Mutex::new(None);

fn get_daemon_state() -> Option<Arc<DaemonState>> {
    GLOBAL_DAEMON_STATE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(Arc::clone))
}

unsafe extern "system" fn daemon_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        let nid = build_tray_nid(hwnd);
        Shell_NotifyIconW(NIM_ADD, &nid);
        return 0;
    }

    match msg {
        WM_TRAY_CALLBACK => {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                launch_or_wake_ui();
            } else if ev == WM_RBUTTONUP {
                if let Some(st) = get_daemon_state() {
                    show_right_tray_menu(hwnd, &st);
                }
            }
            0
        }
        WM_DISPLAYCHANGE => {
            // Debounce di 700ms per evitare tempeste di thread su dock/undock/cambio risoluzione
            SetTimer(hwnd, TIMER_ID_RESCAN, 700, None);
            0
        }
        WM_POWERBROADCAST => {
            if wparam as u32 == PBT_APMRESUMEAUTOMATIC {
                // Attende 2.5s al risveglio dallo standby così i monitor riattivano il bus DDC/CI
                SetTimer(hwnd, TIMER_ID_RESCAN, 2500, None);
            }
            1
        }
        WM_APP_SYNC_TIMER => {
            if let Some(st) = get_daemon_state() {
                sync_schedule_timer(hwnd, &st);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID_SCHEDULES {
                if let Some(st) = get_daemon_state() {
                    tick_daemon_schedules(&st);
                }
            } else if wparam == TIMER_ID_RESCAN {
                KillTimer(hwnd, TIMER_ID_RESCAN);
                if RESCAN_IN_FLIGHT
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    if let Some(st) = get_daemon_state() {
                        let ddc = Arc::clone(&st.ddc);
                        let order = st
                            .settings
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .monitor_order
                            .clone();
                        thread::spawn(move || {
                            let _ = ddc.scan_monitors_ordered(&order);
                            RESCAN_IN_FLIGHT.store(false, Ordering::Release);
                            trim_process_working_set();
                        });
                    } else {
                        RESCAN_IN_FLIGHT.store(false, Ordering::Release);
                    }
                }
            }
            0
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                if let Some(st) = get_daemon_state() {
                    st.shutting_down.store(true, Ordering::SeqCst);
                }
                DestroyWindow(hwnd);
            }
            0
        }
        WM_APP_SHUTDOWN => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_ID_SCHEDULES);
            KillTimer(hwnd, TIMER_ID_RESCAN);
            let nid = build_tray_nid(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_daemon() {
    crate::updater::cleanup_old_executable();
    unsafe {
        let mutex_name = utf16_z(DAEMON_MUTEX_NAME);
        let mutex_handle = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if mutex_handle.is_null() {
            return;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(mutex_handle);
            return;
        }

        let settings = AppSettings::load();
        let dwc = DwcConfig::load();
        let perf_cfg_init = settings.perf_overlay.clone();

        let ddc = Arc::new(DdcEngine::new());
        let order = settings.monitor_order.clone();
        {
            let ddc_scan = Arc::clone(&ddc);
            thread::spawn(move || {
                let _ = ddc_scan.scan_monitors_ordered(&order);
                // Rilascia i buffer allocati durante la scansione iniziale DDC/WMI
                trim_process_working_set();
            });
        }

        let perf = Arc::new(PerfOverlayEngine::spawn());
        perf.update_config(perf_cfg_init.clone());

        let shutting_down = Arc::new(AtomicBool::new(false));
        let msg_hwnd = Arc::new(AtomicIsize::new(0));

        let settings_arc = Arc::new(Mutex::new(settings));
        let dwc_arc = Arc::new(Mutex::new(dwc.clone()));
        let perf_cfg_arc = Arc::new(Mutex::new(perf_cfg_init));

        let hotkey_state_holder: Arc<Mutex<Option<Weak<DaemonState>>>> = Arc::new(Mutex::new(None));
        let hk_holder_cb = Arc::clone(&hotkey_state_holder);
        let hotkeys = GlobalHotkeyService::spawn(move |action| {
            let st_opt = hk_holder_cb
                .lock()
                .ok()
                .and_then(|g| g.as_ref().and_then(|w| w.upgrade()));
            if let Some(st) = st_opt {
                handle_hotkey_action(&st, &action);
            }
        });
        hotkeys.update_bindings(dwc.hotkeys_enabled, dwc.hotkeys.clone());

        let state = Arc::new(DaemonState {
            ddc,
            perf,
            hotkeys,
            settings: settings_arc,
            dwc: dwc_arc,
            perf_cfg: perf_cfg_arc,
            shutting_down: Arc::clone(&shutting_down),
            msg_hwnd: Arc::clone(&msg_hwnd),
            night_care_applied: Arc::new(Mutex::new(None)),
        });
        *hotkey_state_holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(&state));
        *GLOBAL_DAEMON_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&state));

        spawn_pipe_server(Arc::clone(&state));

        let tb_name = utf16_z("TaskbarCreated");
        TASKBAR_CREATED_MSG.store(RegisterWindowMessageW(tb_name.as_ptr()), Ordering::Relaxed);

        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = utf16_z("MonitorManagerDaemonMsgWnd");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(daemon_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: cls.as_ptr(),
        };
        RegisterClassW(&wc);

        let wnd_title = utf16_z("MonitorManagerDaemon");
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls.as_ptr(),
            wnd_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            shutting_down.store(true, Ordering::SeqCst);
            *hotkey_state_holder.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *GLOBAL_DAEMON_STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
            CloseHandle(mutex_handle);
            return;
        }
        msg_hwnd.store(hwnd as isize, Ordering::Release);

        // Registra icona tray nativa Win32 (risorsa PE ID 1 con fallback IDI_APPLICATION)
        let nid = build_tray_nid(hwnd);
        Shell_NotifyIconW(NIM_ADD, &nid);
        // Arma il timer schedule SOLO se Night Care è attivo (0 wakeup/sec quando spento)
        sync_schedule_timer(hwnd, &state);

        trim_process_working_set();

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        *hotkey_state_holder.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *GLOBAL_DAEMON_STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        CloseHandle(mutex_handle);
    }
}
