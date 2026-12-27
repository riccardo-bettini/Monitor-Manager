#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod aoc_vcp;
mod asus_laptop;
mod asus_vcp;
mod automation;
mod capabilities_cache;
mod daemon;
mod ddc;
mod ipc;
mod monitor_profiles;
mod pending_edits;
mod perf_overlay;
mod presets;
mod sensors;
mod settings;
mod updater;
mod win_display;
mod win_system;
mod wmi_brightness;

slint::include_modules!();

use aoc_vcp::{vcp as aocvcp, AocAdvancedSlot, AocConfig, AocProfile};
use asus_vcp::{vcp as avcp, DisplayProfileSnapshot, DwcConfig, GameVisualMode};
use ddc::{DdcEngine, MonitorInfo};
use raw_window_handle::HasWindowHandle;
use settings::{AppSettings, PerfOverlayConfig};
use win_display::SoftwareLutSettings;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::env;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use updater::APP_VERSION;

static MONITOR_BRIGHT_PRESETS: OnceLock<Mutex<std::collections::HashMap<String, [u8; 4]>>> =
    OnceLock::new();

fn presets_vec_to_arr(v: &[u8]) -> [u8; 4] {
    [
        v.first().copied().unwrap_or(100),
        v.get(1).copied().unwrap_or(65),
        v.get(2).copied().unwrap_or(35),
        v.get(3).copied().unwrap_or(15),
    ]
}

fn get_monitor_brightness_presets(name: &str) -> [i32; 4] {
    if let Some(lock) = MONITOR_BRIGHT_PRESETS.get() {
        if let Ok(map) = lock.lock() {
            if let Some(arr) = map.get(name) {
                return [arr[0] as i32, arr[1] as i32, arr[2] as i32, arr[3] as i32];
            }
        }
    }
    [100, 65, 35, 15]
}

#[derive(Clone)]
struct IpcHotkeyProxy;

impl IpcHotkeyProxy {
    fn update_bindings(&self, enabled: bool, bindings: Vec<automation::HotkeyBinding>) {
        let _ = ipc::send_daemon_command(&ipc::DaemonCommand::UpdateHotkeys { enabled, bindings });
    }
}

/// Rilascia immediatamente le pagine di memoria non necessarie al sistema operativo Windows
/// portando il consumo RAM in System Tray a ~2-6 MB durante il gaming.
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

fn get_slint_hwnd(ui: &AppWindow) -> Option<windows_sys::Win32::Foundation::HWND> {
    if let Ok(handle) = ui.window().window_handle().window_handle() {
        if let raw_window_handle::RawWindowHandle::Win32(win32) = handle.as_raw() {
            return Some(win32.hwnd.get() as windows_sys::Win32::Foundation::HWND);
        }
    }
    get_window_hwnd_fallback()
}

fn get_window_hwnd_fallback() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowTextW, GetWindowThreadProcessId, GW_OWNER,
    };

    let my_pid = std::process::id();

    unsafe extern "system" fn find_hwnd_cb(hwnd: HWND, lparam: isize) -> i32 {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let my_pid = *(lparam as *const u32);
        if pid == my_pid && GetWindow(hwnd, GW_OWNER).is_null() {
            let mut title_buf = [0u16; 64];
            let len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            if len > 0 {
                let title = String::from_utf16_lossy(&title_buf[..len as usize]);
                if title == "Monitor Manager" {
                    let target_ptr = (lparam as *mut usize).add(1) as *mut HWND;
                    *target_ptr = hwnd;
                    return 0;
                }
            }
        }
        1
    }

    let mut state: [usize; 2] = [my_pid as usize, 0];
    unsafe {
        EnumWindows(Some(find_hwnd_cb), state.as_mut_ptr() as isize);
        let found = state[1] as HWND;
        if !found.is_null() {
            Some(found)
        } else {
            None
        }
    }
}

static IS_SIZING_OR_MOVING: AtomicBool = AtomicBool::new(false);
static IS_MOVING_ONLY: AtomicBool = AtomicBool::new(false);
static PENDING_MOVE_START: AtomicBool = AtomicBool::new(false);
static NEEDS_REPAINT_AFTER_MOVE: AtomicBool = AtomicBool::new(false);
static RAW_INPUT_DISABLED: AtomicBool = AtomicBool::new(false);
static WINDOW_VISIBLE_GLOBAL: AtomicBool = AtomicBool::new(true);

thread_local! {
    static PENDING_UI_MONITOR_PUSH: RefCell<Option<(slint::Weak<AppWindow>, Vec<MonitorInfo>, bool)>> =
        const { RefCell::new(None) };
}

fn flush_pending_ui_monitor_push() {
    let pending = PENDING_UI_MONITOR_PUSH.with(|cell| cell.borrow_mut().take());
    if let Some((ui_weak, list, vcps_probing)) = pending {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = ui_weak.upgrade() {
                push_monitors_to_ui(&u, &list, vcps_probing);
            }
        });
    }
}

fn disable_unused_raw_input() {
    if RAW_INPUT_DISABLED.swap(true, Ordering::AcqRel) {
        return;
    }
    #[repr(C)]
    struct RawInputDevice {
        usage_page: u16,
        usage: u16,
        flags: u32,
        hwnd_target: windows_sys::Win32::Foundation::HWND,
    }
    #[link(name = "user32")]
    extern "system" {
        fn RegisterRawInputDevices(
            devices: *const RawInputDevice,
            num_devices: u32,
            cb_size: u32,
        ) -> i32;
    }
    const RIDEV_REMOVE: u32 = 0x0000_0001;
    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
    const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
    let devices = [
        RawInputDevice {
            usage_page: HID_USAGE_PAGE_GENERIC,
            usage: HID_USAGE_GENERIC_MOUSE,
            flags: RIDEV_REMOVE,
            hwnd_target: std::ptr::null_mut(),
        },
        RawInputDevice {
            usage_page: HID_USAGE_PAGE_GENERIC,
            usage: HID_USAGE_GENERIC_KEYBOARD,
            flags: RIDEV_REMOVE,
            hwnd_target: std::ptr::null_mut(),
        },
    ];
    unsafe {
        let _ = RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            std::mem::size_of::<RawInputDevice>() as u32,
        );
    }
}

/// Applica gli attributi nativi leggeri della finestra Windows (angoli arrotondati e Dark Mode DWM)
/// mantenendo la finestra completamente opaca per la massima fluiditÃ  e minimo uso GPU/DWM.
fn apply_native_window_chrome(hwnd_opt: Option<windows_sys::Win32::Foundation::HWND>) {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};

    let Some(hwnd) = hwnd_opt.or_else(get_window_hwnd_fallback) else {
        return;
    };

    unsafe {
        // 1. Angoli arrotondati nativi Windows 11 (DWMWCP_ROUND = 2)
        let corner_pref: u32 = 2;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner_pref as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );

        // 2. Dark Mode DWM (DWMWA_USE_IMMERSIVE_DARK_MODE = 20) per bordo/ombra coerenti col tema scuro
        let dark_mode: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            20,
            &dark_mode as *const _ as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

const FIXED_WINDOW_LOGICAL_W: f32 = 1220.0;
const FIXED_WINDOW_LOGICAL_H: f32 = 760.0;

/// Calcola la dimensione fisica bloccata della finestra principale (1220x760 logici),
/// adattandola automaticamente se l'area utile dello schermo (es. portatile o scaling 150%) Ã¨ piÃ¹ piccola.
fn compute_clamped_fixed_window_size(dpi: u32, work_w: i32, work_h: i32) -> (i32, i32) {
    let scale = (dpi.max(96) as f32) / 96.0;
    let target_w = (FIXED_WINDOW_LOGICAL_W * scale).round() as i32;
    let target_h = (FIXED_WINDOW_LOGICAL_H * scale).round() as i32;
    let margin = (16.0 * scale).round() as i32;
    let max_w = (work_w - margin).max(640);
    let max_h = (work_h - margin).max(480);
    (target_w.min(max_w), target_h.min(max_h))
}

fn apply_fixed_window_size_and_lock(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GetWindowRect, SetWindowLongPtrW, SetWindowPos, GWL_STYLE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER, WS_MAXIMIZEBOX, WS_THICKFRAME,
    };

    unsafe {
        // Rimuove WS_THICKFRAME e WS_MAXIMIZEBOX: disabilita resize, Aero Snap e Win+Su
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let new_style = style & !((WS_THICKFRAME | WS_MAXIMIZEBOX) as isize);
        if new_style != style {
            let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);
        }

        let dpi = GetDpiForWindow(hwnd).max(96);
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let (wl, wt, wr, wb) = if !hmon.is_null() && GetMonitorInfoW(hmon, &mut mi) != 0 {
            (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom)
        } else {
            (0, 0, 1920, 1040)
        };

        let (phys_w, phys_h) = compute_clamped_fixed_window_size(dpi, wr - wl, wb - wt);

        let mut cur = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let (x, y) = if GetWindowRect(hwnd, &mut cur) != 0 {
            let max_x = (wr - phys_w).max(wl);
            let max_y = (wb - phys_h).max(wt);
            (cur.left.clamp(wl, max_x), cur.top.clamp(wt, max_y))
        } else {
            (wl + ((wr - wl - phys_w) / 2).max(0), wt + ((wb - wt - phys_h) / 2).max(0))
        };

        let _ = SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            phys_w,
            phys_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

#[cfg(test)]
fn hit_test_resize_border(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    edge: i32,
    corner: i32,
) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    };

    if x < left || x >= right || y < top || y >= bottom {
        return None;
    }

    let on_left_edge = x < left + edge;
    let on_right_edge = x >= right - edge;
    let on_top_edge = y < top + edge;
    let on_bottom_edge = y >= bottom - edge;

    if (x < left + corner && on_top_edge) || (y < top + corner && on_left_edge) {
        return Some(HTTOPLEFT);
    }
    if (x >= right - corner && on_top_edge) || (y < top + corner && on_right_edge) {
        return Some(HTTOPRIGHT);
    }
    if (x < left + corner && on_bottom_edge) || (y >= bottom - corner && on_left_edge) {
        return Some(HTBOTTOMLEFT);
    }
    if (x >= right - corner && on_bottom_edge) || (y >= bottom - corner && on_right_edge) {
        return Some(HTBOTTOMRIGHT);
    }

    if on_left_edge {
        return Some(HTLEFT);
    }
    if on_right_edge {
        return Some(HTRIGHT);
    }
    if on_top_edge {
        return Some(HTTOP);
    }
    if on_bottom_edge {
        return Some(HTBOTTOM);
    }
    None
}

fn is_pure_move_windowpos_flags(flags: u32) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOSIZE, SWP_SHOWWINDOW,
    };
    (flags & SWP_NOSIZE) != 0 && (flags & (SWP_SHOWWINDOW | SWP_HIDEWINDOW | SWP_FRAMECHANGED)) == 0
}

fn is_corrupt_winit_nclbutton_lparam(lparam: isize) -> bool {
    ((lparam as usize as u64) >> 32) != 0
}

fn install_borderless_resize_subclass(hwnd: windows_sys::Win32::Foundation::HWND) {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, ValidateRect};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GetCursorPos, GetWindowLongPtrW, GetWindowRect,
        GetWindowThreadProcessId, SetWindowLongPtrW, GWLP_WNDPROC, HTCAPTION, SC_MAXIMIZE,
        SC_MOVE, SC_SIZE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WINDOWPOS, WM_DPICHANGED,
        WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_MOVE, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
        WM_PAINT, WM_SIZE, WM_SIZING, WM_SYSCOMMAND, WM_WINDOWPOSCHANGED, WM_WINDOWPOSCHANGING,
        WNDPROC,
    };

    static PREV_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn resize_wnd_proc(
        hwnd: windows_sys::Win32::Foundation::HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let prev = PREV_WNDPROC.load(Ordering::Acquire);
        let prev_proc: WNDPROC = if prev != 0 {
            Some(std::mem::transmute::<
                isize,
                unsafe extern "system" fn(
                    windows_sys::Win32::Foundation::HWND,
                    u32,
                    WPARAM,
                    LPARAM,
                ) -> LRESULT,
            >(prev))
        } else {
            None
        };

        if msg == WM_NCLBUTTONDOWN {
            if wparam == HTCAPTION as WPARAM {
                PENDING_MOVE_START.store(true, Ordering::Release);
            } else {
                PENDING_MOVE_START.store(false, Ordering::Release);
            }
            let fixed_lparam = if is_corrupt_winit_nclbutton_lparam(lparam) {
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut pt) != 0 {
                    (((pt.x as i16 as u16) as u32) | (((pt.y as i16 as u16) as u32) << 16))
                        as LPARAM
                } else {
                    lparam
                }
            } else {
                lparam
            };
            return if let Some(f) = prev_proc {
                CallWindowProcW(Some(f), hwnd, msg, wparam, fixed_lparam)
            } else {
                DefWindowProcW(hwnd, msg, wparam, fixed_lparam)
            };
        }

        if msg == WM_NCLBUTTONDBLCLK {
            // Blocca il doppio click sulla barra del titolo (nessuna massimizzazione)
            return 0;
        }

        if msg == WM_SYSCOMMAND {
            let cmd = (wparam & 0xFFF0) as u32;
            if cmd == SC_MAXIMIZE || cmd == SC_SIZE {
                return 0;
            }
            if cmd == SC_MOVE {
                PENDING_MOVE_START.store(true, Ordering::Release);
            }
        } else if msg == WM_ENTERSIZEMOVE {
            IS_SIZING_OR_MOVING.store(true, Ordering::Release);
            IS_MOVING_ONLY.store(
                PENDING_MOVE_START.swap(false, Ordering::AcqRel),
                Ordering::Release,
            );
            NEEDS_REPAINT_AFTER_MOVE.store(false, Ordering::Release);
        } else if msg == WM_DPICHANGED {
            IS_MOVING_ONLY.store(false, Ordering::Release);
            let ret = if let Some(f) = prev_proc {
                CallWindowProcW(Some(f), hwnd, msg, wparam, lparam)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            };
            apply_fixed_window_size_and_lock(hwnd);
            return ret;
        } else if msg == WM_SIZING || msg == WM_SIZE {
            IS_MOVING_ONLY.store(false, Ordering::Release);
            if msg == WM_SIZE {
                // SIZE_MINIMIZED == 1 -> finestra minimizzata; SIZE_RESTORED(0)/SIZE_MAXIMIZED(2) -> visibile!
                WINDOW_VISIBLE_GLOBAL.store(wparam != 1, Ordering::Release);
            }
        } else if msg == windows_sys::Win32::UI::WindowsAndMessaging::WM_SHOWWINDOW {
            WINDOW_VISIBLE_GLOBAL.store(wparam != 0, Ordering::Release);
        } else if (msg == WM_WINDOWPOSCHANGING || msg == WM_WINDOWPOSCHANGED)
            && IS_SIZING_OR_MOVING.load(Ordering::Acquire)
        {
            if lparam != 0 {
                let wp = &*(lparam as *const WINDOWPOS);
                if is_pure_move_windowpos_flags(wp.flags) {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
            }
        } else if msg == WM_MOVE && IS_SIZING_OR_MOVING.load(Ordering::Acquire) {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        } else if msg == WM_PAINT && IS_MOVING_ONLY.load(Ordering::Acquire) {
            let _ = ValidateRect(hwnd, std::ptr::null());
            NEEDS_REPAINT_AFTER_MOVE.store(true, Ordering::Release);
            return 0;
        } else if msg == WM_EXITSIZEMOVE {
            IS_SIZING_OR_MOVING.store(false, Ordering::Release);
            IS_MOVING_ONLY.store(false, Ordering::Release);
            PENDING_MOVE_START.store(false, Ordering::Release);
            let ret = if let Some(f) = prev_proc {
                CallWindowProcW(Some(f), hwnd, msg, wparam, lparam)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            };
            // Sincronizza winit/Slint una sola volta con la posizione finale reale al termine del drag
            if let Some(f) = prev_proc {
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(hwnd, &mut rect) != 0 {
                    let wp = WINDOWPOS {
                        hwnd,
                        hwndInsertAfter: std::ptr::null_mut(),
                        x: rect.left,
                        y: rect.top,
                        cx: rect.right - rect.left,
                        cy: rect.bottom - rect.top,
                        flags: SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    };
                    let _ = CallWindowProcW(
                        Some(f),
                        hwnd,
                        WM_WINDOWPOSCHANGED,
                        0,
                        &wp as *const WINDOWPOS as LPARAM,
                    );
                }
            }
            if NEEDS_REPAINT_AFTER_MOVE.swap(false, Ordering::AcqRel) {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            flush_pending_ui_monitor_push();
            return ret;
        }

        if let Some(f) = prev_proc {
            CallWindowProcW(Some(f), hwnd, msg, wparam, lparam)
        } else {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }

    let hwnd_val = hwnd as isize;
    if hwnd_val == 0 {
        return;
    }

    unsafe {
        if GetWindowThreadProcessId(hwnd, std::ptr::null_mut()) != GetCurrentThreadId() {
            return;
        }
        let wnd_proc_ptr = resize_wnd_proc as *const () as isize;
        let current_proc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if current_proc != 0 && current_proc != wnd_proc_ptr {
            PREV_WNDPROC.store(current_proc, Ordering::Release);
            let _ = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, wnd_proc_ptr);
            SUBCLASSED_HWND.store(hwnd_val, Ordering::Release);
        } else if current_proc == wnd_proc_ptr
            && SUBCLASSED_HWND.load(Ordering::Acquire) != hwnd_val
        {
            SUBCLASSED_HWND.store(hwnd_val, Ordering::Release);
        }
    }
}

fn apply_native_window_setup(ui: &AppWindow) -> bool {
    if let Some(hwnd) = get_slint_hwnd(ui) {
        disable_unused_raw_input();
        install_borderless_resize_subclass(hwnd);
        apply_fixed_window_size_and_lock(hwnd);
        apply_native_window_chrome(Some(hwnd));
        true
    } else {
        false
    }
}

fn schedule_native_window_setup(ui_weak: slint::Weak<AppWindow>, attempts_left: u8) {
    slint::Timer::single_shot(std::time::Duration::from_millis(20), move || {
        if let Some(u) = ui_weak.upgrade() {
            if !apply_native_window_setup(&u) && attempts_left > 1 {
                schedule_native_window_setup(ui_weak, attempts_left - 1);
            }
        }
    });
}

fn show_and_focus_window(ui: &AppWindow) {
    let _ = ui.show();
    if let Some(hwnd) = get_slint_hwnd(ui) {
        disable_unused_raw_input();
        install_borderless_resize_subclass(hwnd);
        apply_fixed_window_size_and_lock(hwnd);
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        unsafe {
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        apply_native_window_chrome(Some(hwnd));
    } else {
        let uw = ui.as_weak();
        let _ = slint::invoke_from_event_loop(move || {
            schedule_native_window_setup(uw, 50);
        });
    }
}

fn utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn perform_uninstall() {
    use std::fs;
    use std::path::PathBuf;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
        KEY_ALL_ACCESS,
    };

    if let Ok(userprofile) = env::var("USERPROFILE") {
        let desktop_lnk = PathBuf::from(&userprofile)
            .join("Desktop")
            .join("Monitor Manager.lnk");
        let _ = fs::remove_file(desktop_lnk);
    }
    if let Ok(appdata) = env::var("APPDATA") {
        let start_lnk = PathBuf::from(&appdata)
            .join("Microsoft\\Windows\\Start Menu\\Programs")
            .join("Monitor Manager.lnk");
        let _ = fs::remove_file(start_lnk);
    }

    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let run_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
            .encode_utf16()
            .collect();
        if RegOpenKeyExW(HKEY_CURRENT_USER, run_key.as_ptr(), 0, KEY_ALL_ACCESS, &mut hkey) == 0 {
            let val: Vec<u16> = "MonitorManager\0".encode_utf16().collect();
            let _ = RegDeleteValueW(hkey, val.as_ptr());
            let _ = RegCloseKey(hkey);
        }

        let uninst_parent: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\0"
            .encode_utf16()
            .collect();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            uninst_parent.as_ptr(),
            0,
            KEY_ALL_ACCESS,
            &mut hkey,
        ) == 0
        {
            let child: Vec<u16> = "MonitorManager\0".encode_utf16().collect();
            let _ = RegDeleteTreeW(hkey, child.as_ptr());
            let _ = RegCloseKey(hkey);
        }
    }

    // Chiusura ordinata del daemon in background prima di rimuovere i binari
    let _ = ipc::send_daemon_command(&ipc::DaemonCommand::ShutdownDaemon);
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
    while std::time::Instant::now() < wait_deadline && ipc::is_daemon_running() {
        std::thread::sleep(std::time::Duration::from_millis(40));
    }

    if let Ok(exe) = env::current_exe() {
        use std::os::windows::process::CommandExt;
        let my_pid = std::process::id();
        let filter = format!("PID ne {}", my_pid);
        let _ = std::process::Command::new("taskkill")
            .creation_flags(0x0800_0000)
            .args(["/F", "/FI", &filter, "/IM", "monitor-manager.exe"])
            .output();

        if let Some(dir) = exe.parent() {
            let expected_dir = env::var("LOCALAPPDATA")
                .map(|la| PathBuf::from(la).join("Programs").join("Monitor Manager"))
                .ok();
            let is_dedicated_install_dir = expected_dir
                .as_ref()
                .is_some_and(|exp| dir.to_string_lossy().eq_ignore_ascii_case(&exp.to_string_lossy()));

            // Usa variabili d'ambiente con delayed expansion (/V:ON) per evitare
            // qualsiasi shell/command injection da caratteri speciali nel percorso (&, %, ^, |).
            let safe_path_str = |p: &std::path::Path| -> Option<String> {
                let s = p.to_string_lossy().into_owned();
                if s.is_empty() || s.chars().any(|c| c.is_control() || c == '"') {
                    None
                } else {
                    Some(s)
                }
            };

            if is_dedicated_install_dir {
                if let Some(dir_s) = safe_path_str(dir) {
                    let _ = std::process::Command::new("cmd")
                        .creation_flags(0x0800_0000)
                        .env("MM_UNINSTALL_DIR", dir_s)
                        .args([
                            "/V:ON",
                            "/C",
                            "ping 127.0.0.1 -n 2 > nul & rmdir /s /q \"!MM_UNINSTALL_DIR!\"",
                        ])
                        .spawn();
                }
            } else {
                let ico = dir.join("MonitorManager.ico");
                if let (Some(exe_s), Some(ico_s)) = (safe_path_str(&exe), safe_path_str(&ico)) {
                    let _ = std::process::Command::new("cmd")
                        .creation_flags(0x0800_0000)
                        .env("MM_UNINSTALL_EXE", exe_s)
                        .env("MM_UNINSTALL_ICO", ico_s)
                        .args([
                            "/V:ON",
                            "/C",
                            "ping 127.0.0.1 -n 2 > nul & del /f /q \"!MM_UNINSTALL_EXE!\" \"!MM_UNINSTALL_ICO!\"",
                        ])
                        .spawn();
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PendingUpdateMeta {
    download_url: Option<String>,
    html_url: String,
    download_size: u64,
    expected_sha256: Option<String>,
}

fn open_trusted_release_url(url: &str) {
    if !updater::is_allowed_release_page_url(url) {
        return;
    }
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn to_ui_monitor(m: &MonitorInfo, vcps_probing: bool) -> UiMonitor {
    let available_hz_vec: Vec<i32> = m
        .os_info
        .available_refresh_rates
        .iter()
        .map(|&h| h as i32)
        .collect();
    let discovered_vec: Vec<UiDiscoveredVcp> = m
        .discovered_vcps
        .iter()
        .map(|dv| {
            let opts: Vec<UiVcpOption> = dv
                .options
                .iter()
                .map(|o| UiVcpOption {
                    value: o.value as i32,
                    label: SharedString::from(o.label.as_str()),
                })
                .collect();
            UiDiscoveredVcp {
                code: dv.code as i32,
                hex_code: SharedString::from(format!("0x{:02X}", dv.code)),
                name_it: SharedString::from(dv.name_it.as_str()),
                name_en: SharedString::from(dv.name_en.as_str()),
                category: SharedString::from(dv.category.as_str()),
                is_continuous: dv.is_continuous,
                current: dv.current as i32,
                max: dv.max.max(1) as i32,
                is_read_only: dv.is_read_only,
                is_critical: dv.is_critical,
                dirty: false,
                options: ModelRc::from(Rc::new(VecModel::from(opts))),
            }
        })
        .collect();

    let [bp1, bp2, bp3, bp4] = get_monitor_brightness_presets(&m.name);
    UiMonitor {
        id: m.id as i32,
        name: SharedString::from(m.name.as_str()),
        brand: SharedString::from(m.brand.as_str()),
        resolution: SharedString::from(m.resolution.as_str()),
        is_primary: m.is_primary,
        ddc_supported: m.ddc_supported,
        is_internal_wmi: m.is_internal_wmi,
        brightness: m.brightness.current as i32,
        brightness_max: m.brightness.max.max(1) as i32,
        brightness_sup: m.brightness.supported,
        contrast: m.contrast.current as i32,
        contrast_max: m.contrast.max.max(1) as i32,
        contrast_sup: m.contrast.supported,
        sharpness: m.sharpness.current as i32,
        sharpness_max: m.sharpness.max.max(1) as i32,
        sharpness_sup: m.sharpness.supported,
        saturation: m.saturation.current as i32,
        saturation_max: m.saturation.max.max(1) as i32,
        saturation_sup: m.saturation.supported,
        red_gain: m.red_gain.current as i32,
        green_gain: m.green_gain.current as i32,
        blue_gain: m.blue_gain.current as i32,
        rgb_sup: m.red_gain.supported || m.green_gain.supported || m.blue_gain.supported,
        color_temp: m.color_temp.current as i32,
        color_temp_sup: m.color_temp.supported,
        volume: m.volume.current as i32,
        volume_sup: m.volume.supported,
        input_source: m.input_source.current as i32,
        input_sup: m.input_source.supported,
        current_hz: m.os_info.current_refresh_rate as i32,
        available_hz: ModelRc::from(Rc::new(VecModel::from(available_hz_vec))),
        hdr_supported: m.os_info.hdr_supported,
        hdr_enabled: m.os_info.hdr_enabled,
        mccs_version: SharedString::from(m.mccs_version.as_str()),
        vcps_probing: vcps_probing && m.ddc_supported && !m.is_internal_wmi,
        discovered_vcps: ModelRc::from(Rc::new(VecModel::from(discovered_vec))),
        sw_lut_enabled: m.software_lut.enabled,
        sw_gamma: m.software_lut.gamma_pct,
        sw_warmth: m.software_lut.warmth,
        sw_contrast: m.software_lut.contrast_pct,
        sw_red: m.software_lut.red_pct,
        sw_green: m.software_lut.green_pct,
        sw_blue: m.software_lut.blue_pct,
        is_asus: m.asus.is_asus,
        is_oled: m.asus.is_oled_panel,
        dual_mode_sup: m.asus.dual_mode_supported,
        gamevisual_sup: m.asus.gamevisual_supported,
        gamevisual_mode: m.asus.gamevisual_mode,
        variable_od: m.asus.variable_od as i32,
        variable_od_max: m.asus.variable_od_max as i32,
        variable_od_sup: m.asus.variable_od_supported,
        blue_light: m.asus.blue_light_filter as i32,
        blue_light_max: m.asus.blue_light_max as i32,
        blue_light_sup: m.asus.blue_light_supported,
        vivid_pixel: m.asus.vivid_pixel as i32,
        vivid_pixel_max: m.asus.vivid_pixel_max as i32,
        vivid_pixel_sup: m.asus.vivid_pixel_supported,
        elmb: m.asus.elmb as i32,
        elmb_max: m.asus.elmb_max as i32,
        elmb_sup: m.asus.elmb_supported,
        oled_flicker: m.asus.oled_anti_flicker as i32,
        oled_flicker_max: m.asus.oled_anti_flicker_max as i32,
        shadow_boost: m.asus.shadow_boost as i32,
        shadow_boost_max: m.asus.shadow_boost_max as i32,
        shadow_boost_sup: m.asus.shadow_boost_supported,
        dynamic_shadow_boost: m.asus.dynamic_shadow_boost,
        dynamic_shadow_boost_sup: m.asus.dynamic_shadow_boost_supported,
        frame_rate_boost: m.asus.frame_rate_boost,
        vrr_enabled: m.asus.vrr_enabled,
        vrr_sup: m.asus.vrr_supported,
        aspect_control: {
            if m.asus.aspect_control_supported {
                m.asus.aspect_control as i32
            } else if m.aoc.is_aoc && !m.aoc.image_ratio_options.is_empty() {
                m.aoc.image_ratio as i32
            } else if let Some(v) = m.discovered_vcps.iter().find(|v| v.code == 0x86) {
                v.current as i32
            } else {
                m.asus.aspect_control as i32
            }
        },
        aspect_control_sup: m.asus.aspect_control_supported
            || !m.aoc.image_ratio_options.is_empty()
            || m.discovered_vcps.iter().any(|v| v.code == 0x86),
        aspect_control_options: {
            let opts: Vec<UiVcpOption> = if !m.asus.aspect_control_options.is_empty() {
                m.asus
                    .aspect_control_options
                    .iter()
                    .map(|o| UiVcpOption {
                        value: o.value as i32,
                        label: SharedString::from(o.label.as_str()),
                    })
                    .collect()
            } else if !m.aoc.image_ratio_options.is_empty() {
                m.aoc
                    .image_ratio_options
                    .iter()
                    .map(|o| UiVcpOption {
                        value: o.value as i32,
                        label: SharedString::from(o.label.as_str()),
                    })
                    .collect()
            } else if let Some(v) = m.discovered_vcps.iter().find(|v| v.code == 0x86) {
                v.options
                    .iter()
                    .map(|o| UiVcpOption {
                        value: o.value as i32,
                        label: SharedString::from(o.label.as_str()),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            ModelRc::from(Rc::new(VecModel::from(opts)))
        },
        color_space: m.asus.color_space as i32,
        color_space_sup: m.asus.color_space_supported,
        crosshair_style: m.asus.crosshair_style as i32,
        timer_preset: m.asus.timer_preset as i32,
        fps_counter: m.asus.fps_counter_mode != 0,
        alignment_grid: m.asus.alignment_enabled,
        caps_raw: SharedString::from(m.asus.caps_raw.as_str()),
        mpu_ver: SharedString::from(m.asus.mpu_ver.as_str()),
        is_aoc: m.aoc.is_aoc,
        serial_number: SharedString::from(m.serial_number.as_str()),
        model_desc: SharedString::from(m.aoc.model_desc.as_str()),
        orientation_deg: m.os_info.orientation_deg as i32,
        current_mode_label: SharedString::from(if m.os_info.current_width > 0 && m.os_info.current_height > 0 && m.os_info.current_refresh_rate > 0 {
            format!("{}x{}-{}HZ", m.os_info.current_width, m.os_info.current_height, m.os_info.current_refresh_rate)
        } else {
            m.resolution.clone()
        }),
        available_modes: ModelRc::from(Rc::new(VecModel::from(
            m.os_info
                .available_modes
                .iter()
                .map(|dm| UiDisplayMode {
                    width: dm.width as i32,
                    height: dm.height as i32,
                    hz: dm.hz as i32,
                    label: SharedString::from(dm.label.as_str()),
                })
                .collect::<Vec<_>>(),
        ))),
        aoc_game_mode: m.aoc.game_mode,
        aoc_game_mode_hw: m.aoc.game_mode_hw,
        aoc_shadow_control: m.aoc.shadow_control,
        aoc_shadow_hw: m.aoc.shadow_control_hw,
        aoc_game_color: m.aoc.game_color,
        aoc_game_color_hw: m.aoc.game_color_hw,
        aoc_dcb_mode: m.aoc.dcb_mode,
        aoc_dcb_hw: m.aoc.dcb_hw,
        aoc_overdrive: m.aoc.overdrive,
        aoc_overdrive_hw: m.aoc.overdrive_hw,
        aoc_gamma_mode: m.aoc.gamma_mode,
        aoc_gamma_hw: m.aoc.gamma_hw,
        aoc_low_blue: m.aoc.low_blue_mode,
        aoc_low_blue_hw: m.aoc.low_blue_hw,
        aoc_eco_mode: m.aoc.eco_mode,
        aoc_eco_hw: m.aoc.eco_hw,
        aoc_dcr: m.aoc.dcr_enabled,
        aoc_dcr_hw: m.aoc.dcr_hw,
        aoc_frame_counter_pos: m.aoc.frame_counter_pos,
        aoc_frame_counter_hw: m.aoc.frame_counter_hw,
        aoc_dial_point: m.aoc.dial_point_enabled,
        aoc_dial_point_hw: m.aoc.dial_point_hw,
        aoc_audio_mute: m.aoc.audio_mute,
        aoc_image_ratio: m.aoc.image_ratio as i32,
        aoc_image_ratio_options: ModelRc::from(Rc::new(VecModel::from(
            m.aoc
                .image_ratio_options
                .iter()
                .map(|o| UiVcpOption {
                    value: o.value as i32,
                    label: SharedString::from(o.label.as_str()),
                })
                .collect::<Vec<_>>(),
        ))),
        aoc_input_options: ModelRc::from(Rc::new(VecModel::from(
            m.aoc
                .input_options
                .iter()
                .map(|o| UiVcpOption {
                    value: o.value as i32,
                    label: SharedString::from(o.label.as_str()),
                })
                .collect::<Vec<_>>(),
        ))),
        aoc_color_options: ModelRc::from(Rc::new(VecModel::from(
            m.aoc
                .color_temp_options
                .iter()
                .map(|o| UiVcpOption {
                    value: o.value as i32,
                    label: SharedString::from(o.label.as_str()),
                })
                .collect::<Vec<_>>(),
        ))),
        aoc_dsub_avail: m.aoc.dsub_available,
        aoc_usb_charge_sup: m.aoc.usb_charge_supported,
        aoc_light_fx_sup: m.aoc.light_fx_supported,
        dpi_scale_pct: m.os_info.dpi_scale_pct.max(100) as i32,
        available_dpi_scales: ModelRc::from(Rc::new(VecModel::from(
            m.os_info
                .available_dpi_scales
                .iter()
                .map(|&p| p as i32)
                .collect::<Vec<_>>(),
        ))),
        uniform_brightness: m.asus.uniform_brightness,
        uniform_brightness_sup: m.asus.uniform_brightness_supported,
        input_options: ModelRc::from(Rc::new(VecModel::from(
            (if m.aoc.is_aoc {
                &m.aoc.input_options
            } else {
                &m.asus.input_options
            })
            .iter()
            .map(|o| UiVcpOption {
                value: o.value as i32,
                label: SharedString::from(o.label.as_str()),
            })
            .collect::<Vec<_>>(),
        ))),
        bright_preset_1: bp1,
        bright_preset_2: bp2,
        bright_preset_3: bp3,
        bright_preset_4: bp4,
        adapter_name: "".into(),
        active_signal_res: "".into(),
        bit_depth: "8 bit".into(),
        color_format: "RGB".into(),
        win_color_space: if m.os_info.hdr_enabled {
            "HDR (High Dynamic Range)".into()
        } else {
            "SDR (Standard Dynamic Range)".into()
        },
    }
}

fn push_monitors_to_ui(ui: &AppWindow, list: &[MonitorInfo], vcps_probing: bool) {
    if IS_SIZING_OR_MOVING.load(Ordering::Acquire) {
        PENDING_UI_MONITOR_PUSH.with(|cell| {
            *cell.borrow_mut() = Some((ui.as_weak(), list.to_vec(), vcps_probing));
        });
        return;
    }
    PENDING_UI_MONITOR_PUSH.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    push_monitors_to_ui_now(ui, list, vcps_probing);
}

fn push_monitors_to_ui_now(ui: &AppWindow, list: &[MonitorInfo], vcps_probing: bool) {
    let vec_ui: Vec<UiMonitor> = list.iter().map(|m| to_ui_monitor(m, vcps_probing)).collect();
    let count = vec_ui.len();

    // Aggiornamento in-place quando il set di monitor (count + ID) è invariato:
    // evita ricostruzione completa del sotto-albero Slint e preserva la posizione di scroll!
    let existing = ui.get_monitors();
    let same_ids = existing.row_count() == count
        && vec_ui
            .iter()
            .enumerate()
            .all(|(i, m)| existing.row_data(i).is_some_and(|r| r.id == m.id));
    if same_ids && count > 0 {
        for (i, row) in vec_ui.into_iter().enumerate() {
            existing.set_row_data(i, row);
        }
    } else {
        ui.set_monitors(ModelRc::from(Rc::new(VecModel::from(vec_ui))));
    }

    if count > 0 {
        let cur = ui.get_selected_monitor_index();
        if cur < 0 || (cur as usize) >= count {
            ui.set_selected_monitor_index(0);
        }
    } else {
        ui.set_selected_monitor_index(0);
    }
    ui.invoke_sync_current_values();
    ui.invoke_normalize_view_for_selected_monitor();
}

fn hotkey_labels(action: &str) -> (&'static str, &'static str) {
    match action {
        "brightness_up" => ("Aumenta Luminosità (+10)", "Brightness Up (+10)"),
        "brightness_down" => ("Riduci Luminosità (-10)", "Brightness Down (-10)"),
        "cycle_gamevisual" => ("Cicla Modalità GameVisual", "Cycle GameVisual Mode"),
        "toggle_crosshair" => ("Attiva / Disattiva Mirino GamePlus", "Toggle GamePlus Crosshair"),
        "toggle_hdr" => ("Attiva / Disattiva Display HDR", "Toggle Display HDR"),
        "cycle_input" => ("Cambia Sorgente Input (DP/HDMI)", "Cycle Input Source (DP/HDMI)"),
        "night_care" => ("Filtro Luce Blu (Cura Notturna)", "Blue Light Night Care"),
        _ => ("Scorciatoia Personalizzata", "Custom Shortcut"),
    }
}

fn sync_hotkeys_to_ui(ui: &AppWindow, cfg: &DwcConfig) {
    let vec: Vec<UiHotkeyItem> = cfg
        .hotkeys
        .iter()
        .map(|h| {
            let (it, en) = hotkey_labels(&h.action);
            UiHotkeyItem {
                id: h.id,
                action: SharedString::from(h.action.as_str()),
                label_it: SharedString::from(it),
                label_en: SharedString::from(en),
                shortcut: SharedString::from(h.shortcut_label()),
                enabled: h.enabled,
            }
        })
        .collect();
    ui.set_hotkeys_enabled(cfg.hotkeys_enabled);
    ui.set_hotkey_items(ModelRc::from(Rc::new(VecModel::from(vec))));
}

fn active_ui_monitor(u: &AppWindow) -> Option<UiMonitor> {
    let mons = u.get_monitors();
    let count = mons.row_count();
    if count == 0 {
        return None;
    }
    let idx = (u.get_selected_monitor_index().max(0) as usize).min(count - 1);
    mons.row_data(idx)
}

fn sync_aoc_config_to_ui(ui: &AppWindow, cfg: &AocConfig) {
    let items: Vec<UiAocProfileItem> = cfg
        .profiles
        .iter()
        .map(|p| UiAocProfileItem {
            id: SharedString::from(p.id.as_str()),
            name: SharedString::from(p.name.as_str()),
        })
        .collect();
    ui.set_aoc_profiles(ModelRc::from(Rc::new(VecModel::from(items))));
    ui.set_aoc_active_profile_id(SharedString::from(cfg.active_profile_id.as_str()));
    ui.set_aoc_ext_bright_enabled(cfg.extended_brightness_enabled);
    ui.set_aoc_ext_day_bright(cfg.day_brightness);
    ui.set_aoc_ext_evening_bright(cfg.evening_brightness);
    ui.set_aoc_ext_night_bright(cfg.night_brightness);
    ui.set_aoc_sync_osd_msg(cfg.sync_osd_message);
}

fn apply_aoc_slot_to_monitor(
    ddc: &DdcEngine,
    monitor_id: usize,
    slot: &AocAdvancedSlot,
    ui_weak: &slint::Weak<AppWindow>,
) {
    ddc.set_vcp_value(monitor_id, aocvcp::BRIGHTNESS, slot.brightness.clamp(0, 100) as u32, false);
    ddc.set_vcp_value(monitor_id, aocvcp::CONTRAST, slot.contrast.clamp(0, 100) as u32, false);
    ddc.send_discrete_vcp(monitor_id, aocvcp::COLOR_PRESET, slot.color_temp.max(1) as u32);
    ddc.set_vcp_value(monitor_id, aocvcp::RED_GAIN, slot.red_gain.clamp(0, 100) as u32, false);
    ddc.set_vcp_value(monitor_id, aocvcp::GREEN_GAIN, slot.green_gain.clamp(0, 100) as u32, false);
    ddc.set_vcp_value(monitor_id, aocvcp::BLUE_GAIN, slot.blue_gain.clamp(0, 100) as u32, false);

    let slot_for_cache = slot.clone();
    let mut od_hw = false;
    let mut gamma_hw = false;
    ddc.update_aoc_state(monitor_id, |aoc| {
        aoc.shadow_control = slot_for_cache.shadow_control;
        aoc.game_color = slot_for_cache.game_color;
        aoc.dcb_mode = slot_for_cache.dcb_mode;
        aoc.overdrive = slot_for_cache.overdrive;
        aoc.gamma_mode = slot_for_cache.gamma_mode;
        od_hw = aoc.overdrive_hw;
        gamma_hw = aoc.gamma_hw;
        Some(aoc_vcp::build_lut_from_aoc_state(aoc))
    });
    if od_hw {
        ddc.send_discrete_vcp(monitor_id, aocvcp::OVERDRIVE, slot.overdrive.max(0) as u32);
    }
    if gamma_hw {
        ddc.send_discrete_vcp(monitor_id, aocvcp::GAMMA, slot.gamma_mode.max(0) as u32);
    }

    let slot_c = slot.clone();
    let uw = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(u) = uw.upgrade() {
            let rc = u.get_monitors();
            for i in 0..rc.row_count() {
                if let Some(mut r) = rc.row_data(i) {
                    if r.id as usize == monitor_id {
                        r.brightness = slot_c.brightness;
                        r.contrast = slot_c.contrast;
                        r.color_temp = slot_c.color_temp;
                        r.red_gain = slot_c.red_gain;
                        r.green_gain = slot_c.green_gain;
                        r.blue_gain = slot_c.blue_gain;
                        r.aoc_shadow_control = slot_c.shadow_control;
                        r.aoc_game_color = slot_c.game_color;
                        r.aoc_dcb_mode = slot_c.dcb_mode;
                        r.aoc_overdrive = slot_c.overdrive;
                        r.aoc_gamma_mode = slot_c.gamma_mode;
                        rc.set_row_data(i, r);
                    }
                }
            }
            u.invoke_sync_current_values();
        }
    });
}

fn apply_gamevisual_mode(
    ddc: &Arc<DdcEngine>,
    monitor_id: usize,
    mode_idx: i32,
    sync_all: bool,
    _dwc_state: &Arc<Mutex<DwcConfig>>,
    ui_weak: &slint::Weak<AppWindow>,
) {
    let mode = GameVisualMode::from_index(mode_idx);
    if matches!(mode, GameVisualMode::Hdr) {
        let ddc_bg = Arc::clone(ddc);
        let uw_bg = ui_weak.clone();
        let vcp_val = mode.hardware_vcp_value();
        thread::spawn(move || {
            if let Ok(list) = ddc_bg.set_monitor_hdr(monitor_id, true) {
                let uw2 = uw_bg.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw2.upgrade() {
                        push_monitors_to_ui(&u, &list, false);
                    }
                });
            }
            if let Some(v) = vcp_val {
                ddc_bg.send_discrete_vcp(monitor_id, avcp::GAME_VISUAL, v);
            }
        });
    } else if let Some(v) = mode.hardware_vcp_value() {
        ddc.set_vcp_value(monitor_id, avcp::GAME_VISUAL, v, sync_all);
    }

    let uw = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(u) = uw.upgrade() {
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if sync_all || row.id as usize == monitor_id {
                        row.gamevisual_mode = mode_idx;
                        monitors_rc.set_row_data(i, row);
                    }
                }
            }
        }
    });
}

fn apply_gamevisual_setting_key(
    ddc: &DdcEngine,
    monitor_id: usize,
    key: &str,
    value: i32,
    sync_all: bool,
    ui_weak: &slint::Weak<AppWindow>,
) {
    let val = value.max(0) as u32;
    let mons = ddc.get_cached_monitors();
    let target = mons.iter().find(|m| m.id == monitor_id);
    match key {
        "brightness" => ddc.set_vcp_value(monitor_id, avcp::BRIGHTNESS, val, sync_all),
        "contrast" => ddc.set_vcp_value(monitor_id, avcp::CONTRAST, val, sync_all),
        "variable_od" => {
            let code = target.map(|m| m.asus.variable_od_vcp).unwrap_or(avcp::VARIABLE_OD);
            ddc.set_vcp_value(monitor_id, code, val, sync_all);
        }
        "blue_light" => {
            let code = target.map(|m| m.asus.blue_light_vcp).unwrap_or(avcp::BLUE_LIGHT_FILTER);
            ddc.set_vcp_value(monitor_id, code, val, sync_all);
        }
        "vivid_pixel" => ddc.set_vcp_value(monitor_id, avcp::VIVID_PIXEL, val, sync_all),
        "elmb" => ddc.set_vcp_value(monitor_id, avcp::ELMB, val, sync_all),
        "oled_flicker" => ddc.set_vcp_value(monitor_id, avcp::OLED_ANTI_FLICKER, val, sync_all),
        "shadow_boost" => {
            let code = target.map(|m| m.asus.shadow_boost_vcp).unwrap_or(avcp::SHADOW_BOOST);
            ddc.set_vcp_value(monitor_id, code, val, sync_all);
        }
        "dynamic_shadow_boost" => {
            let code = target.map(|m| m.asus.dynamic_shadow_boost_vcp).unwrap_or(avcp::DYNAMIC_SHADOW_BOOST);
            ddc.send_discrete_vcp(monitor_id, code, val.min(1));
        }
        "frame_rate_boost" => ddc.send_discrete_vcp(monitor_id, avcp::FRAME_RATE_BOOST, val.min(1)),
        "vrr_enabled" => {
            let code = target.map(|m| m.asus.vrr_vcp).unwrap_or(avcp::VRR_ENABLE);
            ddc.send_discrete_vcp(monitor_id, code, val.min(1));
        }
        "uniform_brightness" => ddc.send_discrete_vcp(monitor_id, avcp::UNIFORM_BRIGHTNESS, val.min(1)),
        "aspect_control" => ddc.send_discrete_vcp(monitor_id, avcp::ASPECT_CONTROL, val),
        "color_space" => ddc.send_discrete_vcp(monitor_id, avcp::COLOR_SPACE, val),
        "saturation" => ddc.set_vcp_value(monitor_id, avcp::SATURATION, val, sync_all),
        "color_preset" => ddc.send_discrete_vcp(monitor_id, avcp::COLOR_PRESET, val),
        "red" => ddc.set_vcp_value(monitor_id, avcp::RED_GAIN, val, sync_all),
        "green" => ddc.set_vcp_value(monitor_id, avcp::GREEN_GAIN, val, sync_all),
        "blue" => ddc.set_vcp_value(monitor_id, avcp::BLUE_GAIN, val, sync_all),
        _ => {}
    }

    let key_owned = key.to_string();
    let uw = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(u) = uw.upgrade() {
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if sync_all || row.id as usize == monitor_id {
                        match key_owned.as_str() {
                            "brightness" => row.brightness = value,
                            "contrast" => row.contrast = value,
                            "variable_od" => row.variable_od = value,
                            "blue_light" => row.blue_light = value,
                            "vivid_pixel" => {
                                row.vivid_pixel = value;
                                row.sharpness = value;
                            }
                            "elmb" => row.elmb = value,
                            "oled_flicker" => row.oled_flicker = value,
                            "shadow_boost" => row.shadow_boost = value,
                            "dynamic_shadow_boost" => row.dynamic_shadow_boost = value != 0,
                            "frame_rate_boost" => row.frame_rate_boost = value != 0,
                            "vrr_enabled" => row.vrr_enabled = value != 0,
                            "uniform_brightness" => row.uniform_brightness = value != 0,
                            "aspect_control" => row.aspect_control = value,
                            "color_space" => row.color_space = value,
                            "saturation" => row.saturation = value,
                            "color_preset" => row.color_temp = value,
                            "red" => row.red_gain = value,
                            "green" => row.green_gain = value,
                            "blue" => row.blue_gain = value,
                            _ => {}
                        }
                        monitors_rc.set_row_data(i, row);
                    }
                }
            }
            u.invoke_sync_current_values();
        }
    });
}

fn run_two_phase_scan(
    ddc: &Arc<DdcEngine>,
    order: &[String],
    ui_weak: &slint::Weak<AppWindow>,
    probe_delay: std::time::Duration,
) {
    let (list, all_cached) = ddc.scan_monitors_ordered_with_cache(order);
    let uw1 = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(u) = uw1.upgrade() {
            push_monitors_to_ui(&u, &list, !all_cached);
        }
    });

    if !probe_delay.is_zero() {
        thread::sleep(probe_delay);
    }

    // Attende la fine di un eventuale trascinamento in corso prima di avviare il probing DDC/CI (max 5 s)
    let mut waited_steps = 0u32;
    while IS_SIZING_OR_MOVING.load(Ordering::Acquire) && waited_steps < 100 {
        thread::sleep(std::time::Duration::from_millis(50));
        waited_steps += 1;
    }

    let (probed, changed) = ddc.probe_capabilities_for_all_checked();
    if changed || !all_cached {
        let uw2 = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = uw2.upgrade() {
                push_monitors_to_ui(&u, &probed, false);
            }
        });
    }
}

fn install_crash_log_hook() {
    std::panic::set_hook(Box::new(|info| {
        if let Some(appdata) = env::var_os("APPDATA") {
            let dir = std::path::PathBuf::from(appdata).join("MonitorManager");
            let _ = std::fs::create_dir_all(&dir);
            let log_path = dir.join("crash.log");
            let msg = format!("Monitor Manager v{} panic: {}\n", APP_VERSION, info);
            let _ = std::fs::write(log_path, msg);
        }
    }));
}

fn create_app_window_with_fallback() -> AppWindow {
    // Default to winit-software for 0 MB VRAM and zero dGPU wakeup; allow env override if set.
    if env::var_os("SLINT_BACKEND").is_none() {
        env::set_var("SLINT_BACKEND", "winit-software");
    }
    if let Ok(ui) = AppWindow::new() {
        return ui;
    }
    env::remove_var("SLINT_BACKEND");
    AppWindow::new().expect("Impossibile inizializzare la finestra nativa Slint")
}

fn vcp_code_to_param_key(code: i32) -> String {
    match code {
        18 => "contrast".to_string(),
        135 => "sharpness".to_string(),
        138 => "saturation".to_string(),
        20 => "color_temp".to_string(),
        22 => "red_gain".to_string(),
        24 => "green_gain".to_string(),
        26 => "blue_gain".to_string(),
        other => format!("vcp:{}", other),
    }
}

fn sync_pending_flags_to_ui(u: &AppWindow, pending: &pending_edits::PendingEditsManager) {
    let monitors_rc = u.get_monitors();
    let sel_idx = u.get_selected_monitor_index().max(0) as usize;
    let sel_id = monitors_rc
        .row_data(sel_idx)
        .map(|r| r.id.max(0) as u32)
        .unwrap_or(0);
    let dirty = pending.dirty_keys_for_monitor(sel_id);

    let has = |k: &str| dirty.contains(k);
    let any_raw = dirty.iter().any(|k| k.starts_with("vcp:"));
    let any_adv = any_raw
        || has("sharpness")
        || has("saturation")
        || has("color_temp")
        || has("red_gain")
        || has("green_gain")
        || has("blue_gain")
        || has("vivid_pixel")
        || has("variable_od")
        || has("blue_light")
        || has("shadow_boost")
        || has("dynamic_shadow_boost")
        || has("elmb")
        || has("oled_flicker")
        || has("uniform_brightness")
        || has("aspect_control")
        || has("color_space")
        || has("aoc_shadow_control")
        || has("aoc_game_color")
        || has("aoc_dcb_mode")
        || has("aoc_overdrive")
        || has("aoc_gamma_mode")
        || has("aoc_low_blue")
        || has("aoc_dcr")
        || has("aoc_image_ratio")
        || has("sw_gamma")
        || has("sw_warmth")
        || has("sw_contrast")
        || has("sw_red")
        || has("sw_green")
        || has("sw_blue");

    u.set_pending_flags(UiPendingFlags {
        contrast: has("contrast"),
        sharpness: has("sharpness"),
        saturation: has("saturation"),
        color_temp: has("color_temp"),
        red_gain: has("red_gain"),
        green_gain: has("green_gain"),
        blue_gain: has("blue_gain"),
        vivid_pixel: has("vivid_pixel"),
        variable_od: has("variable_od"),
        blue_light: has("blue_light"),
        shadow_boost: has("shadow_boost"),
        dynamic_shadow_boost: has("dynamic_shadow_boost"),
        elmb: has("elmb"),
        oled_flicker: has("oled_flicker"),
        uniform_brightness: has("uniform_brightness"),
        aspect_control: has("aspect_control"),
        color_space: has("color_space"),
        aoc_shadow_control: has("aoc_shadow_control"),
        aoc_game_color: has("aoc_game_color"),
        aoc_dcb_mode: has("aoc_dcb_mode"),
        aoc_overdrive: has("aoc_overdrive"),
        aoc_gamma_mode: has("aoc_gamma_mode"),
        aoc_low_blue: has("aoc_low_blue"),
        aoc_dcr: has("aoc_dcr"),
        aoc_image_ratio: has("aoc_image_ratio"),
        sw_gamma: has("sw_gamma"),
        sw_warmth: has("sw_warmth"),
        sw_contrast: has("sw_contrast"),
        sw_red: has("sw_red"),
        sw_green: has("sw_green"),
        sw_blue: has("sw_blue"),
        any_advanced_dirty: any_adv,
        any_dirty: !dirty.is_empty(),
    });

    for i in 0..monitors_rc.row_count() {
        if let Some(row) = monitors_rc.row_data(i) {
            let m_dirty = pending.dirty_keys_for_monitor(row.id.max(0) as u32);
            let mut changed = false;
            for j in 0..row.discovered_vcps.row_count() {
                if let Some(mut dv) = row.discovered_vcps.row_data(j) {
                    let want = m_dirty.contains(&format!("vcp:{}", dv.code));
                    if dv.dirty != want {
                        dv.dirty = want;
                        row.discovered_vcps.set_row_data(j, dv);
                        changed = true;
                    }
                }
            }
            if changed {
                monitors_rc.set_row_data(i, row);
            }
        }
    }
}

fn read_ui_param_value(u: &AppWindow, monitor_id: i32, key: &str) -> i32 {
    let rc = u.get_monitors();
    for i in 0..rc.row_count() {
        if let Some(r) = rc.row_data(i) {
            if r.id == monitor_id {
                return match key {
                    "contrast" => r.contrast,
                    "sharpness" => r.sharpness,
                    "saturation" => r.saturation,
                    "color_temp" => r.color_temp,
                    "red_gain" => r.red_gain,
                    "green_gain" => r.green_gain,
                    "blue_gain" => r.blue_gain,
                    "vivid_pixel" => r.vivid_pixel,
                    "variable_od" => r.variable_od,
                    "blue_light" => r.blue_light,
                    "shadow_boost" => r.shadow_boost,
                    "dynamic_shadow_boost" => if r.dynamic_shadow_boost { 1 } else { 0 },
                    "elmb" => r.elmb,
                    "oled_flicker" => r.oled_flicker,
                    "uniform_brightness" => if r.uniform_brightness { 1 } else { 0 },
                    "aspect_control" => r.aspect_control,
                    "color_space" => r.color_space,
                    "aoc_shadow_control" => r.aoc_shadow_control,
                    "aoc_game_color" => r.aoc_game_color,
                    "aoc_dcb_mode" => r.aoc_dcb_mode,
                    "aoc_overdrive" => r.aoc_overdrive,
                    "aoc_gamma_mode" => r.aoc_gamma_mode,
                    "aoc_low_blue" => r.aoc_low_blue,
                    "aoc_dcr" => if r.aoc_dcr { 1 } else { 0 },
                    "aoc_image_ratio" => r.aoc_image_ratio,
                    "sw_gamma" => r.sw_gamma,
                    "sw_warmth" => r.sw_warmth,
                    "sw_contrast" => r.sw_contrast,
                    "sw_red" => r.sw_red,
                    "sw_green" => r.sw_green,
                    "sw_blue" => r.sw_blue,
                    k if k.starts_with("vcp:") => {
                        if let Ok(code) = k[4..].parse::<i32>() {
                            for j in 0..r.discovered_vcps.row_count() {
                                if let Some(dv) = r.discovered_vcps.row_data(j) {
                                    if dv.code == code {
                                        return dv.current;
                                    }
                                }
                            }
                        }
                        50
                    }
                    _ => 50,
                };
            }
        }
    }
    50
}

fn apply_param_value_hw_and_ui(
    ddc: &Arc<DdcEngine>,
    aoc_state: &Arc<Mutex<aoc_vcp::AocConfig>>,
    uw: &slint::Weak<AppWindow>,
    monitor_id: i32,
    key: &str,
    val: i32,
    persist_config: bool,
) {
    let mid = monitor_id.max(0) as usize;
    let sync_all = uw.upgrade().map(|u| u.get_sync_monitors()).unwrap_or(false);

    match key {
        "contrast" => {
            ddc.set_vcp_value(mid, 18, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 18, val, sync_all);
            }
        }
        "sharpness" => {
            ddc.set_vcp_value(mid, 135, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 135, val, sync_all);
            }
        }
        "saturation" => {
            ddc.set_vcp_value(mid, 138, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 138, val, sync_all);
            }
        }
        "color_temp" => {
            ddc.set_vcp_value(mid, 20, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 20, val, sync_all);
            }
        }
        "red_gain" => {
            ddc.set_vcp_value(mid, 22, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 22, val, sync_all);
            }
        }
        "green_gain" => {
            ddc.set_vcp_value(mid, 24, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 24, val, sync_all);
            }
        }
        "blue_gain" => {
            ddc.set_vcp_value(mid, 26, val.max(0) as u32, sync_all);
            if let Some(u) = uw.upgrade() {
                update_vcp_row_in_ui(&u, monitor_id, 26, val, sync_all);
            }
        }
        "vivid_pixel" | "variable_od" | "blue_light" | "shadow_boost" | "dynamic_shadow_boost"
        | "elmb" | "oled_flicker" | "uniform_brightness" | "aspect_control" | "color_space" => {
            apply_gamevisual_setting_key(ddc, mid, key, val, sync_all, uw);
        }
        "aoc_shadow_control" | "aoc_game_color" | "aoc_dcb_mode" | "aoc_overdrive"
        | "aoc_gamma_mode" => {
            let short = key.strip_prefix("aoc_").unwrap_or(key);
            if persist_config {
                let mut cfg = aoc_state.lock().unwrap_or_else(|e| e.into_inner());
                let p = cfg.active_profile_mut();
                let gm = p.game_mode;
                let slot = p.slot_mut(gm);
                match short {
                    "shadow_control" => slot.shadow_control = val,
                    "game_color" => slot.game_color = val,
                    "dcb_mode" => slot.dcb_mode = val,
                    "overdrive" => slot.overdrive = val,
                    "gamma_mode" => slot.gamma_mode = val,
                    _ => {}
                }
                cfg.save();
            }
            let ddc_bg = Arc::clone(ddc);
            let s_own = short.to_string();
            thread::spawn(move || {
                ddc_bg.update_aoc_state(mid, |aoc| {
                    match s_own.as_str() {
                        "shadow_control" => {
                            aoc.shadow_control = val;
                            if aoc.shadow_control_hw {
                                ddc_bg.set_vcp_value(mid, aocvcp::SHADOW_CONTROL, val.clamp(0, 100) as u32, false);
                                return None;
                            }
                        }
                        "game_color" => {
                            aoc.game_color = val;
                        }
                        "overdrive" => {
                            aoc.overdrive = val;
                            if aoc.overdrive_hw {
                                ddc_bg.send_discrete_vcp(mid, aocvcp::OVERDRIVE, val.clamp(0, 4) as u32);
                            }
                            return None;
                        }
                        "dcb_mode" => {
                            aoc.dcb_mode = val;
                            if aoc.dcb_hw {
                                ddc_bg.send_discrete_vcp(mid, aocvcp::DCB_MODE, val.clamp(0, 6) as u32);
                                return None;
                            }
                        }
                        "gamma_mode" => {
                            aoc.gamma_mode = val;
                            if aoc.gamma_hw {
                                let vcp_val = match val {
                                    1 => 100,
                                    2 => 140,
                                    _ => 120,
                                };
                                ddc_bg.send_discrete_vcp(mid, aocvcp::GAMMA, vcp_val);
                                return None;
                            }
                        }
                        _ => return None,
                    }
                    Some(aoc_vcp::build_lut_from_aoc_state(aoc))
                });
            });
            if let Some(u) = uw.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            match short {
                                "shadow_control" => r.aoc_shadow_control = val,
                                "game_color" => r.aoc_game_color = val,
                                "dcb_mode" => r.aoc_dcb_mode = val,
                                "overdrive" => r.aoc_overdrive = val,
                                "gamma_mode" => r.aoc_gamma_mode = val,
                                _ => {}
                            }
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        }
        "aoc_low_blue" => {
            if persist_config {
                let mut cfg = aoc_state.lock().unwrap_or_else(|e| e.into_inner());
                cfg.active_profile_mut().low_blue_mode = val;
                cfg.save();
            }
            let ddc_bg = Arc::clone(ddc);
            thread::spawn(move || {
                ddc_bg.update_aoc_state(mid, |aoc| {
                    aoc.low_blue_mode = val;
                    if aoc.low_blue_hw {
                        ddc_bg.send_discrete_vcp(mid, aocvcp::LOW_BLUE, val.clamp(0, 4) as u32);
                        None
                    } else {
                        Some(aoc_vcp::build_lut_from_aoc_state(aoc))
                    }
                });
            });
            if let Some(u) = uw.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_low_blue = val;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        }
        "aoc_dcr" => {
            let en = val != 0;
            if persist_config {
                let mut cfg = aoc_state.lock().unwrap_or_else(|e| e.into_inner());
                cfg.active_profile_mut().dcr_enabled = en;
                cfg.save();
            }
            ddc.send_discrete_vcp(mid, aocvcp::DCR, if en { 1 } else { 0 });
            if let Some(u) = uw.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_dcr = en;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        }
        "sw_gamma" | "sw_warmth" | "sw_contrast" | "sw_red" | "sw_green" | "sw_blue" => {
            if let Some(u) = uw.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            match key {
                                "sw_gamma" => r.sw_gamma = val,
                                "sw_warmth" => r.sw_warmth = val,
                                "sw_contrast" => r.sw_contrast = val,
                                "sw_red" => r.sw_red = val,
                                "sw_green" => r.sw_green = val,
                                "sw_blue" => r.sw_blue = val,
                                _ => {}
                            }
                            let lut = win_display::SoftwareLutSettings {
                                enabled: r.sw_lut_enabled,
                                gamma_pct: r.sw_gamma,
                                warmth: r.sw_warmth,
                                contrast_pct: r.sw_contrast,
                                red_pct: r.sw_red,
                                green_pct: r.sw_green,
                                blue_pct: r.sw_blue,
                                ..Default::default()
                            };
                            rc.set_row_data(i, r);
                            let ddc_bg = Arc::clone(ddc);
                            thread::spawn(move || {
                                let _ = ddc_bg.update_software_lut(mid, lut);
                            });
                            break;
                        }
                    }
                }
            }
        }
        k if k.starts_with("vcp:") => {
            if let Ok(code) = k[4..].parse::<i32>() {
                ddc.set_vcp_value(mid, code.clamp(0, 255) as u8, val.max(0) as u32, false);
                if let Some(u) = uw.upgrade() {
                    update_vcp_row_in_ui(&u, monitor_id, code, val, false);
                }
            }
        }
        _ => {}
    }
}

fn update_vcp_row_in_ui(u: &AppWindow, monitor_id: i32, vcp_code: i32, value: i32, sync_all: bool) {
    let monitors_rc = u.get_monitors();
    for i in 0..monitors_rc.row_count() {
        if let Some(mut row) = monitors_rc.row_data(i) {
            if sync_all || row.id == monitor_id {
                if row.is_internal_wmi && vcp_code != 16 {
                    continue;
                }
                match vcp_code {
                    16 => row.brightness = value,
                    18 => row.contrast = value,
                    135 => {
                        row.sharpness = value;
                        if row.is_asus {
                            row.vivid_pixel = value;
                        }
                    }
                    138 => row.saturation = value,
                    22 => row.red_gain = value,
                    24 => row.green_gain = value,
                    26 => row.blue_gain = value,
                    20 => row.color_temp = value,
                    98 => row.volume = value,
                    96 => row.input_source = value,
                    _ => {}
                }
                for j in 0..row.discovered_vcps.row_count() {
                    if let Some(mut dv) = row.discovered_vcps.row_data(j) {
                        if dv.code == vcp_code {
                            dv.current = value;
                            row.discovered_vcps.set_row_data(j, dv);
                            break;
                        }
                    }
                }
                monitors_rc.set_row_data(i, row);
                if u.get_selected_monitor_index() == i as i32 {
                    match vcp_code {
                        16 => u.set_current_brightness(value),
                        18 => u.set_current_contrast(value),
                        135 => u.set_current_sharpness(value),
                        138 => u.set_current_saturation(value),
                        22 => u.set_current_red_gain(value),
                        24 => u.set_current_green_gain(value),
                        26 => u.set_current_blue_gain(value),
                        98 => u.set_current_volume(value),
                        _ => {}
                    }
                }
            }
        }
    }
}

fn main() {
    install_crash_log_hook();

    if env::args().any(|a| a == "--uninstall") {
        perform_uninstall();
        return;
    }

    if env::args().any(|a| a == "--daemon" || a == "--minimized") {
        daemon::run_daemon();
        return;
    }

    if !env::args().any(|a| a == "--ui") {
        let _ = ipc::ensure_daemon_running();
    }

    run_ui();
}

fn run_ui() {
    // Guardia Single-Instance per il processo UI on-demand
    let (instance_mutex, wake_event) = unsafe {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_ALREADY_EXISTS,
        };
        use windows_sys::Win32::System::Threading::{
            CreateEventW, CreateMutexW, OpenEventW, SetEvent, EVENT_MODIFY_STATE,
        };

        let mutex_name = utf16_z("Local\\MonitorManager_Demo_UI_Mutex_v2");
        let event_name = utf16_z(daemon::UI_WAKE_EVENT_NAME);

        let mutex_handle = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if !mutex_handle.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let existing_ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr());
            if !existing_ev.is_null() {
                let _ = SetEvent(existing_ev);
                let _ = CloseHandle(existing_ev);
            }
            let _ = CloseHandle(mutex_handle);
            return;
        }

        let ev_handle = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());
        (mutex_handle, ev_handle)
    };
    let shutting_down = Arc::new(AtomicBool::new(false));
    let window_visible = Arc::new(AtomicBool::new(true));

    updater::cleanup_old_executable();

    let start_minimized = false;
    let settings_state = Arc::new(Mutex::new(AppSettings::load()));
    let dwc_state = Arc::new(Mutex::new(DwcConfig::load()));
    let aoc_state = Arc::new(Mutex::new(AocConfig::load()));
    let aoc_session_backup: Arc<Mutex<Option<AocProfile>>> = Arc::new(Mutex::new({
        let g = aoc_state.lock().unwrap_or_else(|e| e.into_inner());
        Some(g.active_profile().cloned().unwrap_or_default())
    }));
    let ddc_engine = Arc::new(DdcEngine::new());
    let compare_backup: Arc<Mutex<std::collections::HashMap<usize, DisplayProfileSnapshot>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let selected_monitor_atomic = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let latest_download_url: Arc<Mutex<Option<PendingUpdateMeta>>> =
        Arc::new(Mutex::new(None));
    let update_checking = Arc::new(AtomicBool::new(false));
    let update_downloading = Arc::new(AtomicBool::new(false));
    let update_cancel_flag = Arc::new(AtomicBool::new(false));
    let restart_after_exit: Arc<Mutex<Option<std::path::PathBuf>>> =
        Arc::new(Mutex::new(None));

    let ui = create_app_window_with_fallback();

    // Inizializza impostazioni nella UI
    let unified_update_policy: String;
    {
        let s = settings_state.lock().unwrap_or_else(|e| e.into_inner());
        let converted_presets: std::collections::HashMap<String, [u8; 4]> = s
            .monitor_brightness_presets
            .iter()
            .map(|(k, v)| (k.clone(), presets_vec_to_arr(v)))
            .collect();
        let presets_map = MONITOR_BRIGHT_PRESETS
            .get_or_init(|| Mutex::new(converted_presets.clone()));
        if let Ok(mut guard) = presets_map.lock() {
            *guard = converted_presets;
        }
        unified_update_policy = if s.auto_check_updates {
            "auto".to_string()
        } else {
            "manual".to_string()
        };
        ui.set_app_version(SharedString::from(APP_VERSION));
        ui.set_lang(SharedString::from(s.language.as_str()));
        ui.set_accent_palette(SharedString::from(s.accent_palette.as_str()));
        ui.set_glow_style(SharedString::from(s.glow_style.as_str()));
        ui.set_layout_density(SharedString::from(s.layout_density.as_str()));
        ui.set_layout_mode(SharedString::from(s.layout_mode.as_str()));
        ui.set_active_view(SharedString::from("home"));
        ui.set_sync_monitors(s.sync_monitors);
        ui.set_hide_unsupported(s.hide_unsupported);
        ui.set_close_to_tray(s.close_to_tray);
        ui.set_start_with_windows(s.start_with_windows);
        ui.set_auto_check_updates(s.auto_check_updates);
        ui.set_animations_enabled(s.animations_enabled);
        ui.set_perf_overlay_enabled(s.perf_overlay.enabled);
        ui.set_perf_overlay_layout(SharedString::from(s.perf_overlay.layout.as_str()));
        ui.set_perf_overlay_position(SharedString::from(s.perf_overlay.position.as_str()));
        ui.set_perf_overlay_offset_x(s.perf_overlay.offset_x);
        ui.set_perf_overlay_offset_y(s.perf_overlay.offset_y);
        ui.set_perf_overlay_opacity(s.perf_overlay.opacity as i32);
        ui.set_perf_overlay_scale(s.perf_overlay.scale as i32);
        ui.set_perf_overlay_refresh_ms(s.perf_overlay.refresh_ms as i32);
        ui.set_perf_overlay_accent_color(SharedString::from(s.perf_overlay.accent_color.as_str()));
        ui.set_perf_overlay_show_fps(s.perf_overlay.show_fps);
        ui.set_perf_overlay_show_cpu_usage(s.perf_overlay.show_cpu_usage);
        ui.set_perf_overlay_show_cpu_temp(s.perf_overlay.show_cpu_temp);
        ui.set_perf_overlay_show_gpu_usage(s.perf_overlay.show_gpu_usage);
        ui.set_perf_overlay_show_gpu_temp(s.perf_overlay.show_gpu_temp);
        ui.set_perf_overlay_show_gpu_vram(s.perf_overlay.show_gpu_vram);
        ui.set_perf_overlay_show_ram(s.perf_overlay.show_ram);
    }

    if let Some(resp) = ipc::send_daemon_command(&ipc::DaemonCommand::Ping) {
        ui.set_daemon_connected(resp.ok);
        ui.set_daemon_pid(resp.daemon_pid as i32);
    }

    {
        let settings_ov = Arc::clone(&settings_state);
        let uw_ov = ui.as_weak();
        ui.on_perf_overlay_changed(move || {
            let Some(u) = uw_ov.upgrade() else { return; };
            let cfg = PerfOverlayConfig {
                enabled: u.get_perf_overlay_enabled(),
                layout: u.get_perf_overlay_layout().to_string(),
                position: u.get_perf_overlay_position().to_string(),
                offset_x: u.get_perf_overlay_offset_x(),
                offset_y: u.get_perf_overlay_offset_y(),
                opacity: u.get_perf_overlay_opacity().clamp(15, 100) as u8,
                scale: u.get_perf_overlay_scale().clamp(80, 150) as u8,
                refresh_ms: u.get_perf_overlay_refresh_ms().clamp(250, 5000) as u32,
                accent_color: u.get_perf_overlay_accent_color().to_string(),
                show_fps: u.get_perf_overlay_show_fps(),
                show_cpu_usage: u.get_perf_overlay_show_cpu_usage(),
                show_cpu_temp: u.get_perf_overlay_show_cpu_temp(),
                show_gpu_usage: u.get_perf_overlay_show_gpu_usage(),
                show_gpu_temp: u.get_perf_overlay_show_gpu_temp(),
                show_gpu_vram: u.get_perf_overlay_show_gpu_vram(),
                show_ram: u.get_perf_overlay_show_ram(),
            };
            {
                let mut s = settings_ov.lock().unwrap_or_else(|e| e.into_inner());
                s.perf_overlay = cfg.clone();
                let s_clone = s.clone();
                // Save settings.json & notify daemon asynchronously so slider dragging never blocks UI
                thread::spawn(move || {
                    let _ = s_clone.save();
                });
            }
            ipc::send_daemon_command_async(ipc::DaemonCommand::UpdatePerfOverlay(cfg));
        });
    }

    // --- Sistema Preset Multi-Monitor Selettivi ---
    let preset_store = Arc::new(Mutex::new(presets::PresetStore::load()));
    fn sync_presets_to_ui(
        u: &AppWindow,
        store: &presets::PresetStore,
        monitors: &[MonitorInfo],
    ) {
        let is_en = u.get_lang() == "en";
        let summaries: Vec<UiPresetSummary> = store
            .presets
            .iter()
            .map(|p| UiPresetSummary {
                id: SharedString::from(p.id.as_str()),
                name: SharedString::from(p.name.as_str()),
                icon: SharedString::from(p.icon.as_str()),
                summary: SharedString::from(p.summary_text(is_en)),
            })
            .collect();
        u.set_multi_presets(ModelRc::from(Rc::new(VecModel::from(summaries))));

        let sel_id = u.get_selected_preset_id().to_string();
        let active_preset = store
            .presets
            .iter()
            .find(|p| p.id == sel_id)
            .or_else(|| store.presets.first());

        if let Some(p) = active_preset {
            if p.id != sel_id {
                u.set_selected_preset_id(SharedString::from(p.id.as_str()));
            }
            u.set_edit_preset_name(SharedString::from(p.name.as_str()));
            u.set_edit_preset_icon(SharedString::from(p.icon.as_str()));
            let mut merged = p.clone();
            presets::PresetStore::ensure_connected_monitors(&mut merged, monitors);
            let targets: Vec<UiPresetTarget> = merged
                .targets
                .iter()
                .map(|t| {
                    let live_mon = monitors.iter().find(|m| m.name == t.monitor_name);
                    let input_opts: Vec<UiVcpOption> = live_mon
                        .map(|m| {
                            m.discovered_vcps
                                .iter()
                                .find(|d| d.code == ddc::VCP_INPUT_SOURCE)
                                .map(|d| {
                                    d.options
                                        .iter()
                                        .map(|o| UiVcpOption {
                                            value: o.value as i32,
                                            label: SharedString::from(o.label.as_str()),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    let aspect_opts: Vec<UiVcpOption> = live_mon
                        .map(|m| {
                            m.asus
                                .aspect_control_options
                                .iter()
                                .map(|o| UiVcpOption {
                                    value: o.value as i32,
                                    label: SharedString::from(o.label.as_str()),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let avail_hz: Vec<i32> = live_mon
                        .map(|m| m.os_info.available_refresh_rates.iter().map(|&h| h as i32).collect())
                        .unwrap_or_default();
                    let ddc_sup = live_mon.map(|m| m.ddc_supported).unwrap_or(true);
                    let hdr_sup = live_mon.map(|m| m.os_info.hdr_supported).unwrap_or(false);
                    let is_asus = live_mon.map(|m| m.asus.is_asus).unwrap_or(false);
                    let is_aoc = live_mon.map(|m| m.aoc.is_aoc).unwrap_or(false);
                    let bl_sup = live_mon
                        .map(|m| (m.asus.is_asus && m.asus.blue_light_supported) || (m.aoc.is_aoc && m.aoc.low_blue_hw))
                        .unwrap_or(false);
                    let ac_sup = live_mon
                        .map(|m| m.asus.is_asus && m.asus.aspect_control_supported)
                        .unwrap_or(false);
                    let gv_sup = live_mon
                        .map(|m| m.asus.is_asus && m.asus.gamevisual_supported)
                        .unwrap_or(false);
                    UiPresetTarget {
                        monitor_name: SharedString::from(t.monitor_name.as_str()),
                        enabled: t.enabled,
                        ddc_supported: ddc_sup,
                        hdr_supported: hdr_sup,
                        is_asus,
                        is_aoc,
                        blue_light_supported: bl_sup,
                        aspect_control_supported: ac_sup,
                        gamevisual_supported: gv_sup,
                        input_options: ModelRc::from(Rc::new(VecModel::from(input_opts))),
                        aspect_control_options: ModelRc::from(Rc::new(VecModel::from(aspect_opts))),
                        available_hz: ModelRc::from(Rc::new(VecModel::from(avail_hz))),
                        brightness_on: t.brightness_on,
                        brightness: t.brightness as i32,
                        contrast_on: t.contrast_on,
                        contrast: t.contrast as i32,
                        sharpness_on: t.sharpness_on,
                        sharpness: t.sharpness as i32,
                        volume_on: t.volume_on,
                        volume: t.volume as i32,
                        input_source_on: t.input_source_on,
                        input_source: t.input_source as i32,
                        game_visual_on: t.game_visual_on,
                        game_visual: t.game_visual.max(1) as i32,
                        blue_light_on: t.blue_light_on,
                        blue_light: t.blue_light as i32,
                        aspect_control_on: t.aspect_control_on,
                        aspect_control: t.aspect_control.max(1) as i32,
                        hdr_on: t.hdr_on,
                        hdr_enabled: t.hdr_enabled,
                        refresh_rate_on: t.refresh_rate_on,
                        refresh_rate: t.refresh_rate as i32,
                        orientation_on: t.orientation_on,
                        orientation_deg: t.orientation_deg as i32,
                        dpi_scale_on: t.dpi_scale_on,
                        dpi_scale_pct: if t.dpi_scale_pct > 0 { t.dpi_scale_pct as i32 } else { 100 },
                    }
                })
                .collect();
            u.set_edit_preset_targets(ModelRc::from(Rc::new(VecModel::from(targets))));
        } else {
            u.set_selected_preset_id(SharedString::from(""));
            u.set_edit_preset_name(SharedString::from(""));
            u.set_edit_preset_icon(SharedString::from("monitor"));
            u.set_edit_preset_targets(ModelRc::from(Rc::new(VecModel::from(Vec::new()))));
        }
    }
    {
        let st = preset_store.lock().unwrap_or_else(|e| e.into_inner());
        let mons = ddc_engine.get_cached_monitors();
        sync_presets_to_ui(&ui, &st, &mons);
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_select(move |id| {
            let Some(u) = uw.upgrade() else { return; };
            u.set_selected_preset_id(id);
            u.set_preset_status_message(SharedString::from(""));
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            let mons = ddc_p.get_cached_monitors();
            let sel = u.get_selected_preset_id().to_string();
            if let Some(p) = st.presets.iter_mut().find(|p| p.id == sel) {
                presets::PresetStore::ensure_connected_monitors(p, &mons);
            }
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_create(move |capture_live| {
            let Some(u) = uw.upgrade() else { return; };
            let is_en = u.get_lang() == "en";
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            let idx = st.presets.len() + 1;
            let name = if capture_live {
                if is_en { format!("Snapshot {}", idx) } else { format!("Istantanea {}", idx) }
            } else {
                format!("Preset {}", idx)
            };
            let mut preset = st.capture_from_monitors(name, "monitor".to_string(), &mons);
            if !capture_live {
                for t in &mut preset.targets {
                    t.brightness_on = false;
                }
            }
            let new_id = preset.id.clone();
            st.presets.push(preset);
            let _ = st.save();
            u.set_selected_preset_id(SharedString::from(new_id.as_str()));
            u.set_preset_status_message(SharedString::from(if is_en {
                "Preset created"
            } else {
                "Preset creato"
            }));
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_save_meta(move |name, icon| {
            let Some(u) = uw.upgrade() else { return; };
            let sel = u.get_selected_preset_id().to_string();
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = st.presets.iter_mut().find(|p| p.id == sel) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    p.name = trimmed.to_string();
                }
                p.icon = icon.to_string();
            }
            let _ = st.save();
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_duplicate(move || {
            let Some(u) = uw.upgrade() else { return; };
            let sel = u.get_selected_preset_id().to_string();
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(orig) = st.presets.iter().find(|p| p.id == sel).cloned() {
                let mut copy = orig;
                copy.id = st.next_id();
                copy.name = format!("{} (Copia)", copy.name);
                let new_id = copy.id.clone();
                st.presets.push(copy);
                let _ = st.save();
                u.set_selected_preset_id(SharedString::from(new_id.as_str()));
                sync_presets_to_ui(&u, &st, &mons);
            }
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_delete(move || {
            let Some(u) = uw.upgrade() else { return; };
            let sel = u.get_selected_preset_id().to_string();
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            st.presets.retain(|p| p.id != sel);
            let _ = st.save();
            u.set_selected_preset_id(SharedString::from(""));
            u.set_preset_status_message(SharedString::from(""));
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_toggle_target(move |t_idx, enabled| {
            let Some(u) = uw.upgrade() else { return; };
            let sel = u.get_selected_preset_id().to_string();
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = st.presets.iter_mut().find(|p| p.id == sel) {
                presets::PresetStore::ensure_connected_monitors(p, &mons);
                if let Some(t) = p.targets.get_mut(t_idx as usize) {
                    t.enabled = enabled;
                }
            }
            let _ = st.save();
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_set_param(move |t_idx, key, enabled, val| {
            let Some(u) = uw.upgrade() else { return; };
            let sel = u.get_selected_preset_id().to_string();
            let mons = ddc_p.get_cached_monitors();
            let mut st = ps.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = st.presets.iter_mut().find(|p| p.id == sel) {
                presets::PresetStore::ensure_connected_monitors(p, &mons);
                if let Some(t) = p.targets.get_mut(t_idx as usize) {
                    match key.as_str() {
                        "brightness" => { t.brightness_on = enabled; t.brightness = val.clamp(0, 100) as u32; }
                        "contrast" => { t.contrast_on = enabled; t.contrast = val.clamp(0, 100) as u32; }
                        "sharpness" => { t.sharpness_on = enabled; t.sharpness = val.clamp(0, 100) as u32; }
                        "volume" => { t.volume_on = enabled; t.volume = val.clamp(0, 100) as u32; }
                        "input_source" => { t.input_source_on = enabled; t.input_source = val.clamp(0, 255) as u32; }
                        "blue_light" => { t.blue_light_on = enabled; t.blue_light = val.clamp(0, 4) as u32; }
                        "aspect_control" => { t.aspect_control_on = enabled; t.aspect_control = val.clamp(1, 255) as u32; }
                        "game_visual" => { t.game_visual_on = enabled; t.game_visual = val.clamp(1, 9) as u32; }
                        "hdr" => { t.hdr_on = enabled; t.hdr_enabled = val != 0; }
                        "refresh_rate" => { t.refresh_rate_on = enabled; t.refresh_rate = val.clamp(30, 500) as u32; }
                        "orientation" => { t.orientation_on = enabled; t.orientation_deg = match val { 90 | 180 | 270 => val as u32, _ => 0 }; }
                        "dpi_scale" => { t.dpi_scale_on = enabled; t.dpi_scale_pct = val.clamp(100, 300) as u32; }
                        _ => {}
                    }
                }
            }
            let _ = st.save();
            sync_presets_to_ui(&u, &st, &mons);
        });
    }

    {
        let ps = Arc::clone(&preset_store);
        let ddc_p = Arc::clone(&ddc_engine);
        let uw = ui.as_weak();
        ui.on_preset_apply(move |id| {
            let Some(u) = uw.upgrade() else { return; };
            let is_en = u.get_lang() == "en";
            let preset_opt = {
                let st = ps.lock().unwrap_or_else(|e| e.into_inner());
                st.presets.iter().find(|p| p.id == id.as_str()).cloned()
            };
            let Some(preset) = preset_opt else { return; };
            let ddc_c = Arc::clone(&ddc_p);
            let uw_c = uw.clone();
            thread::spawn(move || {
                let (mons_n, params_n, missing_n) =
                    presets::apply_preset_to_hardware(&ddc_c, &preset);
                let updated = ddc_c.get_cached_monitors();
                let msg = if is_en {
                    if missing_n > 0 {
                        format!(
                            "Applied '{}': {} display(s), {} setting(s) ({} offline)",
                            preset.name, mons_n, params_n, missing_n
                        )
                    } else {
                        format!(
                            "Applied '{}': {} display(s), {} setting(s)",
                            preset.name, mons_n, params_n
                        )
                    }
                } else if missing_n > 0 {
                    format!(
                        "Applicato '{}': {} schermo/i, {} impostazioni ({} non collegati)",
                        preset.name, mons_n, params_n, missing_n
                    )
                } else {
                    format!(
                        "Applicato '{}': {} schermo/i, {} impostazioni",
                        preset.name, mons_n, params_n
                    )
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw_c.upgrade() {
                        push_monitors_to_ui(&u, &updated, false);
                        u.set_preset_status_message(SharedString::from(msg));
                    }
                });
            });
        });
    }

    // Inizializza stato DisplayWidget Center nella UI (senza I/O bloccante sul thread UI)
    {
        let mut dwc = dwc_state.lock().unwrap_or_else(|e| e.into_inner());
        if dwc.update_policy != unified_update_policy {
            dwc.update_policy = unified_update_policy.clone();
        }
        ui.set_power_saving_mode(dwc.power_saving_mode);
        ui.set_update_policy(SharedString::from(dwc.update_policy.as_str()));
        ui.set_gameplus_offset_x(dwc.gameplus_offset_x);
        ui.set_gameplus_offset_y(dwc.gameplus_offset_y);
        ui.set_ai_night_schedule(dwc.ai_night_schedule);
        ui.set_ai_night_start(dwc.ai_night_start_hour as i32);
        ui.set_ai_night_end(dwc.ai_night_end_hour as i32);
        ui.set_preferred_crosshair_style(dwc.clamped_preferred_crosshair() as i32);
        sync_hotkeys_to_ui(&ui, &dwc);
    }
    let pending_edits = Arc::new(Mutex::new(pending_edits::PendingEditsManager::new()));
    {
        let aoc = aoc_state.lock().unwrap_or_else(|e| e.into_inner());
        sync_aoc_config_to_ui(&ui, &aoc);
    }
    // Query OS/hardware lente (Night Light, ASUS ATKACPI) in background all'avvio
    {
        let uw_os = ui.as_weak();
        thread::spawn(move || {
            let nl = win_display::get_windows_night_light();
            let laptop = asus_laptop::detect_asus_laptop_info();
            let topo = win_display::query_display_topology();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw_os.upgrade() {
                    u.set_night_light_supported(true);
                    u.set_night_light_enabled(nl.enabled);
                    u.set_night_light_strength(nl.strength_pct);
                    u.set_win_display_topology(SharedString::from(topo));
                    u.set_asus_laptop_detected(laptop.is_asus_laptop);
                    u.set_asus_laptop_model(SharedString::from(laptop.model_name.as_str()));
                    u.set_asus_panel_od_sup(laptop.panel_overdrive_supported);
                    u.set_asus_panel_od_en(laptop.panel_overdrive_enabled);
                }
            });
        });
    }

    // Callback di resync hardware automatico da DDC worker (es. cambio GameVisual -> reload slider reali)
    {
        let uw_resync = ui.as_weak();
        ddc_engine.set_resync_callback(Arc::new(move |list| {
            let uw_c = uw_resync.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw_c.upgrade() {
                    push_monitors_to_ui(&u, &list, false);
                }
            });
        }));
    }

    // System Tray è gestito dal processo `--daemon` (Zero-Impact).
    // Thread listener risveglio Single-Instance UI (0% CPU bloccato su WaitForSingleObject)
    let wake_join_handle = if !wake_event.is_null() {
        let uw_wake = ui.as_weak();
        let sd_wake = Arc::clone(&shutting_down);
        let wv_wake = Arc::clone(&window_visible);
        let ev_int = wake_event as isize;
        Some(thread::spawn(move || {
            use windows_sys::Win32::Foundation::HANDLE;
            use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
            let ev_h = ev_int as HANDLE;
            loop {
                unsafe {
                    WaitForSingleObject(ev_h, INFINITE);
                }
                if sd_wake.load(Ordering::SeqCst) {
                    break;
                }
                let uw_c = uw_wake.clone();
                let wv_c = Arc::clone(&wv_wake);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw_c.upgrade() {
                        wv_c.store(true, Ordering::Relaxed);
                        show_and_focus_window(&u);
                    }
                });
            }
        }))
    } else {
        None
    };

    // Chiusura finestra -> termina il processo UI (0 MB VRAM / 0 MB UI RAM), lasciando vivo `--daemon` se close_to_tray
    let settings_close = Arc::clone(&settings_state);
    let ui_weak_close = ui.as_weak();
    let sd_close_req = Arc::clone(&shutting_down);
    let ddc_close = Arc::clone(&ddc_engine);
    let aoc_close = Arc::clone(&aoc_state);
    let pe_close = Arc::clone(&pending_edits);
    ui.window().on_close_requested(move || {
        let to_revert = pe_close.lock().unwrap_or_else(|e| e.into_inner()).take_all_to_revert();
        let had_reverts = !to_revert.is_empty();
        for (mid, key, baseline) in to_revert {
            apply_param_value_hw_and_ui(&ddc_close, &aoc_close, &ui_weak_close, mid as i32, &key, baseline, false);
        }
        if had_reverts {
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
        let close_to_tray = settings_close.lock().unwrap_or_else(|e| e.into_inner()).close_to_tray;
        if !close_to_tray {
            let _ = ipc::send_daemon_command(&ipc::DaemonCommand::ShutdownDaemon);
        }
        sd_close_req.store(true, Ordering::SeqCst);
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });

    // Callback barra superiore borderless: Riduci a icona (—)
    let ui_weak_min = ui.as_weak();
    let wv_min = Arc::clone(&window_visible);
    ui.on_minimize_window(move || {
        wv_min.store(false, Ordering::Relaxed);
        WINDOW_VISIBLE_GLOBAL.store(false, Ordering::Release);
        if let Some(u) = ui_weak_min.upgrade() {
            u.window().set_minimized(true);
            trim_process_working_set();
        }
    });

    // Callback barra superiore borderless: Chiudi / Minimizza nella System Tray (âœ•)
    let settings_btn_close = Arc::clone(&settings_state);
    let ui_weak_btn_close = ui.as_weak();
    let sd_btn_close = Arc::clone(&shutting_down);
    let ddc_btn_close = Arc::clone(&ddc_engine);
    let aoc_btn_close = Arc::clone(&aoc_state);
    let pe_btn_close = Arc::clone(&pending_edits);
    ui.on_close_window(move || {
        let to_revert = pe_btn_close.lock().unwrap_or_else(|e| e.into_inner()).take_all_to_revert();
        for (mid, key, baseline) in to_revert {
            apply_param_value_hw_and_ui(&ddc_btn_close, &aoc_btn_close, &ui_weak_btn_close, mid as i32, &key, baseline, false);
        }
        let close_to_tray = settings_btn_close.lock().unwrap().close_to_tray;
        if !close_to_tray {
            let _ = ipc::send_daemon_command(&ipc::DaemonCommand::ShutdownDaemon);
        }
        sd_btn_close.store(true, Ordering::SeqCst);
        let _ = slint::quit_event_loop();
    });

    // Callback: Anteprima VCP per parametri specifici (registra baseline finchÃ© non si salva)
    {
        let ddc_prev = Arc::clone(&ddc_engine);
        let aoc_prev = Arc::clone(&aoc_state);
        let pe_prev = Arc::clone(&pending_edits);
        let uw_prev = ui.as_weak();
        ui.on_set_vcp_preview(move |monitor_id, vcp_code, value| {
            let key = vcp_code_to_param_key(vcp_code);
            let default_v = pending_edits::default_value_for_param(&key);
            if let Some(u) = uw_prev.upgrade() {
                let baseline = read_ui_param_value(&u, monitor_id, &key);
                {
                    let mut pe = pe_prev.lock().unwrap_or_else(|e| e.into_inner());
                    pe.preview(monitor_id.max(0) as u32, &key, baseline, value, default_v);
                    sync_pending_flags_to_ui(&u, &pe);
                }
            }
            apply_param_value_hw_and_ui(&ddc_prev, &aoc_prev, &uw_prev, monitor_id, &key, value, false);
        });
    }

    // Callback: Ripristina valore di fabbrica (in anteprima)
    {
        let ddc_rst = Arc::clone(&ddc_engine);
        let aoc_rst = Arc::clone(&aoc_state);
        let pe_rst = Arc::clone(&pending_edits);
        let uw_rst = ui.as_weak();
        ui.on_reset_param(move |monitor_id, key| {
            let k = key.as_str();
            let default_v = pending_edits::default_value_for_param(k);
            let val = if let Some(u) = uw_rst.upgrade() {
                let baseline = read_ui_param_value(&u, monitor_id, k);
                let mut pe = pe_rst.lock().unwrap_or_else(|e| e.into_inner());
                let v = pe.reset_to_default(monitor_id.max(0) as u32, k, baseline, default_v);
                sync_pending_flags_to_ui(&u, &pe);
                v
            } else {
                default_v
            };
            apply_param_value_hw_and_ui(&ddc_rst, &aoc_rst, &uw_rst, monitor_id, k, val, false);
        });
    }

    // Callback: Indietro (annulla modifica pendente e ripristina baseline hardware)
    {
        let ddc_undo = Arc::clone(&ddc_engine);
        let aoc_undo = Arc::clone(&aoc_state);
        let pe_undo = Arc::clone(&pending_edits);
        let uw_undo = ui.as_weak();
        ui.on_undo_param(move |monitor_id, key| {
            let k = key.as_str();
            let baseline_opt = {
                let mut pe = pe_undo.lock().unwrap_or_else(|e| e.into_inner());
                let res = pe.undo(monitor_id.max(0) as u32, k);
                if let Some(u) = uw_undo.upgrade() {
                    sync_pending_flags_to_ui(&u, &pe);
                }
                res
            };
            if let Some(baseline) = baseline_opt {
                apply_param_value_hw_and_ui(&ddc_undo, &aoc_undo, &uw_undo, monitor_id, k, baseline, false);
            }
        });
    }

    // Callback: Salva (conferma definitivamente la modifica pendente)
    {
        let ddc_sv = Arc::clone(&ddc_engine);
        let aoc_sv = Arc::clone(&aoc_state);
        let pe_sv = Arc::clone(&pending_edits);
        let uw_sv = ui.as_weak();
        ui.on_save_param(move |monitor_id, key| {
            let k = key.as_str();
            let committed = {
                let mut pe = pe_sv.lock().unwrap_or_else(|e| e.into_inner());
                let res = pe.save(monitor_id.max(0) as u32, k);
                if let Some(u) = uw_sv.upgrade() {
                    sync_pending_flags_to_ui(&u, &pe);
                }
                res
            };
            if let Some(val) = committed {
                apply_param_value_hw_and_ui(&ddc_sv, &aoc_sv, &uw_sv, monitor_id, k, val, true);
            }
        });
    }

    // Callback: Annulla tutte le anteprime non salvate (cambio vista, monitor, chiusura app)
    {
        let ddc_rev = Arc::clone(&ddc_engine);
        let aoc_rev = Arc::clone(&aoc_state);
        let pe_rev = Arc::clone(&pending_edits);
        let uw_rev = ui.as_weak();
        ui.on_revert_all_pending(move || {
            let to_revert = {
                let mut pe = pe_rev.lock().unwrap_or_else(|e| e.into_inner());
                let items = pe.take_all_to_revert();
                if let Some(u) = uw_rev.upgrade() {
                    sync_pending_flags_to_ui(&u, &pe);
                }
                items
            };
            for (mid, key, baseline) in to_revert {
                apply_param_value_hw_and_ui(&ddc_rev, &aoc_rev, &uw_rev, mid as i32, &key, baseline, false);
            }
        });
    }

    // Callback: Modifica codice VCP ultra-veloce (Zero lag, invio asincrono coalesced)
    let ddc_vcp = Arc::clone(&ddc_engine);
    let ui_weak_vcp = ui.as_weak();
    ui.on_set_vcp(move |monitor_id, vcp_code, value| {
        if let Some(u) = ui_weak_vcp.upgrade() {
            let sync_all = u.get_sync_monitors();
            ddc_vcp.set_vcp_value(
                monitor_id.max(0) as usize,
                vcp_code.clamp(0, 255) as u8,
                value.max(0) as u32,
                sync_all,
            );

            // Sincronizza istantaneamente i modelli UI tra tutte le sezioni (Home, Dashboard, Presets)
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if sync_all || row.id == monitor_id {
                        if row.is_internal_wmi && vcp_code != 16 {
                            continue;
                        }
                        if sync_all && row.id != monitor_id {
                            let supported = match vcp_code {
                                16 => row.brightness_sup,
                                18 => row.contrast_sup,
                                135 => row.sharpness_sup,
                                138 => row.saturation_sup,
                                22 | 24 | 26 => row.rgb_sup,
                                20 => row.color_temp_sup,
                                98 => row.volume_sup,
                                96 => row.input_sup,
                                _ => true,
                            };
                            if !supported {
                                continue;
                            }
                        }
                        match vcp_code {
                            16 => row.brightness = value,
                            18 => row.contrast = value,
                            135 => {
                                row.sharpness = value;
                                if row.is_asus {
                                    row.vivid_pixel = value;
                                }
                            }
                            138 => row.saturation = value,
                            22 => row.red_gain = value,
                            24 => row.green_gain = value,
                            26 => row.blue_gain = value,
                            20 => row.color_temp = value,
                            98 => row.volume = value,
                            96 => row.input_source = value,
                            _ => {}
                        }
                        for j in 0..row.discovered_vcps.row_count() {
                            if let Some(mut dv) = row.discovered_vcps.row_data(j) {
                                if dv.code == vcp_code {
                                    dv.current = value;
                                    row.discovered_vcps.set_row_data(j, dv);
                                    break;
                                }
                            }
                        }
                        monitors_rc.set_row_data(i, row);

                        if u.get_selected_monitor_index() == i as i32 {
                            match vcp_code {
                                16 => u.set_current_brightness(value),
                                18 => u.set_current_contrast(value),
                                135 => u.set_current_sharpness(value),
                                138 => u.set_current_saturation(value),
                                22 => u.set_current_red_gain(value),
                                24 => u.set_current_green_gain(value),
                                26 => u.set_current_blue_gain(value),
                                98 => u.set_current_volume(value),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    });

    // Callback: Preset rapido (LuminositÃ  + Contrasto)
    let ddc_preset = Arc::clone(&ddc_engine);
    let ui_weak_preset = ui.as_weak();
    ui.on_apply_preset(move |monitor_id, lum, con| {
        if let Some(u) = ui_weak_preset.upgrade() {
            let sync_all = u.get_sync_monitors();
            ddc_preset.set_vcp_value(
                monitor_id as usize,
                ddc::VCP_BRIGHTNESS,
                lum as u32,
                sync_all,
            );
            ddc_preset.set_vcp_value(
                monitor_id as usize,
                ddc::VCP_CONTRAST,
                con as u32,
                sync_all,
            );

            // Sincronizza modelli UI
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if sync_all || row.id == monitor_id {
                        if row.brightness_sup {
                            row.brightness = lum;
                        }
                        if row.contrast_sup {
                            row.contrast = con;
                        }
                        monitors_rc.set_row_data(i, row);

                        if u.get_selected_monitor_index() == i as i32 {
                            if let Some(updated_row) = monitors_rc.row_data(i) {
                                u.set_current_brightness(updated_row.brightness);
                                u.set_current_contrast(updated_row.contrast);
                            }
                        }
                    }
                }
            }
        }
    });

    // Callback: Reset RGB al 50%
    let ddc_rgb = Arc::clone(&ddc_engine);
    let ui_weak_rgb = ui.as_weak();
    ui.on_reset_rgb(move |monitor_id| {
        if let Some(u) = ui_weak_rgb.upgrade() {
            let sync_all = u.get_sync_monitors();
            ddc_rgb.set_vcp_value(monitor_id as usize, ddc::VCP_RED_GAIN, 50, sync_all);
            ddc_rgb.set_vcp_value(monitor_id as usize, ddc::VCP_GREEN_GAIN, 50, sync_all);
            ddc_rgb.set_vcp_value(monitor_id as usize, ddc::VCP_BLUE_GAIN, 50, sync_all);

            // Sincronizza modelli UI
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if (sync_all || row.id == monitor_id) && row.rgb_sup {
                        row.red_gain = 50;
                        row.green_gain = 50;
                        row.blue_gain = 50;
                        monitors_rc.set_row_data(i, row);

                        if u.get_selected_monitor_index() == i as i32 {
                            u.set_current_red_gain(50);
                            u.set_current_green_gain(50);
                            u.set_current_blue_gain(50);
                        }
                    }
                }
            }
        }
    });

    // Callback: Rescan Monitor (2-phase: veloce + capabilities)
    let ddc_rescan = Arc::clone(&ddc_engine);
    let settings_rescan = Arc::clone(&settings_state);
    let ui_weak_rescan = ui.as_weak();
    ui.on_rescan_monitors(move || {
        let ddc_c = Arc::clone(&ddc_rescan);
        let s_c = Arc::clone(&settings_rescan);
        let uw = ui_weak_rescan.clone();
        thread::spawn(move || {
            let order = s_c.lock().unwrap_or_else(|e| e.into_inner()).monitor_order.clone();
            run_two_phase_scan(&ddc_c, &order, &uw, std::time::Duration::ZERO);
            let topo = win_display::query_display_topology();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw.upgrade() {
                    u.set_win_display_topology(SharedString::from(topo));
                }
            });
        });
    });

    // Tasto "Aggiorna" in alto: forza rilettura hardware DDC/CI + OS di tutti i monitor
    {
        let ddc_ref = Arc::clone(&ddc_engine);
        let uw_ref = ui.as_weak();
        let syncing_flag = Arc::new(AtomicBool::new(false));
        ui.on_refresh_live_state(move || {
            if syncing_flag.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(u) = uw_ref.upgrade() {
                u.set_is_syncing_live(true);
            }
            let ddc_c = Arc::clone(&ddc_ref);
            let uw_c = uw_ref.clone();
            let flag_c = Arc::clone(&syncing_flag);
            thread::spawn(move || {
                let updated = ddc_c.refresh_all_monitors_live();
                let nl = win_display::get_windows_night_light();
                let topo = win_display::query_display_topology();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw_c.upgrade() {
                        u.set_night_light_enabled(nl.enabled);
                        u.set_night_light_strength(nl.strength_pct);
                        u.set_win_display_topology(SharedString::from(topo));
                        push_monitors_to_ui(&u, &updated, false);
                        u.set_is_syncing_live(false);
                    }
                    flag_c.store(false, Ordering::SeqCst);
                });
            });
        });
    }

    // Callback: Riscansiona Capabilities MCCS / Brand VCP
    let ddc_caps = Arc::clone(&ddc_engine);
    let ui_weak_caps = ui.as_weak();
    ui.on_rescan_capabilities(move |_monitor_id| {
        let ddc_c = Arc::clone(&ddc_caps);
        let uw = ui_weak_caps.clone();
        if let Some(u) = uw.upgrade() {
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if row.ddc_supported && !row.is_internal_wmi {
                        row.vcps_probing = true;
                        monitors_rc.set_row_data(i, row);
                    }
                }
            }
        }
        thread::spawn(move || {
            let probed = ddc_c.probe_capabilities_for_all();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw.upgrade() {
                    push_monitors_to_ui(&u, &probed, false);
                }
            });
        });
    });

    // Callback: Frequenza di Aggiornamento Display Windows (Hz)
    let ddc_hz = Arc::clone(&ddc_engine);
    let ui_weak_hz = ui.as_weak();
    ui.on_set_refresh_rate(move |monitor_id, hz| {
        let ddc_c = Arc::clone(&ddc_hz);
        let uw = ui_weak_hz.clone();
        thread::spawn(move || {
            if let Ok(updated) = ddc_c.set_monitor_refresh_rate(monitor_id as usize, hz as u32) {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw.upgrade() {
                        push_monitors_to_ui(&u, &updated, false);
                    }
                });
            }
        });
    });

    // Callback: Toggle HDR Nativo Windows
    let ddc_hdr = Arc::clone(&ddc_engine);
    let ui_weak_hdr = ui.as_weak();
    ui.on_set_hdr_enabled(move |monitor_id, enabled| {
        let ddc_c = Arc::clone(&ddc_hdr);
        let uw = ui_weak_hdr.clone();
        thread::spawn(move || {
            if let Ok(updated) = ddc_c.set_monitor_hdr(monitor_id as usize, enabled) {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw.upgrade() {
                        push_monitors_to_ui(&u, &updated, false);
                    }
                });
            }
        });
    });

    // Callback: Calibrazione Software GDI LUT (Gamma, Warmth/Luce Blu, Contrasto, RGB)
    let ddc_lut = Arc::clone(&ddc_engine);
    let pe_lut = Arc::clone(&pending_edits);
    let ui_weak_lut = ui.as_weak();
    ui.on_set_software_lut(move |monitor_id, enabled, gamma, warmth, contrast, r, g, b| {
        let cfg = SoftwareLutSettings {
            enabled,
            gamma_pct: gamma.clamp(50, 200),
            warmth: warmth.clamp(0, 100),
            contrast_pct: contrast.clamp(50, 150),
            red_pct: r.clamp(50, 150),
            green_pct: g.clamp(50, 150),
            blue_pct: b.clamp(50, 150),
            ..Default::default()
        };
        if let Some(u) = ui_weak_lut.upgrade() {
            let monitors_rc = u.get_monitors();
            for i in 0..monitors_rc.row_count() {
                if let Some(mut row) = monitors_rc.row_data(i) {
                    if row.id == monitor_id {
                        let mid_u32 = monitor_id.max(0) as u32;
                        let mut pe = pe_lut.lock().unwrap_or_else(|e| e.into_inner());
                        if row.sw_gamma != cfg.gamma_pct {
                            pe.preview(mid_u32, "sw_gamma", row.sw_gamma, cfg.gamma_pct, 100);
                        }
                        if row.sw_warmth != cfg.warmth {
                            pe.preview(mid_u32, "sw_warmth", row.sw_warmth, cfg.warmth, 0);
                        }
                        if row.sw_contrast != cfg.contrast_pct {
                            pe.preview(mid_u32, "sw_contrast", row.sw_contrast, cfg.contrast_pct, 100);
                        }
                        if row.sw_red != cfg.red_pct {
                            pe.preview(mid_u32, "sw_red", row.sw_red, cfg.red_pct, 100);
                        }
                        if row.sw_green != cfg.green_pct {
                            pe.preview(mid_u32, "sw_green", row.sw_green, cfg.green_pct, 100);
                        }
                        if row.sw_blue != cfg.blue_pct {
                            pe.preview(mid_u32, "sw_blue", row.sw_blue, cfg.blue_pct, 100);
                        }
                        row.sw_lut_enabled = cfg.enabled;
                        row.sw_gamma = cfg.gamma_pct;
                        row.sw_warmth = cfg.warmth;
                        row.sw_contrast = cfg.contrast_pct;
                        row.sw_red = cfg.red_pct;
                        row.sw_green = cfg.green_pct;
                        row.sw_blue = cfg.blue_pct;
                        monitors_rc.set_row_data(i, row);
                        sync_pending_flags_to_ui(&u, &pe);
                        break;
                    }
                }
            }
        }
        let ddc_bg = Arc::clone(&ddc_lut);
        let mid = monitor_id.max(0) as usize;
        thread::spawn(move || {
            ddc_bg.update_software_lut(mid, cfg);
        });
    });

    // Callback: Ripristina Calibrazione Software LUT
    let ddc_lut_rst = Arc::clone(&ddc_engine);
    let ui_weak_lut_rst = ui.as_weak();
    ui.on_reset_software_lut(move |monitor_id| {
        let ddc_bg = Arc::clone(&ddc_lut_rst);
        let uw = ui_weak_lut_rst.clone();
        let mid = monitor_id.max(0) as usize;
        thread::spawn(move || {
            let updated = ddc_bg.reset_monitor_software_lut(mid);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw.upgrade() {
                    push_monitors_to_ui(&u, &updated, false);
                }
            });
        });
    });

    // Callback: Riordina Monitor da from_idx a to_idx con aggiornamento in-place dopo lo snap animato
    let ddc_move = Arc::clone(&ddc_engine);
    let settings_move = Arc::clone(&settings_state);
    let ui_weak_move = ui.as_weak();
    let sel_atomic_move = Arc::clone(&selected_monitor_atomic);
    ui.on_move_monitor(move |from_idx, to_idx| {
        if from_idx < 0 || to_idx < 0 || from_idx == to_idx {
            return;
        }
        let from_u = from_idx as usize;
        let to_u = to_idx as usize;
        let ddc_c = Arc::clone(&ddc_move);
        let settings_c = Arc::clone(&settings_move);
        let uw = ui_weak_move.clone();

        let max_len = ddc_c.monitor_count();
        if from_u >= max_len || to_u >= max_len {
            return;
        }

        let updated = ddc_c.reorder_monitors(from_u, to_u);
        let order: Vec<String> = updated
            .iter()
            .map(|m| format!("{} {}", m.brand, m.name))
            .collect();
        thread::spawn(move || {
            let mut s = settings_c.lock().unwrap_or_else(|e| e.into_inner());
            s.monitor_order = order;
            let _ = s.save();
        });

        if let Some(u) = uw.upgrade() {
            let monitors_rc = u.get_monitors();
            let count = monitors_rc.row_count();
            if from_u < count && to_u < count {
                let prev_sel_id = monitors_rc
                    .row_data(u.get_selected_monitor_index().max(0) as usize)
                    .map(|r| r.id);

                let lo = from_u.min(to_u);
                let hi = from_u.max(to_u);
                let mut rows: Vec<UiMonitor> = (lo..=hi)
                    .filter_map(|i| monitors_rc.row_data(i))
                    .collect();
                if rows.len() == hi - lo + 1 {
                    let picked = rows.remove(from_u - lo);
                    rows.insert(to_u - lo, picked);
                    for (offset, item) in rows.into_iter().enumerate() {
                        monitors_rc.set_row_data(lo + offset, item);
                    }
                }

                if let Some(sel_id) = prev_sel_id {
                    for i in 0..monitors_rc.row_count() {
                        if monitors_rc.row_data(i).is_some_and(|r| r.id == sel_id) {
                            u.set_selected_monitor_index(i as i32);
                            sel_atomic_move.store(i, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                u.invoke_sync_current_values();
            }
        }
    });

    // Callback: Salvataggio Impostazioni (Zero RAM Overhead)
    let settings_presets = Arc::clone(&settings_state);
    let ui_weak_presets = ui.as_weak();
    ui.on_set_monitor_brightness_presets(move |monitor_id, p1, p2, p3, p4| {
        let p1 = p1.clamp(0, 100);
        let p2 = p2.clamp(0, 100);
        let p3 = p3.clamp(0, 100);
        let p4 = p4.clamp(0, 100);
        let mut monitor_name: Option<String> = None;
        if let Some(u) = ui_weak_presets.upgrade() {
            let rc = u.get_monitors();
            for i in 0..rc.row_count() {
                if let Some(mut row) = rc.row_data(i) {
                    if row.id == monitor_id {
                        row.bright_preset_1 = p1;
                        row.bright_preset_2 = p2;
                        row.bright_preset_3 = p3;
                        row.bright_preset_4 = p4;
                        monitor_name = Some(row.name.to_string());
                        rc.set_row_data(i, row);
                    }
                }
            }
        }
        if let Some(name) = monitor_name {
            let vals = [p1 as u8, p2 as u8, p3 as u8, p4 as u8];
            if let Some(lock) = MONITOR_BRIGHT_PRESETS.get() {
                if let Ok(mut map) = lock.lock() {
                    map.insert(name.clone(), vals);
                }
            }
            let snapshot = {
                let mut s = settings_presets.lock().unwrap_or_else(|e| e.into_inner());
                s.monitor_brightness_presets.insert(name, vals.to_vec());
                s.clone()
            };
            thread::spawn(move || {
                let _ = snapshot.save();
            });
        }
    });

    let settings_save = Arc::clone(&settings_state);
    let ui_weak_save = ui.as_weak();
    let sel_atomic_save = Arc::clone(&selected_monitor_atomic);
    ui.on_save_settings(move || {
        if let Some(u) = ui_weak_save.upgrade() {
            sel_atomic_save.store(u.get_selected_monitor_index().max(0) as usize, Ordering::Relaxed);
            let (snapshot, autostart_changed) = {
                let mut s = settings_save.lock().unwrap_or_else(|e| e.into_inner());
                let prev_autostart = s.start_with_windows;
                s.language = u.get_lang().to_string();
                s.accent_palette = u.get_accent_palette().to_string();
                s.glow_style = u.get_glow_style().to_string();
                s.layout_density = u.get_layout_density().to_string();
                s.layout_mode = u.get_layout_mode().to_string();
                s.sync_monitors = u.get_sync_monitors();
                s.hide_unsupported = u.get_hide_unsupported();
                s.close_to_tray = u.get_close_to_tray();
                s.start_with_windows = u.get_start_with_windows();
                s.auto_check_updates = u.get_auto_check_updates();
                s.animations_enabled = u.get_animations_enabled();
                let changed = prev_autostart != s.start_with_windows;
                (s.clone(), changed)
            };
            thread::spawn(move || {
                let _ = snapshot.save();
                if autostart_changed {
                    snapshot.apply_autostart();
                }
            });
        }
    });

    // Callback: Verifica Aggiornamenti GitHub
    let ui_weak_upd = ui.as_weak();
    let dl_store_upd = Arc::clone(&latest_download_url);
    let chk_busy = Arc::clone(&update_checking);
    let dl_busy_chk = Arc::clone(&update_downloading);
    ui.on_check_updates(move || {
        if chk_busy.load(Ordering::SeqCst) || dl_busy_chk.load(Ordering::SeqCst) {
            return;
        }
        chk_busy.store(true, Ordering::SeqCst);
        if let Some(u) = ui_weak_upd.upgrade() {
            let is_en = u.get_lang() == "en";
            u.set_update_checking(true);
            u.set_update_failed(false);
            u.set_update_status_text(SharedString::from(if is_en {
                "Checking GitHub releases..."
            } else {
                "Verifica release su GitHub in corso..."
            }));
        }
        let uw = ui_weak_upd.clone();
        let dl_s = Arc::clone(&dl_store_upd);
        let chk_flag = Arc::clone(&chk_busy);
        thread::spawn(move || {
            let res = updater::check_for_updates();
            *dl_s.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingUpdateMeta {
                download_url: res.download_url.clone(),
                html_url: res.html_url.clone(),
                download_size: res.download_size,
                expected_sha256: res.expected_sha256.clone(),
            });
            chk_flag.store(false, Ordering::SeqCst);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw.upgrade() {
                    u.set_update_checking(false);
                    u.set_update_available(res.update_available);
                    u.set_latest_version(SharedString::from(res.latest_version.as_str()));
                    u.set_update_status_text(SharedString::from(res.status_message.as_str()));
                }
            });
        });
    });

    // Callback: Annulla Download Aggiornamento
    let cancel_flag_cb = Arc::clone(&update_cancel_flag);
    let ui_weak_cancel = ui.as_weak();
    ui.on_cancel_update(move || {
        cancel_flag_cb.store(true, Ordering::SeqCst);
        if let Some(u) = ui_weak_cancel.upgrade() {
            let is_en = u.get_lang() == "en";
            u.set_update_progress_phase(SharedString::from(if is_en {
                "Canceling download..."
            } else {
                "Annullamento download..."
            }));
        }
    });

    // Callback: Installa Aggiornamento
    let dl_store_inst = Arc::clone(&latest_download_url);
    let ui_weak_inst = ui.as_weak();
    let dl_busy_inst = Arc::clone(&update_downloading);
    let chk_busy_inst = Arc::clone(&update_checking);
    let cancel_flag_inst = Arc::clone(&update_cancel_flag);
    let restart_store_inst = Arc::clone(&restart_after_exit);
    ui.on_install_update(move || {
        if dl_busy_inst.load(Ordering::SeqCst) || chk_busy_inst.load(Ordering::SeqCst) {
            return;
        }
        let info = dl_store_inst.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(PendingUpdateMeta {
            download_url,
            html_url,
            download_size: expected_size,
            expected_sha256,
        }) = info
        {
            if let Some(url) = download_url {
                dl_busy_inst.store(true, Ordering::SeqCst);
                cancel_flag_inst.store(false, Ordering::SeqCst);

                let target_ver = if let Some(u) = ui_weak_inst.upgrade() {
                    let en = u.get_lang() == "en";
                    let ver = u.get_latest_version().to_string();
                    u.set_update_downloading(true);
                    u.set_update_installing(false);
                    u.set_update_ready_to_restart(false);
                    u.set_update_failed(false);
                    u.set_update_progress(0.0);
                    u.set_update_indeterminate(expected_size == 0);
                    u.set_update_progress_phase(SharedString::from(if en {
                        format!("Phase 2/3 · Downloading v{}...", ver)
                    } else {
                        format!("Fase 2/3 · Download v{}...", ver)
                    }));
                    u.set_update_progress_detail(SharedString::from(
                        updater::format_progress_detail(0, expected_size, 0.0),
                    ));
                    u.set_update_status_text(SharedString::from(if en {
                        format!("Downloading Monitor Manager v{}...", ver)
                    } else {
                        format!("Download Monitor Manager v{} in corso...", ver)
                    }));
                    ver
                } else {
                    String::new()
                };

                let uw = ui_weak_inst.clone();
                let dl_busy_done = Arc::clone(&dl_busy_inst);
                let cancel_flag_bg = Arc::clone(&cancel_flag_inst);
                let restart_bg = Arc::clone(&restart_store_inst);

                thread::spawn(move || {
                    let uw_prog = uw.clone();
                    let ver_prog = target_ver.clone();
                    let ver_cb = ver_prog.clone();
                    let result = updater::perform_self_update_with_progress(
                        &url,
                        &ver_prog,
                        expected_size,
                        expected_sha256.as_deref(),
                        &cancel_flag_bg,
                        move |prog| {
                            let uw_ui = uw_prog.clone();
                            let ver_str = ver_cb.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw_ui.upgrade() {
                                    let en = u.get_lang() == "en";
                                    match prog.phase {
                                        updater::UpdatePhase::Downloading => {
                                            u.set_update_downloading(true);
                                            u.set_update_installing(false);
                                            u.set_update_indeterminate(prog.total_bytes == 0);
                                            u.set_update_progress(prog.fraction);
                                            u.set_update_progress_phase(SharedString::from(
                                                if en {
                                                    format!("Phase 2/3 · Downloading v{}...", ver_str)
                                                } else {
                                                    format!("Fase 2/3 · Download v{}...", ver_str)
                                                },
                                            ));
                                            u.set_update_progress_detail(SharedString::from(
                                                updater::format_progress_detail(
                                                    prog.downloaded_bytes,
                                                    prog.total_bytes,
                                                    prog.speed_bps,
                                                ),
                                            ));
                                        }
                                        updater::UpdatePhase::Installing => {
                                            u.set_update_downloading(false);
                                            u.set_update_installing(true);
                                            u.set_update_indeterminate(false);
                                            u.set_update_progress(1.0);
                                            u.set_update_progress_phase(SharedString::from(
                                                if en {
                                                    "Phase 3/3 · Preparing update...".to_string()
                                                } else {
                                                    "Fase 3/3 · Preparazione aggiornamento...".to_string()
                                                },
                                            ));
                                            u.set_update_progress_detail(SharedString::from(
                                                updater::format_progress_detail(
                                                    prog.downloaded_bytes,
                                                    prog.total_bytes,
                                                    0.0,
                                                ),
                                            ));
                                            u.set_update_status_text(SharedString::from(if en {
                                                format!("Staging v{}...", ver_str)
                                            } else {
                                                format!("Preparazione v{} in corso...", ver_str)
                                            }));
                                        }
                                    }
                                }
                            });
                        },
                    );

                    match result {
                        Ok(target_exe) => {
                            *restart_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(target_exe);
                            dl_busy_done.store(false, Ordering::SeqCst);
                            let uw_done = uw.clone();
                            let ver_done = target_ver.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw_done.upgrade() {
                                    let en = u.get_lang() == "en";
                                    u.set_update_downloading(false);
                                    u.set_update_installing(false);
                                    u.set_update_ready_to_restart(true);
                                    u.set_update_indeterminate(false);
                                    u.set_update_progress(1.0);
                                    u.set_update_progress_phase(SharedString::from(if en {
                                        "Phase 3/3 · Ready to restart"
                                    } else {
                                        "Fase 3/3 · Pronto al riavvio"
                                    }));
                                    u.set_update_status_text(SharedString::from(if en {
                                        format!("v{} downloaded and staged. Click Restart Now to apply.", ver_done)
                                    } else {
                                        format!("v{} scaricata e pronta. Premi Riavvia Ora per applicare.", ver_done)
                                    }));
                                    u.set_show_update_modal(true);
                                }
                            });
                        }
                        Err(err) => {
                            dl_busy_done.store(false, Ordering::SeqCst);
                            let cancelled = err.contains("annullato") || err.contains("canceled");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw.upgrade() {
                                    let en = u.get_lang() == "en";
                                    u.set_update_downloading(false);
                                    u.set_update_installing(false);
                                    u.set_update_indeterminate(false);
                                    u.set_update_progress(0.0);
                                    u.set_update_progress_phase(SharedString::from(""));
                                    u.set_update_progress_detail(SharedString::from(""));
                                    if cancelled {
                                        u.set_update_failed(false);
                                        u.set_update_status_text(SharedString::from(if en {
                                            format!(
                                                "Download canceled. Update v{} ready to retry.",
                                                u.get_latest_version()
                                            )
                                        } else {
                                            format!(
                                                "Download annullato. Aggiornamento v{} pronto.",
                                                u.get_latest_version()
                                            )
                                        }));
                                    } else {
                                        u.set_update_failed(true);
                                        u.set_update_status_text(SharedString::from(err.as_str()));
                                    }
                                }
                            });
                        }
                    }
                });
            } else {
                open_trusted_release_url(&html_url);
            }
        }
    });

    // Callback: Riavvia App per applicare aggiornamento giÃ  scaricato
    let sd_restart_btn = Arc::clone(&shutting_down);
    ui.on_restart_for_update(move || {
        sd_restart_btn.store(true, Ordering::SeqCst);
        let _ = slint::quit_event_loop();
    });

    // =========================================================================
    // AOC G-MENU SUITE & DISPLAY WINDOWS CALLBACKS
    // =========================================================================
    {
        let ddc_dm = Arc::clone(&ddc_engine);
        let uw_dm = ui.as_weak();
        ui.on_set_display_mode(move |monitor_id, w, h, hz| {
            let ddc_c = Arc::clone(&ddc_dm);
            let uw_c = uw_dm.clone();
            thread::spawn(move || {
                if let Ok(updated) = ddc_c.set_monitor_display_mode(monitor_id as usize, w as u32, h as u32, hz as u32) {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_c.upgrade() {
                            push_monitors_to_ui(&u, &updated, false);
                        }
                    });
                }
            });
        });
    }

    {
        let ddc_or = Arc::clone(&ddc_engine);
        let uw_or = ui.as_weak();
        ui.on_set_orientation(move |monitor_id, deg| {
            let ddc_c = Arc::clone(&ddc_or);
            let uw_c = uw_or.clone();
            thread::spawn(move || {
                if let Ok(updated) = ddc_c.set_monitor_orientation(monitor_id as usize, deg as u32) {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_c.upgrade() {
                            push_monitors_to_ui(&u, &updated, false);
                        }
                    });
                }
            });
        });
    }

    {
        let aoc_sel = Arc::clone(&aoc_state);
        let aoc_bk = Arc::clone(&aoc_session_backup);
        let ddc_sel = Arc::clone(&ddc_engine);
        let uw_sel = ui.as_weak();
        ui.on_aoc_select_profile(move |id| {
            let prof = {
                let mut cfg = aoc_sel.lock().unwrap_or_else(|e| e.into_inner());
                if cfg.profiles.iter().any(|p| p.id == id.as_str()) {
                    cfg.active_profile_id = id.to_string();
                    cfg.save();
                }
                let p = cfg.active_profile().cloned().unwrap_or_default();
                if let Some(u) = uw_sel.upgrade() {
                    sync_aoc_config_to_ui(&u, &cfg);
                }
                p
            };
            *aoc_bk.lock().unwrap_or_else(|e| e.into_inner()) = Some(prof.clone());
            if let Some(u) = uw_sel.upgrade() {
                if let Some(cm) = active_ui_monitor(&u) {
                    if cm.is_aoc {
                        let mid = cm.id.max(0) as usize;
                        let slot = prof.slot(prof.game_mode);
                        apply_aoc_slot_to_monitor(&ddc_sel, mid, slot, &uw_sel);
                        let rc = u.get_monitors();
                        for i in 0..rc.row_count() {
                            if let Some(mut r) = rc.row_data(i) {
                                if r.id == cm.id {
                                    r.aoc_game_mode = prof.game_mode;
                                    rc.set_row_data(i, r);
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_cr = Arc::clone(&aoc_state);
        let uw_cr = ui.as_weak();
        ui.on_aoc_create_profile(move |name| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let mut cfg = aoc_cr.lock().unwrap_or_else(|e| e.into_inner());
            let mut idx = cfg.profiles.len() + 1;
            let id = loop {
                let cand = format!("profile_{}", idx);
                if !cfg.profiles.iter().any(|p| p.id == cand) {
                    break cand;
                }
                idx += 1;
            };
            let mut new_prof = cfg.active_profile().cloned().unwrap_or_default();
            new_prof.id = id.clone();
            new_prof.name = trimmed.to_uppercase();
            cfg.profiles.push(new_prof);
            cfg.active_profile_id = id;
            cfg.save();
            if let Some(u) = uw_cr.upgrade() {
                sync_aoc_config_to_ui(&u, &cfg);
            }
        });
    }

    {
        let aoc_rn = Arc::clone(&aoc_state);
        let uw_rn = ui.as_weak();
        ui.on_aoc_rename_profile(move |id, name| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return;
            }
            let mut cfg = aoc_rn.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = cfg.profiles.iter_mut().find(|p| p.id == id.as_str()) {
                p.name = trimmed.to_uppercase();
                cfg.save();
            }
            if let Some(u) = uw_rn.upgrade() {
                sync_aoc_config_to_ui(&u, &cfg);
            }
        });
    }

    {
        let aoc_imp = Arc::clone(&aoc_state);
        let ddc_imp = Arc::clone(&ddc_engine);
        let uw_imp = ui.as_weak();
        ui.on_aoc_import_profile(move |monitor_id| {
            let aoc_c = Arc::clone(&aoc_imp);
            let ddc_c = Arc::clone(&ddc_imp);
            let uw_c = uw_imp.clone();
            thread::spawn(move || {
                if let Some(path) = win_system::pick_open_file(
                    "Importa Profilo AOC (JSON)",
                    &[("AOC Profile JSON (*.json)", "*.json")],
                ) {
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        if let Ok(mut prof) = serde_json::from_str::<AocProfile>(&raw) {
                            let mut cfg = aoc_c.lock().unwrap_or_else(|e| e.into_inner());
                            let mut idx = cfg.profiles.len() + 1;
                            prof.id = loop {
                                let cand = format!("profile_{}", idx);
                                if !cfg.profiles.iter().any(|p| p.id == cand) {
                                    break cand;
                                }
                                idx += 1;
                            };
                            let pid = prof.id.clone();
                            let gm = prof.game_mode;
                            let slot = prof.slot(gm).clone();
                            cfg.profiles.push(prof);
                            cfg.active_profile_id = pid;
                            cfg.save();
                            let cfg_clone = cfg.clone();
                            drop(cfg);
                            let uw_ui = uw_c.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw_ui.upgrade() {
                                    sync_aoc_config_to_ui(&u, &cfg_clone);
                                    let rc = u.get_monitors();
                                    for i in 0..rc.row_count() {
                                        if let Some(mut r) = rc.row_data(i) {
                                            if r.id == monitor_id {
                                                r.aoc_game_mode = gm;
                                                rc.set_row_data(i, r);
                                            }
                                        }
                                    }
                                }
                            });
                            apply_aoc_slot_to_monitor(&ddc_c, monitor_id.max(0) as usize, &slot, &uw_c);
                        }
                    }
                }
            });
        });
    }

    {
        let aoc_exp = Arc::clone(&aoc_state);
        ui.on_aoc_export_profile(move |_monitor_id| {
            let prof = aoc_exp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_profile()
                .cloned()
                .unwrap_or_default();
            let default_name = format!("{}_aoc_profile.json", prof.name.replace([' ', '/', '\\', ':'], "_"));
            thread::spawn(move || {
                if let Some(path) = win_system::pick_save_file(
                    "Esporta Profilo AOC (JSON)",
                    &default_name,
                    &[("AOC Profile JSON (*.json)", "*.json")],
                ) {
                    if let Ok(json) = serde_json::to_string_pretty(&prof) {
                        let _ = std::fs::write(path, json);
                    }
                }
            });
        });
    }

    {
        let aoc_can = Arc::clone(&aoc_state);
        let aoc_bk = Arc::clone(&aoc_session_backup);
        let ddc_can = Arc::clone(&ddc_engine);
        let uw_can = ui.as_weak();
        ui.on_aoc_cancel_changes(move |monitor_id| {
            if let Some(prev) = aoc_bk.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                {
                    let mut cfg = aoc_can.lock().unwrap_or_else(|e| e.into_inner());
                    let active = cfg.active_profile_mut();
                    *active = prev.clone();
                    cfg.save();
                }
                let slot = prev.slot(prev.game_mode);
                apply_aoc_slot_to_monitor(&ddc_can, monitor_id.max(0) as usize, slot, &uw_can);
                if let Some(u) = uw_can.upgrade() {
                    let rc = u.get_monitors();
                    for i in 0..rc.row_count() {
                        if let Some(mut r) = rc.row_data(i) {
                            if r.id == monitor_id {
                                r.aoc_game_mode = prev.game_mode;
                                rc.set_row_data(i, r);
                            }
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_sav = Arc::clone(&aoc_state);
        let aoc_bk = Arc::clone(&aoc_session_backup);
        ui.on_aoc_save_profile(move |_monitor_id| {
            let cfg = aoc_sav.lock().unwrap_or_else(|e| e.into_inner());
            cfg.save();
            *aoc_bk.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(cfg.active_profile().cloned().unwrap_or_default());
        });
    }

    {
        let aoc_rst = Arc::clone(&aoc_state);
        let aoc_bk = Arc::clone(&aoc_session_backup);
        let ddc_rst = Arc::clone(&ddc_engine);
        let uw_rst = ui.as_weak();
        ui.on_aoc_reset_all(move |monitor_id| {
            let mid = monitor_id.max(0) as usize;
            ddc_rst.send_discrete_vcp(mid, aocvcp::COLOR_RESET, 1);
            ddc_rst.set_vcp_value(mid, aocvcp::BRIGHTNESS, 90, false);
            ddc_rst.set_vcp_value(mid, aocvcp::CONTRAST, 50, false);
            ddc_rst.send_discrete_vcp(mid, aocvcp::ECO_MODE, 0);
            ddc_rst.send_discrete_vcp(mid, aocvcp::DCR, 0);
            if let Some(mon) = ddc_rst.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if mon.aoc.dial_point_hw {
                    ddc_rst.send_discrete_vcp(mid, aocvcp::DIAL_POINT, 0);
                }
            }
            ddc_rst.update_aoc_state(mid, |aoc| {
                aoc.game_mode = 7;
                aoc.shadow_control = 50;
                aoc.game_color = 10;
                aoc.dcb_mode = 0;
                aoc.overdrive = 2;
                aoc.gamma_mode = 0;
                aoc.low_blue_mode = 0;
                aoc.eco_mode = 0;
                aoc.dcr_enabled = false;
                aoc.frame_counter_pos = 0;
                aoc.dial_point_enabled = false;
                None
            });
            ddc_rst.reset_monitor_software_lut(mid);
            let def = AocProfile::default();
            {
                let mut cfg = aoc_rst.lock().unwrap_or_else(|e| e.into_inner());
                let cur = cfg.active_profile_mut();
                let keep_id = cur.id.clone();
                let keep_name = cur.name.clone();
                *cur = def;
                cur.id = keep_id;
                cur.name = keep_name;
                let cur_clone = cur.clone();
                cfg.save();
                *aoc_bk.lock().unwrap_or_else(|e| e.into_inner()) = Some(cur_clone);
            }
            if let Some(u) = uw_rst.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.brightness = 90;
                            r.contrast = 50;
                            r.color_temp = 5;
                            r.red_gain = 50;
                            r.green_gain = 50;
                            r.blue_gain = 50;
                            r.sw_lut_enabled = false;
                            r.aoc_game_mode = 7;
                            r.aoc_shadow_control = 50;
                            r.aoc_game_color = 10;
                            r.aoc_dcb_mode = 0;
                            r.aoc_overdrive = 2;
                            r.aoc_gamma_mode = 0;
                            r.aoc_low_blue = 0;
                            r.aoc_eco_mode = 0;
                            r.aoc_dcr = false;
                            r.aoc_frame_counter_pos = 0;
                            r.aoc_dial_point = false;
                            rc.set_row_data(i, r);
                        }
                    }
                }
                u.invoke_sync_current_values();
            }
        });
    }

    {
        let aoc_gm = Arc::clone(&aoc_state);
        let ddc_gm = Arc::clone(&ddc_engine);
        let uw_gm = ui.as_weak();
        ui.on_aoc_set_game_mode(move |monitor_id, mode| {
            let mid = monitor_id as usize;
            let slot = {
                let mut cfg = aoc_gm.lock().unwrap();
                let p = cfg.active_profile_mut();
                p.game_mode = mode;
                let s = if (1..=3).contains(&mode) {
                    AocAdvancedSlot::preset_for_mode(mode)
                } else {
                    p.slot(mode).clone()
                };
                cfg.save();
                s
            };
            if let Some(mon) = ddc_gm.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if mon.aoc.game_mode_hw {
                    ddc_gm.send_discrete_vcp(mid, aocvcp::GAME_MODE, mode.max(0) as u32);
                }
            }
            apply_aoc_slot_to_monitor(&ddc_gm, mid, &slot, &uw_gm);
            if let Some(u) = uw_gm.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_game_mode = mode;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_sl = Arc::clone(&aoc_state);
        let ddc_sl = Arc::clone(&ddc_engine);
        let uw_sl = ui.as_weak();
        ui.on_aoc_select_adv_slot(move |monitor_id, slot_idx| {
            let slot = {
                let mut cfg = aoc_sl.lock().unwrap();
                let p = cfg.active_profile_mut();
                p.game_mode = slot_idx;
                let s = p.slot(slot_idx).clone();
                cfg.save();
                s
            };
            apply_aoc_slot_to_monitor(&ddc_sl, monitor_id as usize, &slot, &uw_sl);
            if let Some(u) = uw_sl.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_game_mode = slot_idx;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_st = Arc::clone(&aoc_state);
        let ddc_st = Arc::clone(&ddc_engine);
        let pe_st = Arc::clone(&pending_edits);
        let uw_st = ui.as_weak();
        ui.on_aoc_set_setting(move |monitor_id, key, val| {
            let mid = monitor_id.max(0) as usize;
            let k = key.as_str();
            let param_key = match k {
                "shadow_control" => Some("aoc_shadow_control"),
                "game_color" => Some("aoc_game_color"),
                "dcb_mode" => Some("aoc_dcb_mode"),
                "overdrive" => Some("aoc_overdrive"),
                "gamma" => Some("aoc_gamma_mode"),
                _ => None,
            };
            if let Some(pk) = param_key {
                if let Some(u) = uw_st.upgrade() {
                    let baseline = read_ui_param_value(&u, monitor_id, pk);
                    let default_v = pending_edits::default_value_for_param(pk);
                    let mut pe = pe_st.lock().unwrap_or_else(|e| e.into_inner());
                    pe.preview(monitor_id.max(0) as u32, pk, baseline, val, default_v);
                    sync_pending_flags_to_ui(&u, &pe);
                }
            }
            let cfg_snap = {
                let mut cfg = aoc_st.lock().unwrap_or_else(|e| e.into_inner());
                let p = cfg.active_profile_mut();
                let gm = p.game_mode;
                let slot = p.slot_mut(gm);
                match k {
                    "shadow_control" => slot.shadow_control = val,
                    "game_color" => slot.game_color = val,
                    "brightness" => slot.brightness = val,
                    "contrast" => slot.contrast = val,
                    "color_temp" => slot.color_temp = val,
                    "red" => slot.red_gain = val,
                    "green" => slot.green_gain = val,
                    "blue" => slot.blue_gain = val,
                    "dcb_mode" => slot.dcb_mode = val,
                    "overdrive" => slot.overdrive = val,
                    "gamma" => slot.gamma_mode = val,
                    _ => {}
                }
                cfg.clone()
            };
            thread::spawn(move || {
                cfg_snap.save();
            });

            match k {
                "brightness" => ddc_st.set_vcp_value(mid, aocvcp::BRIGHTNESS, val.max(0) as u32, false),
                "contrast" => ddc_st.set_vcp_value(mid, aocvcp::CONTRAST, val.max(0) as u32, false),
                "color_temp" => ddc_st.send_discrete_vcp(mid, aocvcp::COLOR_PRESET, val.max(1) as u32),
                "red" => ddc_st.set_vcp_value(mid, aocvcp::RED_GAIN, val.max(0) as u32, false),
                "green" => ddc_st.set_vcp_value(mid, aocvcp::GREEN_GAIN, val.max(0) as u32, false),
                "blue" => ddc_st.set_vcp_value(mid, aocvcp::BLUE_GAIN, val.max(0) as u32, false),
                "shadow_control" | "game_color" | "dcb_mode" | "overdrive" | "gamma" => {
                    let key_owned = k.to_string();
                    let ddc_bg = Arc::clone(&ddc_st);
                    thread::spawn(move || {
                        let mut hw_vcp: Option<(u8, u32)> = None;
                        ddc_bg.update_aoc_state(mid, |aoc| {
                            let mut needs_lut = false;
                            match key_owned.as_str() {
                                "shadow_control" => {
                                    aoc.shadow_control = val;
                                    if aoc.shadow_control_hw {
                                        hw_vcp = Some((aocvcp::SHADOW_CONTROL, val.max(0) as u32));
                                    } else {
                                        needs_lut = true;
                                    }
                                }
                                "game_color" => {
                                    aoc.game_color = val;
                                    if aoc.game_color_hw {
                                        hw_vcp = Some((aocvcp::SATURATION, (val * 5).clamp(0, 100) as u32));
                                    } else {
                                        needs_lut = true;
                                    }
                                }
                                "dcb_mode" => {
                                    aoc.dcb_mode = val;
                                    if aoc.dcb_hw {
                                        hw_vcp = Some((aocvcp::DCB_MODE, val.max(0) as u32));
                                    } else {
                                        needs_lut = true;
                                    }
                                }
                                "overdrive" => {
                                    aoc.overdrive = val;
                                    if aoc.overdrive_hw {
                                        hw_vcp = Some((aocvcp::OVERDRIVE, val.max(0) as u32));
                                    }
                                }
                                "gamma" => {
                                    aoc.gamma_mode = val;
                                    if aoc.gamma_hw {
                                        hw_vcp = Some((aocvcp::GAMMA, val.max(0) as u32));
                                    } else {
                                        needs_lut = true;
                                    }
                                }
                                _ => {}
                            }
                            if needs_lut {
                                Some(aoc_vcp::build_lut_from_aoc_state(aoc))
                            } else {
                                None
                            }
                        });
                        if let Some((code, v)) = hw_vcp {
                            if code == aocvcp::SHADOW_CONTROL || code == aocvcp::SATURATION {
                                ddc_bg.set_vcp_value(mid, code, v, false);
                            } else {
                                ddc_bg.send_discrete_vcp(mid, code, v);
                            }
                        }
                    });
                }
                _ => {}
            }

            if let Some(u) = uw_st.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            match k {
                                "shadow_control" => r.aoc_shadow_control = val,
                                "game_color" => r.aoc_game_color = val,
                                "brightness" => r.brightness = val,
                                "contrast" => r.contrast = val,
                                "color_temp" => r.color_temp = val,
                                "red" => r.red_gain = val,
                                "green" => r.green_gain = val,
                                "blue" => r.blue_gain = val,
                                "dcb_mode" => r.aoc_dcb_mode = val,
                                "overdrive" => r.aoc_overdrive = val,
                                "gamma" => r.aoc_gamma_mode = val,
                                _ => {}
                            }
                            rc.set_row_data(i, r);
                        }
                    }
                }
                u.invoke_sync_current_values();
            }
        });
    }

    {
        let aoc_lb = Arc::clone(&aoc_state);
        let ddc_lb = Arc::clone(&ddc_engine);
        let pe_lb = Arc::clone(&pending_edits);
        let uw_lb = ui.as_weak();
        ui.on_aoc_set_low_blue(move |monitor_id, mode| {
            let mid = monitor_id.max(0) as usize;
            if let Some(u) = uw_lb.upgrade() {
                let baseline = read_ui_param_value(&u, monitor_id, "aoc_low_blue");
                let mut pe = pe_lb.lock().unwrap_or_else(|e| e.into_inner());
                pe.preview(monitor_id.max(0) as u32, "aoc_low_blue", baseline, mode, 0);
                sync_pending_flags_to_ui(&u, &pe);
            }
            {
                let mut cfg = aoc_lb.lock().unwrap_or_else(|e| e.into_inner());
                cfg.active_profile_mut().low_blue_mode = mode;
            }
            let ddc_bg = Arc::clone(&ddc_lb);
            thread::spawn(move || {
                let mut hw = false;
                ddc_bg.update_aoc_state(mid, |aoc| {
                    aoc.low_blue_mode = mode;
                    hw = aoc.low_blue_hw;
                    if hw {
                        None
                    } else {
                        Some(aoc_vcp::build_lut_from_aoc_state(aoc))
                    }
                });
                if hw {
                    ddc_bg.send_discrete_vcp(mid, aocvcp::LOW_BLUE, mode.max(0) as u32);
                }
            });
            if let Some(u) = uw_lb.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_low_blue = mode;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_ec = Arc::clone(&aoc_state);
        let ddc_ec = Arc::clone(&ddc_engine);
        let uw_ec = ui.as_weak();
        ui.on_aoc_set_eco_mode(move |monitor_id, mode| {
            let mid = monitor_id as usize;
            {
                let mut cfg = aoc_ec.lock().unwrap();
                cfg.active_profile_mut().eco_mode = mode;
                cfg.save();
            }
            if let Some(mon) = ddc_ec.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                let vcp_val = mon.aoc.eco_ui_to_vcp(mode);
                ddc_ec.send_discrete_vcp(mid, aocvcp::ECO_MODE, vcp_val);
            }
            if let Some(u) = uw_ec.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_eco_mode = mode;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_eb = Arc::clone(&aoc_state);
        let uw_eb = ui.as_weak();
        ui.on_aoc_set_ext_brightness(move |_monitor_id, enabled, day, evening, night| {
            let mut cfg = aoc_eb.lock().unwrap();
            cfg.extended_brightness_enabled = enabled;
            cfg.day_brightness = day.clamp(0, 100);
            cfg.evening_brightness = evening.clamp(0, 100);
            cfg.night_brightness = night.clamp(0, 100);
            cfg.save();
            if let Some(u) = uw_eb.upgrade() {
                sync_aoc_config_to_ui(&u, &cfg);
            }
        });
    }

    {
        let aoc_dcr = Arc::clone(&aoc_state);
        let ddc_dcr = Arc::clone(&ddc_engine);
        let pe_dcr = Arc::clone(&pending_edits);
        let uw_dcr = ui.as_weak();
        ui.on_aoc_set_dcr(move |monitor_id, enabled| {
            let mid = monitor_id as usize;
            if let Some(u) = uw_dcr.upgrade() {
                let baseline = read_ui_param_value(&u, monitor_id, "aoc_dcr");
                let mut pe = pe_dcr.lock().unwrap_or_else(|e| e.into_inner());
                pe.preview(monitor_id.max(0) as u32, "aoc_dcr", baseline, if enabled { 1 } else { 0 }, 0);
                sync_pending_flags_to_ui(&u, &pe);
            }
            {
                let mut cfg = aoc_dcr.lock().unwrap();
                cfg.active_profile_mut().dcr_enabled = enabled;
            }
            ddc_dcr.send_discrete_vcp(mid, aocvcp::DCR, if enabled { 1 } else { 0 });
            if let Some(u) = uw_dcr.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_dcr = enabled;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_fc = Arc::clone(&aoc_state);
        let ddc_fc = Arc::clone(&ddc_engine);
        let uw_fc = ui.as_weak();
        ui.on_aoc_set_frame_counter(move |monitor_id, pos| {
            let mid = monitor_id as usize;
            let Some(mon) = ddc_fc.get_cached_monitors().into_iter().find(|m| m.id == mid) else {
                return;
            };
            if !mon.aoc.frame_counter_hw {
                return;
            }
            {
                let mut cfg = aoc_fc.lock().unwrap();
                cfg.active_profile_mut().frame_counter_pos = pos;
                cfg.save();
            }
            if let Some(u) = uw_fc.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_frame_counter_pos = pos;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let aoc_dp = Arc::clone(&aoc_state);
        let ddc_dp = Arc::clone(&ddc_engine);
        let uw_dp = ui.as_weak();
        ui.on_aoc_set_dial_point(move |monitor_id, enabled| {
            let mid = monitor_id as usize;
            let Some(mon) = ddc_dp.get_cached_monitors().into_iter().find(|m| m.id == mid) else {
                return;
            };
            if !mon.aoc.dial_point_hw {
                return;
            }
            {
                let mut cfg = aoc_dp.lock().unwrap();
                cfg.active_profile_mut().dial_point_enabled = enabled;
                cfg.save();
            }
            ddc_dp.send_discrete_vcp(mid, aocvcp::DIAL_POINT, if enabled { 1 } else { 0 });
            if let Some(u) = uw_dp.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_dial_point = enabled;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let ddc_am = Arc::clone(&ddc_engine);
        let uw_am = ui.as_weak();
        ui.on_aoc_set_audio_mute(move |monitor_id, muted| {
            ddc_am.send_discrete_vcp(monitor_id as usize, aocvcp::AUDIO_MUTE, if muted { 1 } else { 2 });
            if let Some(u) = uw_am.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_audio_mute = muted;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let ddc_ir = Arc::clone(&ddc_engine);
        let uw_ir = ui.as_weak();
        ui.on_aoc_set_image_ratio(move |monitor_id, val| {
            ddc_ir.send_discrete_vcp(monitor_id as usize, aocvcp::IMAGE_RATIO, val.max(0) as u32);
            if let Some(u) = uw_ir.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut r) = rc.row_data(i) {
                        if r.id == monitor_id {
                            r.aoc_image_ratio = val;
                            rc.set_row_data(i, r);
                        }
                    }
                }
            }
        });
    }

    {
        let ddc_ds = Arc::clone(&ddc_engine);
        ui.on_aoc_dsub_auto(move |monitor_id| {
            ddc_ds.send_discrete_vcp(monitor_id as usize, aocvcp::AUTO_SETUP_DSUB, 1);
        });
    }

    {
        let aoc_sm = Arc::clone(&aoc_state);
        let uw_sm = ui.as_weak();
        ui.on_aoc_set_sync_msg(move |enabled| {
            let mut cfg = aoc_sm.lock().unwrap();
            cfg.sync_osd_message = enabled;
            cfg.save();
            if let Some(u) = uw_sm.upgrade() {
                u.set_aoc_sync_osd_msg(enabled);
            }
        });
    }

    // =========================================================================
    // ASUS DISPLAYWIDGET CENTER PARITY CALLBACKS, HOTKEYS & AUTOMATION WORKER
    // =========================================================================
    {
        let ddc_gv = Arc::clone(&ddc_engine);
        let dwc_gv = Arc::clone(&dwc_state);
        let uw_gv = ui.as_weak();
        ui.on_select_gamevisual_mode(move |monitor_id, mode_idx| {
            let sync_all = uw_gv.upgrade().map(|u| u.get_sync_monitors()).unwrap_or(false);
            apply_gamevisual_mode(
                &ddc_gv,
                monitor_id as usize,
                mode_idx,
                sync_all,
                &dwc_gv,
                &uw_gv,
            );
        });
    }

    {
        let ddc_rst = Arc::clone(&ddc_engine);
        let uw_rst = ui.as_weak();
        ui.on_reset_gamevisual_mode(move |monitor_id| {
            let sync_all = uw_rst.upgrade().map(|u| u.get_sync_monitors()).unwrap_or(false);
            let mid = monitor_id.max(0) as usize;
            ddc_rst.send_discrete_vcp(mid, avcp::COLOR_RESET, 1);
            ddc_rst.set_vcp_value(mid, avcp::BRIGHTNESS, 80, sync_all);
            ddc_rst.set_vcp_value(mid, avcp::CONTRAST, 75, sync_all);
            ddc_rst.set_vcp_value(mid, avcp::VIVID_PIXEL, 50, sync_all);
            ddc_rst.set_vcp_value(mid, avcp::SATURATION, 50, sync_all);
            if let Some(u) = uw_rst.upgrade() {
                let rc = u.get_monitors();
                for i in 0..rc.row_count() {
                    if let Some(mut row) = rc.row_data(i) {
                        if sync_all || row.id == monitor_id {
                            if row.brightness_sup { row.brightness = 80; }
                            if row.contrast_sup { row.contrast = 75; }
                            if row.sharpness_sup { row.sharpness = 50; }
                            if row.is_asus { row.vivid_pixel = 50; }
                            if row.saturation_sup { row.saturation = 50; }
                            rc.set_row_data(i, row);
                        }
                    }
                }
                u.invoke_sync_current_values();
            }
        });
    }

    {
        let ddc_cmp = Arc::clone(&ddc_engine);
        let cmp_bk = Arc::clone(&compare_backup);
        let uw_cmp = ui.as_weak();
        ui.on_toggle_compare(move |monitor_id| {
            let mid = monitor_id.max(0) as usize;
            let sync_all = uw_cmp.upgrade().map(|u| u.get_sync_monitors()).unwrap_or(false);
            let mut bk_guard = cmp_bk.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = bk_guard.remove(&mid) {
                ddc_cmp.set_vcp_value(mid, avcp::BRIGHTNESS, prev.brightness, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::CONTRAST, prev.contrast, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::SATURATION, prev.saturation, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::RED_GAIN, prev.red_gain, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::GREEN_GAIN, prev.green_gain, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::BLUE_GAIN, prev.blue_gain, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::VIVID_PIXEL, prev.vivid_pixel, sync_all);
                if let Some(u) = uw_cmp.upgrade() {
                    let rc = u.get_monitors();
                    for i in 0..rc.row_count() {
                        if let Some(mut row) = rc.row_data(i) {
                            if sync_all || row.id == monitor_id {
                                row.brightness = prev.brightness as i32;
                                row.contrast = prev.contrast as i32;
                                row.saturation = prev.saturation as i32;
                                row.red_gain = prev.red_gain as i32;
                                row.green_gain = prev.green_gain as i32;
                                row.blue_gain = prev.blue_gain as i32;
                                row.vivid_pixel = prev.vivid_pixel as i32;
                                row.sharpness = prev.vivid_pixel as i32;
                                rc.set_row_data(i, row);
                            }
                        }
                    }
                    u.invoke_sync_current_values();
                    u.set_compare_active(false);
                }
            } else if let Some(cur) = ddc_cmp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                bk_guard.insert(mid, DisplayProfileSnapshot {
                    profile_name: "Compare Backup".into(),
                    model: cur.name.clone(),
                    gamevisual_mode: cur.asus.gamevisual_mode,
                    brightness: cur.brightness.current,
                    contrast: cur.contrast.current,
                    variable_od: cur.asus.variable_od,
                    blue_light_filter: cur.asus.blue_light_filter,
                    vivid_pixel: cur.asus.vivid_pixel,
                    elmb: cur.asus.elmb,
                    shadow_boost: cur.asus.shadow_boost,
                    dynamic_shadow_boost: cur.asus.dynamic_shadow_boost,
                    vrr_enabled: cur.asus.vrr_enabled,
                    aspect_control: cur.asus.aspect_control,
                    color_space: cur.asus.color_space,
                    saturation: cur.saturation.current,
                    color_temp: cur.color_temp.current,
                    red_gain: cur.red_gain.current,
                    green_gain: cur.green_gain.current,
                    blue_gain: cur.blue_gain.current,
                    volume: cur.volume.current,
                });
                // Reference baseline for instant visual A/B comparison
                ddc_cmp.set_vcp_value(mid, avcp::BRIGHTNESS, 50, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::CONTRAST, 50, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::SATURATION, 50, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::RED_GAIN, 50, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::GREEN_GAIN, 50, sync_all);
                ddc_cmp.set_vcp_value(mid, avcp::BLUE_GAIN, 50, sync_all);
                if let Some(u) = uw_cmp.upgrade() {
                    let rc = u.get_monitors();
                    for i in 0..rc.row_count() {
                        if let Some(mut row) = rc.row_data(i) {
                            if sync_all || row.id == monitor_id {
                                row.brightness = 50;
                                row.contrast = 50;
                                row.saturation = 50;
                                row.red_gain = 50;
                                row.green_gain = 50;
                                row.blue_gain = 50;
                                rc.set_row_data(i, row);
                            }
                        }
                    }
                    u.invoke_sync_current_values();
                    u.set_compare_active(true);
                }
            }
        });
    }

    {
        let ddc_imp = Arc::clone(&ddc_engine);
        let dwc_imp = Arc::clone(&dwc_state);
        let uw_imp = ui.as_weak();
        ui.on_import_display_profile(move |monitor_id| {
            let ddc_c = Arc::clone(&ddc_imp);
            let dwc_c = Arc::clone(&dwc_imp);
            let uw_c = uw_imp.clone();
            thread::spawn(move || {
                if let Some(path) = win_system::pick_open_file(
                    "Importa Profilo Display (JSON)",
                    &[("Monitor Profile JSON (*.json)", "*.json")],
                ) {
                    if let Ok(raw) = std::fs::read_to_string(&path) {
                        if let Ok(snap) = serde_json::from_str::<DisplayProfileSnapshot>(&raw) {
                            let mid = monitor_id.max(0) as usize;
                            let target = ddc_c.get_cached_monitors().into_iter().find(|m| m.id == mid);
                            let od_vcp = target.as_ref().map(|m| m.asus.variable_od_vcp).unwrap_or(avcp::VARIABLE_OD);
                            let bl_vcp = target.as_ref().map(|m| m.asus.blue_light_vcp).unwrap_or(avcp::BLUE_LIGHT_FILTER);
                            let sb_vcp = target.as_ref().map(|m| m.asus.shadow_boost_vcp).unwrap_or(avcp::SHADOW_BOOST);

                            apply_gamevisual_mode(&ddc_c, mid, snap.gamevisual_mode, false, &dwc_c, &uw_c);
                            ddc_c.set_vcp_value(mid, avcp::BRIGHTNESS, snap.brightness, false);
                            ddc_c.set_vcp_value(mid, avcp::CONTRAST, snap.contrast, false);
                            ddc_c.set_vcp_value(mid, avcp::VIVID_PIXEL, snap.vivid_pixel, false);
                            ddc_c.set_vcp_value(mid, avcp::SATURATION, snap.saturation, false);
                            ddc_c.set_vcp_value(mid, avcp::RED_GAIN, snap.red_gain, false);
                            ddc_c.set_vcp_value(mid, avcp::GREEN_GAIN, snap.green_gain, false);
                            ddc_c.set_vcp_value(mid, avcp::BLUE_GAIN, snap.blue_gain, false);
                            ddc_c.send_discrete_vcp(mid, od_vcp, snap.variable_od);
                            ddc_c.send_discrete_vcp(mid, bl_vcp, snap.blue_light_filter);
                            ddc_c.send_discrete_vcp(mid, avcp::ELMB, snap.elmb);
                            ddc_c.send_discrete_vcp(mid, sb_vcp, snap.shadow_boost);
                            ddc_c.send_discrete_vcp(mid, avcp::ASPECT_CONTROL, snap.aspect_control);
                            ddc_c.send_discrete_vcp(mid, avcp::COLOR_SPACE, snap.color_space);

                            let updated = ddc_c.get_cached_monitors();
                            let uw_ui = uw_c.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw_ui.upgrade() {
                                    push_monitors_to_ui(&u, &updated, false);
                                }
                            });
                        }
                    }
                }
            });
        });
    }

    {
        let ddc_exp = Arc::clone(&ddc_engine);
        ui.on_export_display_profile(move |monitor_id| {
            let mid = monitor_id as usize;
            if let Some(cur) = ddc_exp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                let snap = DisplayProfileSnapshot {
                    profile_name: format!("{} GameVisual", cur.name),
                    model: cur.name.clone(),
                    gamevisual_mode: cur.asus.gamevisual_mode,
                    brightness: cur.brightness.current,
                    contrast: cur.contrast.current,
                    variable_od: cur.asus.variable_od,
                    blue_light_filter: cur.asus.blue_light_filter,
                    vivid_pixel: cur.asus.vivid_pixel,
                    elmb: cur.asus.elmb,
                    shadow_boost: cur.asus.shadow_boost,
                    dynamic_shadow_boost: cur.asus.dynamic_shadow_boost,
                    vrr_enabled: cur.asus.vrr_enabled,
                    aspect_control: cur.asus.aspect_control,
                    color_space: cur.asus.color_space,
                    saturation: cur.saturation.current,
                    color_temp: cur.color_temp.current,
                    red_gain: cur.red_gain.current,
                    green_gain: cur.green_gain.current,
                    blue_gain: cur.blue_gain.current,
                    volume: cur.volume.current,
                };
                let default_name = format!("{}_profile.json", cur.name.replace([' ', '/', '\\', ':'], "_"));
                thread::spawn(move || {
                    if let Some(path) = win_system::pick_save_file(
                        "Esporta Profilo Display (JSON)",
                        &default_name,
                        &[("Monitor Profile JSON (*.json)", "*.json")],
                    ) {
                        if let Ok(json) = serde_json::to_string_pretty(&snap) {
                            let _ = std::fs::write(path, json);
                        }
                    }
                });
            }
        });
    }

    {
        let ddc_set = Arc::clone(&ddc_engine);
        let dwc_set = Arc::clone(&dwc_state);
        let pe_set = Arc::clone(&pending_edits);
        let uw_set = ui.as_weak();
        ui.on_set_gamevisual_setting(move |monitor_id, key, value| {
            let power_saving = dwc_set.lock().unwrap_or_else(|e| e.into_inner()).power_saving_mode;
            let k = key.as_str();
            if power_saving && k != "brightness" {
                return;
            }
            if k != "brightness" && k != "vrr" && k != "vrr_enabled" && k != "frame_rate_boost" {
                if let Some(u) = uw_set.upgrade() {
                    let baseline = read_ui_param_value(&u, monitor_id, k);
                    let default_v = pending_edits::default_value_for_param(k);
                    let mut pe = pe_set.lock().unwrap_or_else(|e| e.into_inner());
                    pe.preview(monitor_id.max(0) as u32, k, baseline, value, default_v);
                    sync_pending_flags_to_ui(&u, &pe);
                }
            }
            let sync_all = uw_set.upgrade().map(|u| u.get_sync_monitors()).unwrap_or(false);
            apply_gamevisual_setting_key(
                &ddc_set,
                monitor_id as usize,
                k,
                value,
                sync_all,
                &uw_set,
            );
        });
    }

    // GamePlus Callbacks (esclusivamente hardware OSD nativo del monitor)
    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let dwc_gp = Arc::clone(&dwc_state);
        let uw_gp = ui.as_weak();
        ui.on_gp_toggle_crosshair(move |monitor_id, enabled| {
            let mid = monitor_id as usize;
            let dwc = dwc_gp.lock().unwrap().clone();
            let style = if enabled { dwc.clamped_preferred_crosshair() as i32 } else { 0 };
            if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if let Some(u) = uw_gp.upgrade() {
                    let monitors_rc = u.get_monitors();
                    for i in 0..monitors_rc.row_count() {
                        if let Some(mut row) = monitors_rc.row_data(i) {
                            if row.id == monitor_id {
                                row.crosshair_style = style;
                                monitors_rc.set_row_data(i, row);
                            }
                        }
                    }
                }
                if mon.asus.is_asus && mon.ddc_supported {
                    let vcp_val = mon.asus.crosshair_ui_to_vcp(style.max(0) as u32);
                    ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_CROSSHAIR, vcp_val);
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let dwc_gp = Arc::clone(&dwc_state);
        let uw_gp = ui.as_weak();
        ui.on_gp_select_crosshair_style(move |monitor_id, style| {
            let clamped = style.clamp(1, 6) as u32;
            {
                let mut cfg = dwc_gp.lock().unwrap();
                cfg.set_preferred_crosshair_style(clamped);
            }
            let mut is_currently_on = false;
            if let Some(u) = uw_gp.upgrade() {
                u.set_preferred_crosshair_style(clamped as i32);
                let monitors_rc = u.get_monitors();
                for i in 0..monitors_rc.row_count() {
                    if let Some(mut row) = monitors_rc.row_data(i) {
                        if row.id == monitor_id && row.crosshair_style > 0 {
                            is_currently_on = true;
                            row.crosshair_style = clamped as i32;
                            monitors_rc.set_row_data(i, row);
                        }
                    }
                }
            }
            if is_currently_on {
                let mid = monitor_id as usize;
                if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                    if mon.asus.is_asus && mon.ddc_supported {
                        let vcp_val = mon.asus.crosshair_ui_to_vcp(clamped);
                        ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_CROSSHAIR, vcp_val);
                    }
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let uw_gp = ui.as_weak();
        ui.on_gp_set_crosshair(move |monitor_id, style| {
            let mid = monitor_id as usize;
            if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if let Some(u) = uw_gp.upgrade() {
                    let monitors_rc = u.get_monitors();
                    for i in 0..monitors_rc.row_count() {
                        if let Some(mut row) = monitors_rc.row_data(i) {
                            if row.id == monitor_id {
                                row.crosshair_style = style;
                                monitors_rc.set_row_data(i, row);
                            }
                        }
                    }
                }
                if mon.asus.is_asus && mon.ddc_supported {
                    let vcp_val = mon.asus.crosshair_ui_to_vcp(style.max(0) as u32);
                    ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_CROSSHAIR, vcp_val);
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let uw_gp = ui.as_weak();
        ui.on_gp_set_timer(move |monitor_id, preset| {
            let mid = monitor_id as usize;
            let clamped = preset.clamp(0, 5);
            if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if let Some(u) = uw_gp.upgrade() {
                    let monitors_rc = u.get_monitors();
                    for i in 0..monitors_rc.row_count() {
                        if let Some(mut row) = monitors_rc.row_data(i) {
                            if row.id == monitor_id {
                                row.timer_preset = clamped;
                                monitors_rc.set_row_data(i, row);
                            }
                        }
                    }
                }
                if mon.asus.is_asus && mon.ddc_supported {
                    ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_TIMER, clamped as u32);
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let uw_gp = ui.as_weak();
        ui.on_gp_set_fps(move |monitor_id, enabled| {
            let mid = monitor_id as usize;
            if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if let Some(u) = uw_gp.upgrade() {
                    let monitors_rc = u.get_monitors();
                    for i in 0..monitors_rc.row_count() {
                        if let Some(mut row) = monitors_rc.row_data(i) {
                            if row.id == monitor_id {
                                row.fps_counter = enabled;
                                monitors_rc.set_row_data(i, row);
                            }
                        }
                    }
                }
                if mon.asus.is_asus && mon.ddc_supported {
                    ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_FPS_COUNTER, if enabled { 1 } else { 0 });
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let uw_gp = ui.as_weak();
        ui.on_gp_set_alignment(move |monitor_id, enabled| {
            let mid = monitor_id as usize;
            if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                if let Some(u) = uw_gp.upgrade() {
                    let monitors_rc = u.get_monitors();
                    for i in 0..monitors_rc.row_count() {
                        if let Some(mut row) = monitors_rc.row_data(i) {
                            if row.id == monitor_id {
                                row.alignment_grid = enabled;
                                monitors_rc.set_row_data(i, row);
                            }
                        }
                    }
                }
                if mon.asus.is_asus && mon.ddc_supported {
                    ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_ALIGNMENT, if enabled { 1 } else { 0 });
                }
            }
        });
    }

    {
        let ddc_gp = Arc::clone(&ddc_engine);
        let dwc_gp = Arc::clone(&dwc_state);
        let uw_gp = ui.as_weak();
        ui.on_gp_nudge_position(move |monitor_id, dir| {
            let mid = monitor_id as usize;
            let (ox, oy) = {
                let mut g = dwc_gp.lock().unwrap();
                match dir {
                    0 => {
                        g.gameplus_offset_x = 0;
                        g.gameplus_offset_y = 0;
                    }
                    1 => g.gameplus_offset_y = (g.gameplus_offset_y - 16).clamp(-480, 480),
                    2 => g.gameplus_offset_y = (g.gameplus_offset_y + 16).clamp(-480, 480),
                    3 => g.gameplus_offset_x = (g.gameplus_offset_x - 16).clamp(-640, 640),
                    4 => g.gameplus_offset_x = (g.gameplus_offset_x + 16).clamp(-640, 640),
                    _ => {}
                }
                g.save();
                (g.gameplus_offset_x, g.gameplus_offset_y)
            };
            if dir >= 1 && dir <= 4 {
                if let Some(mon) = ddc_gp.get_cached_monitors().into_iter().find(|m| m.id == mid) {
                    if mon.asus.is_asus && mon.ddc_supported {
                        ddc_gp.send_discrete_vcp(mid, avcp::GAMEPLUS_DPAD_NUDGE, dir as u32);
                    }
                }
            }
            if let Some(u) = uw_gp.upgrade() {
                u.set_gameplus_offset_x(ox);
                u.set_gameplus_offset_y(oy);
            }
        });
    }

    // Global Hotkey Service (delegato al daemon via IPC)
    let hotkey_service = {
        let initial_dwc = dwc_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let svc = Arc::new(IpcHotkeyProxy);
        svc.update_bindings(initial_dwc.hotkeys_enabled, initial_dwc.hotkeys);
        svc
    };

    {
        let dwc_hkt = Arc::clone(&dwc_state);
        let svc_c = Arc::clone(&hotkey_service);
        let uw_hkt = ui.as_weak();
        ui.on_toggle_hotkeys_global(move |enabled| {
            let mut cfg = dwc_hkt.lock().unwrap();
            cfg.hotkeys_enabled = enabled;
            cfg.save();
            svc_c.update_bindings(cfg.hotkeys_enabled, cfg.hotkeys.clone());
            if let Some(u) = uw_hkt.upgrade() {
                sync_hotkeys_to_ui(&u, &cfg);
            }
        });
    }

    {
        let dwc_hki = Arc::clone(&dwc_state);
        let svc_c = Arc::clone(&hotkey_service);
        let uw_hki = ui.as_weak();
        ui.on_toggle_hotkey_item(move |id, enabled| {
            let mut cfg = dwc_hki.lock().unwrap();
            if let Some(item) = cfg.hotkeys.iter_mut().find(|h| h.id == id) {
                item.enabled = enabled;
            }
            cfg.save();
            svc_c.update_bindings(cfg.hotkeys_enabled, cfg.hotkeys.clone());
            if let Some(u) = uw_hki.upgrade() {
                sync_hotkeys_to_ui(&u, &cfg);
            }
        });
    }

    {
        let dwc_hks = Arc::clone(&dwc_state);
        let svc_c = Arc::clone(&hotkey_service);
        let uw_hks = ui.as_weak();
        ui.on_update_hotkey_shortcut(move |id, text| {
            if let Some((mods, vk)) = automation::parse_shortcut_text(text.as_str()) {
                let mut cfg = dwc_hks.lock().unwrap();
                if let Some(item) = cfg.hotkeys.iter_mut().find(|h| h.id == id) {
                    item.modifiers = mods;
                    item.vk = vk;
                }
                cfg.save();
                svc_c.update_bindings(cfg.hotkeys_enabled, cfg.hotkeys.clone());
                if let Some(u) = uw_hks.upgrade() {
                    sync_hotkeys_to_ui(&u, &cfg);
                }
            }
        });
    }

    // Night Care Schedule Callbacks
    {
        let dwc_ai = Arc::clone(&dwc_state);
        let uw_ai = ui.as_weak();
        ui.on_toggle_ai_night_schedule(move |enabled| {
            let mut cfg = dwc_ai.lock().unwrap();
            cfg.ai_night_schedule = enabled;
            cfg.save();
            if let Some(u) = uw_ai.upgrade() {
                u.set_ai_night_schedule(enabled);
            }
        });
    }

    {
        let dwc_ai = Arc::clone(&dwc_state);
        let uw_ai = ui.as_weak();
        ui.on_set_ai_night_hours(move |start, end| {
            let mut cfg = dwc_ai.lock().unwrap();
            cfg.ai_night_start_hour = start.clamp(0, 23) as u32;
            cfg.ai_night_end_hour = end.clamp(0, 23) as u32;
            cfg.save();
            if let Some(u) = uw_ai.upgrade() {
                u.set_ai_night_start(cfg.ai_night_start_hour as i32);
                u.set_ai_night_end(cfg.ai_night_end_hour as i32);
            }
        });
    }

    // Power Mode & Update Policy
    {
        let dwc_ps = Arc::clone(&dwc_state);
        let uw_ps = ui.as_weak();
        ui.on_set_power_saving_mode(move |enabled| {
            let mut cfg = dwc_ps.lock().unwrap();
            cfg.power_saving_mode = enabled;
            cfg.save();
            if let Some(u) = uw_ps.upgrade() {
                u.set_power_saving_mode(enabled);
            }
        });
    }

    {
        let dwc_up = Arc::clone(&dwc_state);
        let set_up = Arc::clone(&settings_state);
        let uw_up = ui.as_weak();
        ui.on_set_update_policy(move |policy| {
            let pol = if policy.as_str() == "auto" { "auto" } else { "manual" };
            {
                let mut cfg = dwc_up.lock().unwrap();
                cfg.update_policy = pol.to_string();
                cfg.save();
            }
            {
                let mut s = set_up.lock().unwrap();
                s.auto_check_updates = pol == "auto";
                let _ = s.save();
            }
            if let Some(u) = uw_up.upgrade() {
                u.set_update_policy(SharedString::from(pol));
                u.set_auto_check_updates(pol == "auto");
            }
        });
    }

    {
        let uw_nl = ui.as_weak();
        ui.on_set_windows_night_light(move |enabled, strength| {
            let s = strength.clamp(0, 100);
            if let Some(u) = uw_nl.upgrade() {
                u.set_night_light_enabled(enabled);
                u.set_night_light_strength(s);
            }
            thread::spawn(move || {
                let _ = win_display::set_windows_night_light(enabled, s);
            });
        });
    }

    {
        let ddc_dpi = Arc::clone(&ddc_engine);
        let uw_dpi = ui.as_weak();
        ui.on_set_dpi_scale(move |monitor_id, pct| {
            let ddc_c = Arc::clone(&ddc_dpi);
            let uw_c = uw_dpi.clone();
            thread::spawn(move || {
                if let Ok(updated) = ddc_c.set_monitor_dpi_scale(monitor_id as usize, pct as u32) {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_c.upgrade() {
                            push_monitors_to_ui(&u, &updated, false);
                        }
                    });
                }
            });
        });
    }

    {
        let ddc_topo = Arc::clone(&ddc_engine);
        let s_topo = Arc::clone(&settings_state);
        let uw_topo = ui.as_weak();
        ui.on_set_display_topology(move |mode| {
            let ddc_c = Arc::clone(&ddc_topo);
            let s_c = Arc::clone(&s_topo);
            let uw_c = uw_topo.clone();
            let mode_s = mode.to_string();
            thread::spawn(move || {
                if win_display::set_display_topology(&mode_s).is_ok() {
                    std::thread::sleep(std::time::Duration::from_millis(450));
                    let topo = win_display::query_display_topology();
                    let order = s_c.lock().unwrap().monitor_order.clone();
                    run_two_phase_scan(&ddc_c, &order, &uw_c, std::time::Duration::ZERO);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_c.upgrade() {
                            u.set_win_display_topology(SharedString::from(topo));
                        }
                    });
                }
            });
        });
    }

    {
        let uw_od = ui.as_weak();
        ui.on_set_asus_panel_overdrive(move |enabled| {
            if let Some(u) = uw_od.upgrade() {
                u.set_asus_panel_od_en(enabled);
            }
            thread::spawn(move || {
                let _ = asus_laptop::set_asus_panel_overdrive(enabled);
            });
        });
    }

    // Watcher istantaneo WMI per tasti Fn / Centro Notifiche Windows su pannelli interni
    {
        let ddc_wmi = Arc::clone(&ddc_engine);
        let uw_wmi = ui.as_weak();
        let sd_wmi = Arc::clone(&shutting_down);
        wmi_brightness::spawn_wmi_brightness_watcher(
            move |inst, level| {
                if let Some(updates) = ddc_wmi.update_wmi_brightness_cached(&inst, level) {
                    let uw_c = uw_wmi.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_c.upgrade() {
                            let model = u.get_monitors();
                            let row_count = model.row_count();
                            let sel_idx = u.get_selected_monitor_index();
                            for (mon_id, lvl) in updates {
                                for idx in 0..row_count {
                                    if let Some(mut row) = model.row_data(idx) {
                                        if row.id == mon_id as i32 {
                                            row.brightness = lvl as i32;
                                            model.set_row_data(idx, row);
                                            if sel_idx == idx as i32 {
                                                u.set_current_brightness(lvl as i32);
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
            },
            sd_wmi,
        );
    }

    // Worker di Automazione & Sync Bidirezionale Intelligente in Background
    {
        let ddc_auto = Arc::clone(&ddc_engine);
        let dwc_auto = Arc::clone(&dwc_state);
        let aoc_auto = Arc::clone(&aoc_state);
        let pe_auto = Arc::clone(&pending_edits);
        let sd_auto = Arc::clone(&shutting_down);
        let wv_auto = Arc::clone(&window_visible);
        let sel_auto = Arc::clone(&selected_monitor_atomic);
        let uw_auto = ui.as_weak();
        thread::spawn(move || {
            let mut last_night_active = false;
            let mut last_ext_bright: i32 = -1;
            let mut last_nl: Option<(bool, i32)> = None;
            let mut tick_count: u64 = 0;
            loop {
                thread::sleep(std::time::Duration::from_millis(1500));
                if sd_auto.load(Ordering::Relaxed) {
                    break;
                }
                if IS_SIZING_OR_MOVING.load(Ordering::Acquire) {
                    continue;
                }
                tick_count = tick_count.wrapping_add(1);

                // Skip heavy polling & UI wakeups when window is minimized/hidden
                // WINDOW_VISIBLE_GLOBAL viene aggiornato istantaneamente da WM_SIZE / WM_SHOWWINDOW!
                let is_vis = WINDOW_VISIBLE_GLOBAL.load(Ordering::Acquire);
                wv_auto.store(is_vis, Ordering::Relaxed);
                if !is_vis {
                    continue;
                }

                // 1. Sync bidirezionale OS / Windows (Night Light, DisplayConfig, WMI)
                let nl = win_display::get_windows_night_light();
                let nl_changed = last_nl != Some((nl.enabled, nl.strength_pct));
                last_nl = Some((nl.enabled, nl.strength_pct));
                let os_updated = ddc_auto.sync_os_display_state();
                if nl_changed || os_updated.is_some() {
                    let uw_s = uw_auto.clone();
                    let sel_s = Arc::clone(&sel_auto);
                    let pe_s = Arc::clone(&pe_auto);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_s.upgrade() {
                            sel_s.store(u.get_selected_monitor_index().max(0) as usize, Ordering::Relaxed);
                            if u.get_night_light_enabled() != nl.enabled {
                                u.set_night_light_enabled(nl.enabled);
                            }
                            if u.get_night_light_strength() != nl.strength_pct {
                                u.set_night_light_strength(nl.strength_pct);
                            }
                            if let Some(list) = os_updated {
                                if !pe_s.lock().unwrap_or_else(|e| e.into_inner()).has_any_dirty() {
                                    push_monitors_to_ui(&u, &list, false);
                                }
                            }
                        }
                    });
                }

                let cfg = dwc_auto.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if cfg.power_saving_mode {
                    continue;
                }

                let mons = ddc_auto.get_cached_monitors();
                if mons.is_empty() {
                    continue;
                }

                // 2. Sync bidirezionale DDC/CI su monitor esterno selezionato (SOLO se finestra visibile, ogni ~3s)
                if WINDOW_VISIBLE_GLOBAL.load(Ordering::Acquire) && tick_count.is_multiple_of(2) {
                    let active_idx = sel_auto.load(Ordering::Relaxed);
                    let target_ext = mons
                        .get(active_idx)
                        .filter(|m| !m.is_internal_wmi && m.ddc_supported)
                        .or_else(|| mons.iter().find(|m| !m.is_internal_wmi && m.ddc_supported))
                        .map(|m| m.id)
                        .unwrap_or(0);
                    if target_ext > 0 && !pe_auto.lock().unwrap_or_else(|e| e.into_inner()).has_any_dirty() {
                        if let Some(updated) = ddc_auto.sync_external_monitor_live(target_ext) {
                            let uw_c = uw_auto.clone();
                            let pe_c = Arc::clone(&pe_auto);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(u) = uw_c.upgrade() {
                                    if !pe_c.lock().unwrap_or_else(|e| e.into_inner()).has_any_dirty() {
                                        push_monitors_to_ui(&u, &updated, false);
                                    }
                                }
                            });
                        }
                    }
                }

                // 3. Profilo di LuminositÃ  Esteso AOC (applicato SOLO ai monitor AOC!)
                let aoc_cfg = aoc_auto.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if aoc_cfg.extended_brightness_enabled {
                    let h = automation::current_local_hour() as u32;
                    let target_b = if h >= aoc_cfg.night_hour || h < 7 {
                        aoc_cfg.night_brightness
                    } else if h >= aoc_cfg.evening_hour {
                        aoc_cfg.evening_brightness
                    } else {
                        aoc_cfg.day_brightness
                    };
                    if target_b != last_ext_bright {
                        last_ext_bright = target_b;
                        for aoc_m in mons.iter().filter(|m| m.aoc.is_aoc) {
                            ddc_auto.set_vcp_value(
                                aoc_m.id,
                                aocvcp::BRIGHTNESS,
                                target_b.clamp(0, 100) as u32,
                                false,
                            );
                        }
                    }
                } else {
                    last_ext_bright = -1;
                }

                // 4. Night Care Schedule (solo su monitor ASUS/compatibili; MAI VCP proprietari ASUS su altri brand)
                let Some(mon) = mons
                    .iter()
                    .find(|m| m.asus.is_asus)
                    .or_else(|| mons.iter().find(|m| !m.is_internal_wmi && m.ddc_supported))
                    .or_else(|| mons.first())
                else {
                    continue;
                };
                let mid = mon.id;
                let is_asus = mon.asus.is_asus;

                if cfg.ai_night_schedule && is_asus {
                    let hour = automation::current_local_hour();
                    let night_now = automation::is_night_care_hour(
                        hour,
                        cfg.ai_night_start_hour as u8,
                        cfg.ai_night_end_hour as u8,
                    );
                    if night_now != last_night_active {
                        last_night_active = night_now;
                        let target_bl = if night_now { 3 } else { 0 };
                        apply_gamevisual_setting_key(&ddc_auto, mid, "blue_light", target_bl, false, &uw_auto);
                    }
                }
            }
        });
    }

    // Callback: Quit App (chiude sia UI che daemon)
    let sd_quit_btn = Arc::clone(&shutting_down);
    let ddc_quit = Arc::clone(&ddc_engine);
    let aoc_quit = Arc::clone(&aoc_state);
    let pe_quit = Arc::clone(&pending_edits);
    let uw_quit = ui.as_weak();
    ui.on_quit_app(move || {
        let to_revert = pe_quit.lock().unwrap_or_else(|e| e.into_inner()).take_all_to_revert();
        for (mid, key, baseline) in to_revert {
            apply_param_value_hw_and_ui(&ddc_quit, &aoc_quit, &uw_quit, mid as i32, &key, baseline, false);
        }
        sd_quit_btn.store(true, Ordering::SeqCst);
        let _ = ipc::send_daemon_command(&ipc::DaemonCommand::ShutdownDaemon);
        let _ = slint::quit_event_loop();
    });

    // Scansione iniziale monitor (2 fasi) e controllo aggiornamenti in background
    {
        let ddc_init = Arc::clone(&ddc_engine);
        let uw_init = ui.as_weak();
        let auto_upd = settings_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_check_updates;
        let order = settings_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .monitor_order
            .clone();
        let dl_init = Arc::clone(&latest_download_url);
        let chk_init = Arc::clone(&update_checking);
        let ps_init = Arc::clone(&preset_store);

        thread::spawn(move || {
            run_two_phase_scan(
                &ddc_init,
                &order,
                &uw_init,
                std::time::Duration::from_millis(650),
            );
            // Popola subito i monitor reali (Hz, Input, Aspect Control) nei Preset dopo lo scan iniziale
            let uw_pr = uw_init.clone();
            let ps_pr = Arc::clone(&ps_init);
            let mons_pr = ddc_init.get_cached_monitors();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = uw_pr.upgrade() {
                    let st = ps_pr.lock().unwrap_or_else(|e| e.into_inner());
                    sync_presets_to_ui(&u, &st, &mons_pr);
                }
            });

            if auto_upd && !chk_init.swap(true, Ordering::SeqCst) {
                let res = updater::check_for_updates();
                *dl_init.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingUpdateMeta {
                    download_url: res.download_url.clone(),
                    html_url: res.html_url.clone(),
                    download_size: res.download_size,
                    expected_sha256: res.expected_sha256.clone(),
                });
                chk_init.store(false, Ordering::SeqCst);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(u) = uw_init.upgrade() {
                        u.set_update_available(res.update_available);
                        u.set_latest_version(SharedString::from(res.latest_version.as_str()));
                        u.set_update_status_text(SharedString::from(res.status_message.as_str()));
                    }
                });
            }
        });
    }

    if !start_minimized {
        show_and_focus_window(&ui);
    } else {
        trim_process_working_set();
    }

    let _ = slint::run_event_loop_until_quit();

    shutting_down.store(true, Ordering::SeqCst);
    unsafe {
        use windows_sys::Win32::System::Threading::SetEvent;
        if !wake_event.is_null() {
            let _ = SetEvent(wake_event);
        }
    }
    if let Some(jh) = wake_join_handle {
        let _ = jh.join();
    }
    unsafe {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !wake_event.is_null() {
            let _ = CloseHandle(wake_event);
        }
        if !instance_mutex.is_null() {
            let _ = CloseHandle(instance_mutex);
        }
    }

    let target_exe = restart_after_exit.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(target_exe) = target_exe {
        // Spegne il vecchio daemon prima del riavvio così il nuovo binario avvia il daemon aggiornato
        // e può ripulire monitor-manager.old.exe senza errori di accesso negato.
        let _ = ipc::send_daemon_command(&ipc::DaemonCommand::ShutdownDaemon);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
        while std::time::Instant::now() < deadline && ipc::is_daemon_running() {
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = std::process::Command::new(target_exe).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        hit_test_resize_border, is_corrupt_winit_nclbutton_lparam, is_pure_move_windowpos_flags,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
        SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    };

    #[test]
    fn pure_move_windowpos_flags_distinguish_move_from_resize_and_frame_changes() {
        assert!(is_pure_move_windowpos_flags(
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
        ));
        assert!(!is_pure_move_windowpos_flags(SWP_NOZORDER | SWP_NOACTIVATE));
        assert!(!is_pure_move_windowpos_flags(
            SWP_NOSIZE | SWP_FRAMECHANGED | SWP_NOZORDER
        ));
        assert!(!is_pure_move_windowpos_flags(SWP_NOSIZE | SWP_SHOWWINDOW));
        assert!(!is_pure_move_windowpos_flags(SWP_NOSIZE | SWP_HIDEWINDOW));
    }

    #[test]
    fn corrupt_winit_nclbutton_lparam_detects_64bit_pointer_but_keeps_valid_coords() {
        let ptr_like = 0x0000_008A_1234_F8C0_usize as isize;
        assert!(is_corrupt_winit_nclbutton_lparam(ptr_like));

        let normal_coords =
            (((200i16 as u16) as u32) << 16 | ((350i16 as u16) as u32)) as isize;
        assert!(!is_corrupt_winit_nclbutton_lparam(normal_coords));

        let negative_coords =
            (((-50i16 as u16) as u32) << 16 | ((-1200i16 as u16) as u32)) as isize;
        assert!(!is_corrupt_winit_nclbutton_lparam(negative_coords));
    }

    #[test]
    fn border_hit_test_covers_edges_corners_and_negative_monitors() {
        // Finestra su monitor secondario a sinistra (coordinate X negative)
        let (l, t, r, b) = (-1000, 100, -20, 700);
        let (edge, corner) = (6, 12);

        assert_eq!(hit_test_resize_border(-1000, 100, l, t, r, b, edge, corner), Some(HTTOPLEFT));
        assert_eq!(hit_test_resize_border(-990, 103, l, t, r, b, edge, corner), Some(HTTOPLEFT));
        assert_eq!(hit_test_resize_border(-21, 102, l, t, r, b, edge, corner), Some(HTTOPRIGHT));
        assert_eq!(hit_test_resize_border(-998, 697, l, t, r, b, edge, corner), Some(HTBOTTOMLEFT));
        assert_eq!(hit_test_resize_border(-24, 695, l, t, r, b, edge, corner), Some(HTBOTTOMRIGHT));

        assert_eq!(hit_test_resize_border(-999, 400, l, t, r, b, edge, corner), Some(HTLEFT));
        assert_eq!(hit_test_resize_border(-22, 400, l, t, r, b, edge, corner), Some(HTRIGHT));
        assert_eq!(hit_test_resize_border(-500, 102, l, t, r, b, edge, corner), Some(HTTOP));
        assert_eq!(hit_test_resize_border(-500, 696, l, t, r, b, edge, corner), Some(HTBOTTOM));

        // Area interna e bottoni in alto a destra sotto il bordo (es. X chiudi a 15px dal top)
        assert_eq!(hit_test_resize_border(-35, 115, l, t, r, b, edge, corner), None);
        assert_eq!(hit_test_resize_border(-500, 400, l, t, r, b, edge, corner), None);
        // Fuori finestra
        assert_eq!(hit_test_resize_border(-1005, 400, l, t, r, b, edge, corner), None);
    }

    #[test]
    fn clamped_fixed_window_size_fits_standard_and_high_dpi_screens() {
        // 1080p a 100% scaling (96 DPI): esattamente 1220x760
        assert_eq!(super::compute_clamped_fixed_window_size(96, 1920, 1040), (1220, 760));
        // 1080p a 150% scaling (144 DPI): target sarebbe 1830x1140, ma l'altezza viene adattata a 1040 - 24 = 1016
        assert_eq!(super::compute_clamped_fixed_window_size(144, 1920, 1040), (1830, 1016));
        // Portatile 1366x728 a 100% scaling: larghezza resta 1220, altezza adattata a 712
        assert_eq!(super::compute_clamped_fixed_window_size(96, 1366, 728), (1220, 712));
    }
}
