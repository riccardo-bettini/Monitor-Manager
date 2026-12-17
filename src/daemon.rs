//! Zero-Impact Background Daemon (`monitor-manager.exe --daemon`).
//! Pure Win32: NO Slint, NO winit, NO OpenGL, 0 MB VRAM, 0 wakeups/sec in idle.

use crate::asus_vcp::DwcConfig;
use crate::automation::GlobalHotkeyService;
use crate::ddc::{DdcEngine, VCP_BRIGHTNESS};
use crate::ipc::{DaemonCommand, DaemonResponse, PIPE_NAME};
use crate::perf_overlay::PerfOverlayEngine;
use crate::settings::{AppSettings, PerfOverlayConfig};
use crate::win_display;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, HANDLE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{FlushFileBuffers, PIPE_ACCESS_DUPLEX};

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
    fn ConnectNamedPipe(h_named_pipe: HANDLE, lp_overlapped: *mut std::ffi::c_void) -> i32;
}
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_NOTIFY,
    REG_NOTIFY_CHANGE_LAST_SET,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForMultipleObjects, EVENT_MODIFY_STATE,
    INFINITE,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenuEx, TranslateMessage, MF_SEPARATOR,
    MF_STRING, MSG, PBT_APMRESUMEAUTOMATIC, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, WM_DESTROY, WM_DISPLAYCHANGE, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

const WM_TRAY_CALLBACK: u32 = WM_USER + 101;
const WM_APP_SHUTDOWN: u32 = WM_USER + 102;
const TRAY_UID: u32 = 1;

const IDM_OPEN_UI: u32 = 1001;
const IDM_EXIT: u32 = 1002;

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
    nl_stop_event: Arc<AtomicIsize>,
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
        "night_care" => {
            let nl = win_display::get_windows_night_light();
            let _ = win_display::set_windows_night_light(!nl.enabled, nl.strength_pct);
        }
        "toggle_hdr" => {
            let mons = state.ddc.get_cached_monitors();
            if let Some(m) = mons.first() {
                if m.os_info.hdr_supported {
                    let _ = win_display::set_hdr_enabled(&m.gdi_device, !m.os_info.hdr_enabled);
                }
            }
        }
        _ => {}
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
        DaemonCommand::UpdatePerfOverlay(cfg) => {
            *state.perf_cfg.lock().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
            {
                let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                s.perf_overlay = cfg.clone();
                let _ = s.save();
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
    let stop_ev = state.nl_stop_event.load(Ordering::Acquire);
    if stop_ev != 0 {
        unsafe {
            let _ = SetEvent(stop_ev as *mut c_void);
        }
    }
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
            let pipe_name = utf16_z(PIPE_NAME);
            while !state.shutting_down.load(Ordering::Relaxed) {
                let pipe = CreateNamedPipeW(
                    pipe_name.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                );
                if pipe == INVALID_HANDLE_VALUE || pipe.is_null() {
                    thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }

                let connected =
                    ConnectNamedPipe(pipe, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED;
                if state.shutting_down.load(Ordering::Relaxed) {
                    let _ = DisconnectNamedPipe(pipe);
                    CloseHandle(pipe);
                    break;
                }
                if connected {
                    let mut buf = [0u8; 4096];
                    let mut read_len: u32 = 0;
                    if ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut read_len, std::ptr::null_mut()) != 0
                        && read_len > 0
                    {
                        if let Ok(text) = std::str::from_utf8(&buf[..read_len as usize]) {
                            if let Ok(cmd) = serde_json::from_str::<DaemonCommand>(text.trim()) {
                                let resp = handle_ipc_command(&state, cmd);
                                if let Ok(mut out) = serde_json::to_string(&resp) {
                                    out.push('\n');
                                    let mut written: u32 = 0;
                                    let _ = WriteFile(
                                        pipe,
                                        out.as_ptr(),
                                        out.len() as u32,
                                        &mut written,
                                        std::ptr::null_mut(),
                                    );
                                    let _ = FlushFileBuffers(pipe);
                                }
                            }
                        }
                    }
                    let _ = DisconnectNamedPipe(pipe);
                }
                CloseHandle(pipe);
            }
        });
}

fn spawn_night_light_watcher(state: Arc<DaemonState>) {
    let _ = thread::Builder::new()
        .name("night-light-reg-watch".into())
        .spawn(move || unsafe {
            let subkey = utf16_z(
                "Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.bluelightreductionsettings",
            );
            let mut hkey: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_NOTIFY, &mut hkey) != 0
                || hkey.is_null()
            {
                return;
            }
            let reg_ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            let stop_ev = state.nl_stop_event.load(Ordering::Acquire) as *mut c_void;
            if reg_ev.is_null() || stop_ev.is_null() {
                if !reg_ev.is_null() {
                    CloseHandle(reg_ev);
                }
                RegCloseKey(hkey);
                return;
            }

            while !state.shutting_down.load(Ordering::Relaxed) {
                if RegNotifyChangeKeyValue(hkey, 1, REG_NOTIFY_CHANGE_LAST_SET, reg_ev, 1) != 0 {
                    break;
                }
                let handles = [stop_ev, reg_ev];
                let wait = WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE);
                if wait == WAIT_OBJECT_0 {
                    break;
                }
                // Registry changed: Night Light state updated by Windows
            }

            CloseHandle(reg_ev);
            RegCloseKey(hkey);
        });
}

static TRAY_MENU_OPEN: AtomicBool = AtomicBool::new(false);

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

    let open_lbl = utf16_z("Apri Monitor Manager");
    AppendMenuW(menu, MF_STRING, IDM_OPEN_UI as usize, open_lbl.as_ptr());

    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let exit_lbl = utf16_z("Esci");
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

    execute_menu_cmd(cmd as u32, state);
}

fn execute_menu_cmd(cmd: u32, state: &DaemonState) {
    match cmd {
        IDM_OPEN_UI => launch_or_wake_ui(),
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
                });
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam as u32 == PBT_APMRESUMEAUTOMATIC {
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
                    });
                }
            }
            1
        }
        WM_APP_SHUTDOWN => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn run_daemon() {
    unsafe {
        let mutex_name = utf16_z(DAEMON_MUTEX_NAME);
        let mutex_handle = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if !mutex_handle.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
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
            });
        }

        let perf = Arc::new(PerfOverlayEngine::spawn());
        perf.update_config(perf_cfg_init.clone());

        let nl_stop = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let msg_hwnd = Arc::new(AtomicIsize::new(0));

        let settings_arc = Arc::new(Mutex::new(settings));
        let dwc_arc = Arc::new(Mutex::new(dwc.clone()));
        let perf_cfg_arc = Arc::new(Mutex::new(perf_cfg_init));

        let hotkey_state_holder: Arc<Mutex<Option<Arc<DaemonState>>>> = Arc::new(Mutex::new(None));
        let hk_holder_cb = Arc::clone(&hotkey_state_holder);
        let hotkeys = GlobalHotkeyService::spawn(move |action| {
            if let Ok(g) = hk_holder_cb.lock() {
                if let Some(ref st) = *g {
                    handle_hotkey_action(st, &action);
                }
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
            nl_stop_event: Arc::new(AtomicIsize::new(nl_stop as isize)),
        });
        *hotkey_state_holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&state));
        *GLOBAL_DAEMON_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&state));

        spawn_pipe_server(Arc::clone(&state));
        spawn_night_light_watcher(Arc::clone(&state));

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
        msg_hwnd.store(hwnd as isize, Ordering::Release);

        // Register Native Win32 Tray Icon using embedded PE icon resource (ID 1)
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = LoadIconW(hinst, 1usize as *const u16);
        let tip = utf16_z("Monitor Manager v2.01");
        for (dst, src) in nid.szTip.iter_mut().zip(tip.iter()) {
            *dst = *src;
        }
        Shell_NotifyIconW(NIM_ADD, &nid);

        trim_process_working_set();

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Shell_NotifyIconW(NIM_DELETE, &nid);
        *GLOBAL_DAEMON_STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if !nl_stop.is_null() {
            CloseHandle(nl_stop);
        }
        if !mutex_handle.is_null() {
            CloseHandle(mutex_handle);
        }
    }
}
