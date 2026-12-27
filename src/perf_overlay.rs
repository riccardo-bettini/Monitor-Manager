//! True click-through NVIDIA-style Gaming Performance Overlay
//! (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`).
//! Event-driven via `GetMessageW` + `SetTimer`: 0 wakeups/sec and 0% CPU when disabled.

use crate::sensors::{SensorCollector, TelemetrySnapshot};
use crate::settings::PerfOverlayConfig;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

const WS_POPUP: u32 = 0x8000_0000;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_LAYERED: u32 = 0x0008_0000;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

const SW_SHOWNA: i32 = 8;
const SW_HIDE: i32 = 0;
const ULW_ALPHA: u32 = 0x0000_0002;
const AC_SRC_OVER: u8 = 0;
const AC_SRC_ALPHA: u8 = 1;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const HWND_TOPMOST: isize = -1;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;

const WM_QUIT: u32 = 0x0012;
const WM_TIMER: u32 = 0x0113;
const WM_APP_UPDATE_PERF: u32 = 0x8003;
const TIMER_ID_PERF: usize = 2;

const TRANSPARENT_BK: i32 = 1;
const FW_NORMAL: i32 = 400;
const FW_BOLD: i32 = 700;
const ANTIALIASED_QUALITY: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    cx: i32,
    cy: i32,
}

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct BlendFunction {
    blend_op: u8,
    blend_flags: u8,
    source_constant_alpha: u8,
    alpha_format: u8,
}

#[repr(C)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
struct BitmapInfo {
    bmi_header: BitmapInfoHeader,
    bmi_colors: [u32; 1],
}

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: extern "system" fn(isize, u32, usize, isize) -> isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: isize,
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

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: isize,
        h_menu: isize,
        h_instance: isize,
        lp_param: *const c_void,
    ) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn DefWindowProcW(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn ShowWindow(hwnd: isize, n_cmd_show: i32) -> i32;
    fn GetMessageW(lp_msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn SetTimer(hwnd: isize, n_id_event: usize, u_elapse: u32, lp_timer_func: *const c_void) -> usize;
    fn KillTimer(hwnd: isize, u_id_event: usize) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> isize;
    fn UpdateLayeredWindow(
        hwnd: isize,
        hdc_dst: isize,
        ppt_dst: *const Point,
        psize: *const Size,
        hdc_src: isize,
        ppt_src: *const Point,
        cr_key: u32,
        pblend: *const BlendFunction,
        dw_flags: u32,
    ) -> i32;
    fn SetWindowPos(
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn GetDC(hwnd: isize) -> isize;
    fn ReleaseDC(hwnd: isize, hdc: isize) -> i32;
    fn SystemParametersInfoW(ui_action: u32, ui_param: u32, pv_param: *mut c_void, f_win_ini: u32) -> i32;
    fn DrawTextW(hdc: isize, lpch_text: *const u16, cch_text: i32, lprc: *mut Rect, format: u32) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn DeleteDC(hdc: isize) -> i32;
    fn SelectObject(hdc: isize, h: isize) -> isize;
    fn DeleteObject(ho: isize) -> i32;
    fn CreateDIBSection(
        hdc: isize,
        pbmi: *const BitmapInfo,
        usage: u32,
        ppv_bits: *mut *mut c_void,
        h_section: isize,
        offset: u32,
    ) -> isize;
    fn CreateFontW(
        c_height: i32,
        c_width: i32,
        c_escapement: i32,
        c_orientation: i32,
        c_weight: i32,
        b_italic: u32,
        b_underline: u32,
        b_strike_out: u32,
        i_char_set: u32,
        i_out_precision: u32,
        i_clip_precision: u32,
        i_quality: u32,
        i_pitch_and_family: u32,
        psz_face_name: *const u16,
    ) -> isize;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn GetTextExtentPoint32W(hdc: isize, lp_string: *const u16, c: i32, psizl: *mut Size) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
}

struct PerfLifecycle {
    shutdown: Arc<AtomicBool>,
    hwnd: Arc<AtomicIsize>,
}

impl Drop for PerfLifecycle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let h = self.hwnd.load(Ordering::SeqCst);
        if h != 0 {
            unsafe {
                PostMessageW(h, WM_APP_UPDATE_PERF, 0, 0);
            }
        }
    }
}

#[derive(Clone)]
pub struct PerfOverlayEngine {
    config: Arc<Mutex<PerfOverlayConfig>>,
    hwnd: Arc<AtomicIsize>,
    _lifecycle: Arc<PerfLifecycle>,
}

impl PerfOverlayEngine {
    pub fn spawn() -> Self {
        let config = Arc::new(Mutex::new(PerfOverlayConfig::default()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let hwnd = Arc::new(AtomicIsize::new(0));

        let w_cfg = Arc::clone(&config);
        let w_sd = Arc::clone(&shutdown);
        let w_hwnd = Arc::clone(&hwnd);
        std::thread::Builder::new()
            .name("perf-overlay".into())
            .spawn(move || perf_overlay_thread(w_cfg, w_sd, w_hwnd))
            .ok();

        Self {
            config,
            hwnd: Arc::clone(&hwnd),
            _lifecycle: Arc::new(PerfLifecycle { shutdown, hwnd }),
        }
    }

    pub fn update_config(&self, cfg: PerfOverlayConfig) {
        if let Ok(mut g) = self.config.lock() {
            *g = cfg;
        }
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                PostMessageW(h, WM_APP_UPDATE_PERF, 0, 0);
            }
        }
    }
}

extern "system" fn wnd_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_primary_work_area() -> [i32; 4] {
    unsafe {
        let mut rc = Rect { left: 0, top: 0, right: 1920, bottom: 1080 };
        // SPI_GETWORKAREA = 0x0030
        if SystemParametersInfoW(0x0030, 0, (&mut rc as *mut Rect).cast::<c_void>(), 0) != 0 {
            [rc.left, rc.top, rc.right, rc.bottom]
        } else {
            [0, 0, 1920, 1080]
        }
    }
}

struct StatItem {
    label: String,
    value: String,
    accent: bool,
}

fn build_stat_items(cfg: &PerfOverlayConfig, snap: &TelemetrySnapshot) -> Vec<StatItem> {
    let mut items = Vec::new();
    if cfg.show_fps {
        let val = snap.fps.map(|f| format!("{}", f)).unwrap_or_else(|| "--".into());
        items.push(StatItem { label: "FPS".into(), value: val, accent: true });
    }
    if cfg.show_gpu_usage {
        let val = snap.gpu_usage_pct.map(|v| format!("{}%", v)).unwrap_or_else(|| "N/A".into());
        items.push(StatItem { label: "GPU".into(), value: val, accent: false });
    }
    if cfg.show_gpu_temp {
        let val = snap.gpu_temp_c.map(|v| format!("{}°C", v)).unwrap_or_else(|| "--°C".into());
        items.push(StatItem { label: "GPU T".into(), value: val, accent: false });
    }
    if cfg.show_gpu_vram {
        let val = match (snap.gpu_vram_used_mb, snap.gpu_vram_total_mb) {
            (Some(u), Some(_)) => format!("{:.1}G", u as f32 / 1024.0),
            _ => "--".into(),
        };
        items.push(StatItem { label: "VRAM".into(), value: val, accent: false });
    }
    if cfg.show_cpu_usage {
        let val = snap.cpu_usage_pct.map(|v| format!("{}%", v)).unwrap_or_else(|| "--".into());
        items.push(StatItem { label: "CPU".into(), value: val, accent: false });
    }
    if cfg.show_cpu_temp {
        let val = snap.cpu_temp_c.map(|v| format!("{}°C", v)).unwrap_or_else(|| "--°C".into());
        items.push(StatItem { label: "CPU T".into(), value: val, accent: false });
    }
    if cfg.show_ram {
        items.push(StatItem {
            label: "RAM".into(),
            value: format!("{:.1}G", snap.ram_used_gb),
            accent: false,
        });
    }
    if items.is_empty() {
        items.push(StatItem {
            label: "HUD".into(),
            value: "ON".into(),
            accent: true,
        });
    }
    items
}

fn accent_rgb(cfg: &PerfOverlayConfig) -> (u8, u8, u8) {
    match cfg.accent_color.as_str() {
        "app_accent" => (240, 90, 70),
        "white" => (235, 240, 248),
        _ => (118, 185, 0), // NVIDIA Green #76B900
    }
}

#[inline]
fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    let af = a as u32;
    let pr = ((r as u32) * af + 127) / 255;
    let pg = ((g as u32) * af + 127) / 255;
    let pb = ((b as u32) * af + 127) / 255;
    (af << 24) | (pr << 16) | (pg << 8) | pb
}

fn draw_rounded_card(buf: &mut [u32], w: i32, h: i32, radius: f32, bg_alpha: u8, accent: (u8, u8, u8)) {
    let wf = w as f32;
    let hf = h as f32;
    let r = radius.min(wf * 0.5).min(hf * 0.5);
    let bg_px = argb(bg_alpha, 14, 17, 22);
    let border_alpha = bg_alpha.saturating_add(45).min(235);
    let border_px = argb(border_alpha, 62, 70, 84);
    let accent_px = argb(235, accent.0, accent.1, accent.2);

    for y in 0..h {
        let yf = y as f32 + 0.5;
        for x in 0..w {
            let xf = x as f32 + 0.5;
            let dx = if xf < r { r - xf } else if xf > wf - r { xf - (wf - r) } else { 0.0 };
            let dy = if yf < r { r - yf } else if yf > hf - r { yf - (hf - r) } else { 0.0 };
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * w + x) as usize;
            if dist <= r {
                let is_border = dist >= r - 1.2 || x == 0 || y == 0 || x == w - 1 || y == h - 1;
                let is_accent_strip = x >= 2 && x <= 4 && y >= 7 && y < h - 7 && !is_border;
                buf[idx] = if is_accent_strip {
                    accent_px
                } else if is_border {
                    border_px
                } else {
                    bg_px
                };
            } else {
                buf[idx] = 0;
            }
        }
    }
}

unsafe fn create_dib(screen_dc: isize, w: i32, h: i32) -> (isize, *mut u32) {
    let mut bmi: BitmapInfo = std::mem::zeroed();
    bmi.bmi_header.bi_size = std::mem::size_of::<BitmapInfoHeader>() as u32;
    bmi.bmi_header.bi_width = w;
    bmi.bmi_header.bi_height = -h;
    bmi.bmi_header.bi_planes = 1;
    bmi.bmi_header.bi_bit_count = 32;
    bmi.bmi_header.bi_compression = BI_RGB;
    let mut raw_ptr: *mut c_void = std::ptr::null_mut();
    let hbmp = CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut raw_ptr, 0, 0);
    (hbmp, raw_ptr.cast::<u32>())
}

unsafe fn composite_text_over(
    dst: &mut [u32],
    text_src: &[u32],
    color: (u8, u8, u8),
) {
    for (d, &s) in dst.iter_mut().zip(text_src.iter()) {
        // GDI draws white text on black scratch DIB: luminance is the coverage alpha
        let lum = ((s >> 16) & 0xFF).max((s >> 8) & 0xFF).max(s & 0xFF);
        if lum == 0 {
            continue;
        }
        let a = lum as u32;
        let inv = 255 - a;
        let da = (*d >> 24) & 0xFF;
        let dr = (*d >> 16) & 0xFF;
        let dg = (*d >> 8) & 0xFF;
        let db = *d & 0xFF;

        let sr = (color.0 as u32 * a + 127) / 255;
        let sg = (color.1 as u32 * a + 127) / 255;
        let sb = (color.2 as u32 * a + 127) / 255;

        let out_a = a + (da * inv + 127) / 255;
        let out_r = sr + (dr * inv + 127) / 255;
        let out_g = sg + (dg * inv + 127) / 255;
        let out_b = sb + (db * inv + 127) / 255;
        *d = (out_a.min(255) << 24)
            | (out_r.min(255) << 16)
            | (out_g.min(255) << 8)
            | out_b.min(255);
    }
}

unsafe fn measure_text(hdc: isize, text: &str) -> (i32, i32) {
    let w: Vec<u16> = text.encode_utf16().collect();
    let mut sz = Size { cx: 0, cy: 0 };
    if !w.is_empty() {
        GetTextExtentPoint32W(hdc, w.as_ptr(), w.len() as i32, &mut sz);
    }
    (sz.cx, sz.cy)
}

unsafe fn draw_text_scratch(hdc: isize, text: &str, x: i32, y: i32, w: i32, h: i32) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let mut rc = Rect {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    // DT_LEFT (0) | DT_VCENTER (4) | DT_SINGLELINE (0x20) | DT_NOPREFIX (0x800)
    DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut rc, 0x0824);
}

fn perf_overlay_thread(
    config: Arc<Mutex<PerfOverlayConfig>>,
    shutdown: Arc<AtomicBool>,
    hwnd_out: Arc<AtomicIsize>,
) {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = to_wide_null("MonitorManagerPerfOverlay");
        let wnd_name = to_wide_null("Monitor Manager Perf HUD");
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: 0,
            h_cursor: 0,
            hbr_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: cls.as_ptr(),
            h_icon_sm: 0,
        };
        RegisterClassExW(&wc);

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            cls.as_ptr(),
            wnd_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            100,
            40,
            0,
            0,
            hinst,
            std::ptr::null(),
        );
        if hwnd == 0 {
            return;
        }
        hwnd_out.store(hwnd, Ordering::Release);

        let mut collector: Option<SensorCollector> = None;
        let mut visible = false;
        let mut active_timer_ms: u32 = 0;

        let mut dib_w = 0i32;
        let mut dib_h = 0i32;
        let mut hbmp = 0isize;
        let mut bits: *mut u32 = std::ptr::null_mut();
        let mut scratch_hbmp = 0isize;
        let mut scratch_bits: *mut u32 = std::ptr::null_mut();

        // Cached GDI fonts & rounded card background to avoid per-tick allocations and sqrt rasterization
        let mut cached_scale: u8 = 0;
        let mut font_lbl: isize = 0;
        let mut font_val: isize = 0;
        let mut cached_bg_key: (i32, i32, u8, (u8, u8, u8), u16) = (0, 0, 0, (0, 0, 0), 0);
        let mut cached_bg_buf: Vec<u32> = Vec::new();
        let mut last_win_rect: (i32, i32, i32, i32) = (i32::MIN, i32::MIN, 0, 0);
        let mut last_rendered_sig: Option<(Vec<(String, String, bool)>, String, String, i32, i32, u8, u8, String)> = None;

        if shutdown.load(Ordering::SeqCst) {
            DestroyWindow(hwnd);
            return;
        }
        PostMessageW(hwnd, WM_APP_UPDATE_PERF, 0, 0);

        let mut msg: Msg = std::mem::zeroed();
        while !shutdown.load(Ordering::SeqCst) {
            let ret = GetMessageW(&mut msg, 0, 0, 0);
            if ret <= 0 || msg.message == WM_QUIT || shutdown.load(Ordering::SeqCst) {
                break;
            }
            if msg.message != WM_APP_UPDATE_PERF && msg.message != WM_TIMER {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                continue;
            }

            let cfg = config.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if !cfg.enabled {
                if active_timer_ms != 0 {
                    KillTimer(hwnd, TIMER_ID_PERF);
                    active_timer_ms = 0;
                }
                if visible {
                    ShowWindow(hwnd, SW_HIDE);
                    visible = false;
                }
                collector = None;
                // Free DIBs, fonts & cached background buffer when HUD is turned off (0 retained GDI handles)
                if hbmp != 0 {
                    DeleteObject(hbmp);
                    hbmp = 0;
                    bits = std::ptr::null_mut();
                }
                if scratch_hbmp != 0 {
                    DeleteObject(scratch_hbmp);
                    scratch_hbmp = 0;
                    scratch_bits = std::ptr::null_mut();
                }
                if font_lbl != 0 {
                    DeleteObject(font_lbl);
                    font_lbl = 0;
                }
                if font_val != 0 {
                    DeleteObject(font_val);
                    font_val = 0;
                }
                cached_scale = 0;
                dib_w = 0;
                dib_h = 0;
                cached_bg_buf.clear();
                cached_bg_buf.shrink_to_fit();
                cached_bg_key = (0, 0, 0, (0, 0, 0), 0);
                last_win_rect = (i32::MIN, i32::MIN, 0, 0);
                last_rendered_sig = None;
                continue;
            }

            let refresh = cfg.refresh_ms.clamp(250, 5000);
            if active_timer_ms != refresh {
                if active_timer_ms != 0 {
                    KillTimer(hwnd, TIMER_ID_PERF);
                }
                SetTimer(hwnd, TIMER_ID_PERF, refresh, std::ptr::null());
                active_timer_ms = refresh;
            }

            let col = collector.get_or_insert_with(SensorCollector::new);
            let want_gpu = cfg.show_gpu_usage || cfg.show_gpu_temp || cfg.show_gpu_vram;
            let snap = col.sample(want_gpu, cfg.show_fps);
            let items = build_stat_items(&cfg, &snap);

            let sig = (
                items
                    .iter()
                    .map(|it| (it.label.clone(), it.value.clone(), it.accent))
                    .collect::<Vec<_>>(),
                cfg.layout.clone(),
                cfg.position.clone(),
                cfg.offset_x,
                cfg.offset_y,
                cfg.opacity,
                cfg.scale,
                cfg.accent_color.clone(),
            );
            if visible && last_rendered_sig.as_ref() == Some(&sig) {
                continue;
            }

            let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd as _).max(96);
            let scale_u8 = cfg.scale.clamp(80, 150);
            let effective_scale_key = ((scale_u8 as u16) * (dpi as u16) / 96).max(80);
            let scale = (effective_scale_key as f32) / 100.0;
            if (effective_scale_key.min(255) as u8) != cached_scale || font_lbl == 0 || font_val == 0 {
                if font_lbl != 0 {
                    DeleteObject(font_lbl);
                }
                if font_val != 0 {
                    DeleteObject(font_val);
                }
                let font_face = to_wide_null("Segoe UI");
                let lbl_h = (13.0 * scale).round() as i32;
                let val_h = (15.0 * scale).round() as i32;
                font_lbl = CreateFontW(-lbl_h, 0, 0, 0, FW_NORMAL, 0, 0, 0, 0, 0, 0, ANTIALIASED_QUALITY, 0, font_face.as_ptr());
                font_val = CreateFontW(-val_h, 0, 0, 0, FW_BOLD, 0, 0, 0, 0, 0, 0, ANTIALIASED_QUALITY, 0, font_face.as_ptr());
                cached_scale = effective_scale_key.min(255) as u8;
            }

            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                continue;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                ReleaseDC(0, screen_dc);
                continue;
            }

            let pad_x = (14.0 * scale).round() as i32;
            let pad_y = (9.0 * scale).round() as i32;
            let gap_lv = (5.0 * scale).round() as i32;
            let gap_item = (14.0 * scale).round() as i32;
            let row_h = (22.0 * scale).round() as i32;

            let orig_font = SelectObject(mem_dc, font_lbl);
            let mut item_dims: Vec<(i32, i32)> = Vec::with_capacity(items.len());
            for it in &items {
                SelectObject(mem_dc, font_lbl);
                let (lw, _) = measure_text(mem_dc, &it.label);
                SelectObject(mem_dc, font_val);
                let (vw, _) = measure_text(mem_dc, &it.value);
                item_dims.push((lw, vw));
            }

            let is_vertical = cfg.layout == "vertical";
            let (w, h) = if is_vertical {
                let max_lw = item_dims.iter().map(|d| d.0).max().unwrap_or(30);
                let max_vw = item_dims.iter().map(|d| d.1).max().unwrap_or(30);
                let total_w = (pad_x * 2 + max_lw + gap_item + max_vw).max(150);
                let total_h = pad_y * 2 + (items.len() as i32) * row_h;
                (total_w, total_h)
            } else {
                let sum_w: i32 = item_dims
                    .iter()
                    .enumerate()
                    .map(|(i, (lw, vw))| lw + gap_lv + vw + if i + 1 < item_dims.len() { gap_item } else { 0 })
                    .sum();
                let total_w = (pad_x * 2 + sum_w + 6).max(120);
                let total_h = pad_y * 2 + row_h;
                (total_w, total_h)
            };

            if w != dib_w || h != dib_h || hbmp == 0 || scratch_hbmp == 0 {
                if hbmp != 0 {
                    DeleteObject(hbmp);
                }
                if scratch_hbmp != 0 {
                    DeleteObject(scratch_hbmp);
                }
                let (b, p) = create_dib(screen_dc, w, h);
                hbmp = b;
                bits = p;
                let (sb, sp) = create_dib(screen_dc, w, h);
                scratch_hbmp = sb;
                scratch_bits = sp;
                dib_w = w;
                dib_h = h;
            }

            if hbmp != 0 && !bits.is_null() && scratch_hbmp != 0 && !scratch_bits.is_null() {
                let px_count = (w as usize) * (h as usize);
                let dst_buf = std::slice::from_raw_parts_mut(bits, px_count);
                let bg_alpha = ((cfg.opacity.clamp(15, 100) as f32 / 100.0) * 240.0).round() as u8;
                let acc = accent_rgb(&cfg);
                let bg_key = (w, h, bg_alpha, acc, effective_scale_key);
                if cached_bg_key != bg_key || cached_bg_buf.len() != px_count {
                    cached_bg_buf.resize(px_count, 0);
                    draw_rounded_card(&mut cached_bg_buf, w, h, 9.0 * scale, bg_alpha, acc);
                    cached_bg_key = bg_key;
                }
                dst_buf.copy_from_slice(&cached_bg_buf);

                let old_bmp = SelectObject(mem_dc, scratch_hbmp);
                SetBkMode(mem_dc, TRANSPARENT_BK);
                SetTextColor(mem_dc, 0x00FF_FFFF);

                let scratch_buf = std::slice::from_raw_parts_mut(scratch_bits, px_count);

                // Pass 1: Labels (muted slate #9BA4B5)
                scratch_buf.fill(0);
                SelectObject(mem_dc, font_lbl);
                if is_vertical {
                    let mut cy = pad_y;
                    let max_lw = item_dims.iter().map(|d| d.0).max().unwrap_or(60) + 8;
                    for it in &items {
                        draw_text_scratch(mem_dc, &it.label, pad_x, cy, max_lw, row_h);
                        cy += row_h;
                    }
                } else {
                    let mut cx = pad_x + 4;
                    for (it, (lw, vw)) in items.iter().zip(item_dims.iter()) {
                        draw_text_scratch(mem_dc, &it.label, cx, pad_y, *lw + 4, row_h);
                        cx += lw + gap_lv + vw + gap_item;
                    }
                }
                composite_text_over(dst_buf, scratch_buf, (158, 168, 184));

                // Pass 2: Standard Values (crisp white)
                scratch_buf.fill(0);
                SelectObject(mem_dc, font_val);
                if is_vertical {
                    let mut cy = pad_y;
                    for (it, (_, vw)) in items.iter().zip(item_dims.iter()) {
                        if !it.accent {
                            draw_text_scratch(mem_dc, &it.value, w - pad_x - *vw - 2, cy, *vw + 6, row_h);
                        }
                        cy += row_h;
                    }
                } else {
                    let mut cx = pad_x + 4;
                    for (it, (lw, vw)) in items.iter().zip(item_dims.iter()) {
                        if !it.accent {
                            draw_text_scratch(mem_dc, &it.value, cx + lw + gap_lv, pad_y, *vw + 4, row_h);
                        }
                        cx += lw + gap_lv + vw + gap_item;
                    }
                }
                composite_text_over(dst_buf, scratch_buf, (242, 246, 252));

                // Pass 3: Accent Values (FPS)
                scratch_buf.fill(0);
                if is_vertical {
                    let mut cy = pad_y;
                    for (it, (_, vw)) in items.iter().zip(item_dims.iter()) {
                        if it.accent {
                            draw_text_scratch(mem_dc, &it.value, w - pad_x - *vw - 2, cy, *vw + 6, row_h);
                        }
                        cy += row_h;
                    }
                } else {
                    let mut cx = pad_x + 4;
                    for (it, (lw, vw)) in items.iter().zip(item_dims.iter()) {
                        if it.accent {
                            draw_text_scratch(mem_dc, &it.value, cx + lw + gap_lv, pad_y, *vw + 4, row_h);
                        }
                        cx += lw + gap_lv + vw + gap_item;
                    }
                }
                composite_text_over(dst_buf, scratch_buf, acc);

                // Present via UpdateLayeredWindow
                SelectObject(mem_dc, hbmp);
                let area = get_primary_work_area();
                let (pos_x, pos_y) = match cfg.position.as_str() {
                    "top_left" => (area[0] + cfg.offset_x, area[1] + cfg.offset_y),
                    "bottom_left" => (area[0] + cfg.offset_x, area[3] - h - cfg.offset_y),
                    "bottom_right" => (area[2] - w - cfg.offset_x, area[3] - h - cfg.offset_y),
                    _ => (area[2] - w - cfg.offset_x, area[1] + cfg.offset_y),
                };
                let pt_dst = Point { x: pos_x, y: pos_y };
                let sz = Size { cx: w, cy: h };
                let pt_src = Point { x: 0, y: 0 };
                let bf = BlendFunction {
                    blend_op: AC_SRC_OVER,
                    blend_flags: 0,
                    source_constant_alpha: 255,
                    alpha_format: AC_SRC_ALPHA,
                };
                UpdateLayeredWindow(hwnd, screen_dc, &pt_dst, &sz, mem_dc, &pt_src, 0, &bf, ULW_ALPHA);
                let win_rect = (pos_x, pos_y, w, h);
                if !visible || win_rect != last_win_rect {
                    SetWindowPos(hwnd, HWND_TOPMOST, pos_x, pos_y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                    last_win_rect = win_rect;
                }
                SelectObject(mem_dc, old_bmp);

                if !visible {
                    ShowWindow(hwnd, SW_SHOWNA);
                    visible = true;
                }
                last_rendered_sig = Some(sig);
            }

            if orig_font != 0 {
                SelectObject(mem_dc, orig_font);
            }
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);
        }

        if active_timer_ms != 0 {
            KillTimer(hwnd, TIMER_ID_PERF);
        }
        if font_lbl != 0 {
            DeleteObject(font_lbl);
        }
        if font_val != 0 {
            DeleteObject(font_val);
        }
        if hbmp != 0 {
            DeleteObject(hbmp);
        }
        if scratch_hbmp != 0 {
            DeleteObject(scratch_hbmp);
        }
        DestroyWindow(hwnd);
        hwnd_out.store(0, Ordering::Release);
    }
}
