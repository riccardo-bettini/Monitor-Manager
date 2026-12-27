//! Automation engines for Monitor Manager:
//! - Global Keyboard Shortcuts via Win32 `RegisterHotKey`
//! - Night Care schedule (automatic Blue Light filter hours)

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_NOREPEAT: u32 = 0x4000;
const WM_HOTKEY: u32 = 0x0312;
const WM_QUIT: u32 = 0x0012;
const WM_APP_RELOAD_HOTKEYS: u32 = 0x8001;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct SystemTime {
    w_year: u16,
    w_month: u16,
    w_day_of_week: u16,
    w_day: u16,
    w_hour: u16,
    w_minute: u16,
    w_second: u16,
    w_milliseconds: u16,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterHotKey(hwnd: isize, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: isize, id: i32) -> i32;
    fn GetMessageW(lp_msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn PeekMessageW(lp_msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove_msg: u32) -> i32;
    fn PostThreadMessageW(id_thread: u32, msg: u32, w_param: usize, l_param: isize) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lp_system_time: *mut SystemTime);
    fn GetCurrentThreadId() -> u32;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: i32,
    pub action: String, // e.g. "brightness_up", "brightness_down", "cycle_gamevisual", "toggle_hdr", "toggle_crosshair", "cycle_input", "night_care"
    pub modifiers: u32, // bitmask: MOD_ALT(1) | MOD_CONTROL(2) | MOD_SHIFT(4)
    pub vk: u32,        // Win32 Virtual-Key code
    pub enabled: bool,
}

impl HotkeyBinding {
    pub fn shortcut_label(&self) -> String {
        let mut parts = Vec::new();
        if (self.modifiers & MOD_CONTROL) != 0 {
            parts.push("Ctrl".to_string());
        }
        if (self.modifiers & MOD_ALT) != 0 {
            parts.push("Alt".to_string());
        }
        if (self.modifiers & MOD_SHIFT) != 0 {
            parts.push("Shift".to_string());
        }
        parts.push(vk_to_label(self.vk));
        parts.join(" + ")
    }
}

pub fn default_hotkeys() -> Vec<HotkeyBinding> {
    vec![
        HotkeyBinding {
            id: 1,
            action: "brightness_up".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: 0x26, // VK_UP
            enabled: true,
        },
        HotkeyBinding {
            id: 2,
            action: "brightness_down".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: 0x28, // VK_DOWN
            enabled: true,
        },
        HotkeyBinding {
            id: 3,
            action: "cycle_gamevisual".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: b'G' as u32,
            enabled: true,
        },
        HotkeyBinding {
            id: 4,
            action: "toggle_crosshair".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: b'X' as u32,
            enabled: true,
        },
        HotkeyBinding {
            id: 5,
            action: "toggle_hdr".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: b'H' as u32,
            enabled: true,
        },
        HotkeyBinding {
            id: 6,
            action: "cycle_input".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: b'I' as u32,
            enabled: true,
        },
        HotkeyBinding {
            id: 7,
            action: "night_care".into(),
            modifiers: MOD_CONTROL | MOD_ALT,
            vk: b'N' as u32,
            enabled: true,
        },
    ]
}

pub fn vk_to_label(vk: u32) -> String {
    match vk {
        0x26 => "Up".into(),
        0x28 => "Down".into(),
        0x25 => "Left".into(),
        0x27 => "Right".into(),
        0x20 => "Space".into(),
        0x0D => "Enter".into(),
        0x1B => "Esc".into(),
        0x70..=0x7B => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        _ => format!("0x{vk:02X}"),
    }
}

pub fn parse_shortcut_text(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0u32;
    let mut vk = 0u32;
    for tok in s.split('+').map(|p| p.trim().to_uppercase()) {
        match tok.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "UP" => vk = 0x26,
            "DOWN" => vk = 0x28,
            "LEFT" => vk = 0x25,
            "RIGHT" => vk = 0x27,
            "SPACE" => vk = 0x20,
            "ENTER" | "RETURN" => vk = 0x0D,
            "ESC" | "ESCAPE" => vk = 0x1B,
            f if f.starts_with('F') => {
                if let Ok(n) = f[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        vk = 0x70 + n - 1;
                    }
                }
            }
            c if c.len() == 1 => {
                let ch = c.as_bytes()[0];
                if ch.is_ascii_alphanumeric() {
                    vk = ch as u32;
                }
            }
            _ => {}
        }
    }
    if mods != 0 && vk != 0 {
        Some((mods, vk))
    } else {
        None
    }
}

struct HotkeyServiceLifecycle {
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread_id: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl Drop for HotkeyServiceLifecycle {
    fn drop(&mut self) {
        self.shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        let tid = self.thread_id.load(std::sync::atomic::Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

/// Manages real Windows global hotkeys on a dedicated event-driven message thread (0 wakeups in idle).
#[derive(Clone)]
pub struct GlobalHotkeyService {
    desired: Arc<Mutex<(bool, Vec<HotkeyBinding>, u64)>>,
    thread_id: std::sync::Arc<std::sync::atomic::AtomicU32>,
    _lifecycle: Arc<HotkeyServiceLifecycle>,
}

impl GlobalHotkeyService {
    pub fn spawn<F>(on_trigger: F) -> Self
    where
        F: Fn(String) + Send + 'static,
    {
        let desired = Arc::new(Mutex::new((true, default_hotkeys(), 1u64)));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_id = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let worker_desired = Arc::clone(&desired);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_tid = Arc::clone(&thread_id);
        std::thread::Builder::new()
            .name("global-hotkeys".into())
            .spawn(move || unsafe {
                // Force Win32 message queue creation BEFORE publishing thread ID
                let mut init_msg: Msg = std::mem::zeroed();
                let _ = PeekMessageW(&mut init_msg, 0, 0, 0, 0);
                let tid = GetCurrentThreadId();
                worker_tid.store(tid, std::sync::atomic::Ordering::Release);

                let mut registered_ids: Vec<i32> = Vec::new();
                let mut active_bindings: Vec<HotkeyBinding> = Vec::new();
                let mut applied_gen = 0u64;

                let apply_latest = |registered_ids: &mut Vec<i32>,
                                    active_bindings: &mut Vec<HotkeyBinding>,
                                    applied_gen: &mut u64| {
                    let next_cfg = {
                        let g = worker_desired.lock().unwrap_or_else(|e| e.into_inner());
                        if g.2 != *applied_gen {
                            Some((g.0, g.1.clone(), g.2))
                        } else {
                            None
                        }
                    };
                    if let Some((enabled, list, gen)) = next_cfg {
                        for id in registered_ids.drain(..) {
                            UnregisterHotKey(0, id);
                        }
                        active_bindings.clear();
                        if enabled {
                            for b in list {
                                if b.enabled && b.vk != 0 {
                                    if RegisterHotKey(0, b.id, b.modifiers | MOD_NOREPEAT, b.vk) != 0
                                    {
                                        registered_ids.push(b.id);
                                        active_bindings.push(b);
                                    }
                                }
                            }
                        }
                        *applied_gen = gen;
                    }
                };

                // Initial registration
                apply_latest(&mut registered_ids, &mut active_bindings, &mut applied_gen);

                let mut msg: Msg = std::mem::zeroed();
                while !worker_shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                    let ret = GetMessageW(&mut msg, 0, 0, 0);
                    if ret <= 0 {
                        break;
                    }
                    if msg.message == WM_APP_RELOAD_HOTKEYS {
                        apply_latest(&mut registered_ids, &mut active_bindings, &mut applied_gen);
                    } else if msg.message == WM_HOTKEY {
                        let id = msg.w_param as i32;
                        if let Some(b) = active_bindings.iter().find(|item| item.id == id) {
                            on_trigger(b.action.clone());
                        }
                    }
                }

                for id in registered_ids.drain(..) {
                    UnregisterHotKey(0, id);
                }
            })
            .ok();

        Self {
            desired,
            thread_id: Arc::clone(&thread_id),
            _lifecycle: Arc::new(HotkeyServiceLifecycle { shutdown, thread_id }),
        }
    }

    pub fn update_bindings(&self, enabled: bool, bindings: Vec<HotkeyBinding>) {
        if let Ok(mut g) = self.desired.lock() {
            g.0 = enabled;
            g.1 = bindings;
            g.2 = g.2.wrapping_add(1);
        }
        let tid = self.thread_id.load(std::sync::atomic::Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_APP_RELOAD_HOTKEYS, 0, 0);
            }
        }
    }
}

pub fn current_local_hour() -> u8 {
    unsafe {
        let mut st: SystemTime = std::mem::zeroed();
        GetLocalTime(&mut st);
        st.w_hour as u8
    }
}

pub fn is_night_care_hour(hour: u8, start_hour: u8, end_hour: u8) -> bool {
    if start_hour == end_hour {
        return false;
    }
    if start_hour < end_hour {
        hour >= start_hour && hour < end_hour
    } else {
        hour >= start_hour || hour < end_hour
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_night_care_hours() {
        assert!(is_night_care_hour(23, 21, 7));
        assert!(is_night_care_hour(3, 21, 7));
        assert!(!is_night_care_hour(14, 21, 7));
    }

    #[test]
    fn parses_and_formats_hotkey_shortcuts() {
        let (mods, vk) = parse_shortcut_text("Ctrl + Alt + G").unwrap();
        let b = HotkeyBinding {
            id: 1,
            action: "cycle_gamevisual".into(),
            modifiers: mods,
            vk,
            enabled: true,
        };
        assert_eq!(b.shortcut_label(), "Ctrl + Alt + G");
    }

    #[test]
    fn parse_shortcut_supports_enter_and_esc() {
        assert!(parse_shortcut_text("Ctrl + Alt + Enter").is_some());
        assert!(parse_shortcut_text("Ctrl + Shift + Esc").is_some());
    }
}
