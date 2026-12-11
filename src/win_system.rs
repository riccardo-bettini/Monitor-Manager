//! Windows OS integrations for Monitor Manager:
//! - Native File Open / Save Dialogs (`GetOpenFileNameW` / `GetSaveFileNameW`)
//! - Monitor Work-Area & Bounds Queries (`EnumDisplayMonitors` / `GetMonitorInfoW`)

use std::ffi::c_void;
use std::path::PathBuf;

const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
}

#[repr(C)]
struct MonitorInfoExW {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
    sz_device: [u16; 32],
}

#[repr(C)]
struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: isize,
    h_instance: isize,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: isize,
    lp_template_name: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

#[link(name = "user32")]
extern "system" {
    fn EnumDisplayMonitors(
        hdc: isize,
        lprc_clip: *const Rect,
        lpfn_enum: extern "system" fn(isize, isize, *mut Rect, isize) -> i32,
        dw_data: isize,
    ) -> i32;
    fn GetMonitorInfoW(h_monitor: isize, lpmi: *mut MonitorInfo) -> i32;
}

#[link(name = "comdlg32")]
extern "system" {
    fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    fn GetSaveFileNameW(lpofn: *mut OpenFileNameW) -> i32;
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns monitor `[left, top, right, bottom]` (`work_area` and `full_bounds`) by GDI device name (`\\.\DISPLAY1`),
/// falling back to display index if not found.
pub fn get_monitor_rects_by_gdi(gdi_device: &str, fallback_index: usize) -> Option<([i32; 4], [i32; 4])> {
    struct Ctx {
        items: Vec<(String, [i32; 4], [i32; 4])>,
    }

    extern "system" fn mon_proc(
        hmon: isize,
        _hdc: isize,
        _lprc: *mut Rect,
        dw_data: isize,
    ) -> i32 {
        unsafe {
            let ctx = &mut *(dw_data as *mut Ctx);
            let mut mi: MonitorInfoExW = std::mem::zeroed();
            mi.cb_size = std::mem::size_of::<MonitorInfoExW>() as u32;
            if GetMonitorInfoW(hmon, (&mut mi as *mut MonitorInfoExW).cast::<MonitorInfo>()) != 0 {
                let end = mi.sz_device.iter().position(|&c| c == 0).unwrap_or(mi.sz_device.len());
                let dev = String::from_utf16_lossy(&mi.sz_device[..end]).trim().to_string();
                let work = [
                    mi.rc_work.left,
                    mi.rc_work.top,
                    mi.rc_work.right,
                    mi.rc_work.bottom,
                ];
                let full = [
                    mi.rc_monitor.left,
                    mi.rc_monitor.top,
                    mi.rc_monitor.right,
                    mi.rc_monitor.bottom,
                ];
                ctx.items.push((dev, work, full));
            }
            1
        }
    }

    let mut ctx = Ctx { items: Vec::new() };
    unsafe {
        EnumDisplayMonitors(0, std::ptr::null(), mon_proc, (&mut ctx as *mut Ctx) as isize);
    }
    if !gdi_device.is_empty() {
        if let Some((_, w, f)) = ctx
            .items
            .iter()
            .find(|(dev, _, _)| dev.eq_ignore_ascii_case(gdi_device))
        {
            return Some((*w, *f));
        }
    }
    ctx.items
        .get(fallback_index)
        .map(|(_, w, f)| (*w, *f))
        .or_else(|| ctx.items.first().map(|(_, w, f)| (*w, *f)))
}

/// Returns monitor `[left, top, right, bottom]` (`work_area` and `full_bounds`) by monitor display index (`0..N`).
#[allow(dead_code)]
pub fn get_monitor_rects(monitor_index: usize) -> Option<([i32; 4], [i32; 4])> {
    get_monitor_rects_by_gdi("", monitor_index)
}

/// Shows a native Windows File Open dialog and returns the selected file path.
pub fn pick_open_file(title: &str, filter_pairs: &[(&str, &str)]) -> Option<PathBuf> {
    run_file_dialog(false, title, "", filter_pairs)
}

/// Shows a native Windows File Save dialog and returns the chosen path.
pub fn pick_save_file(
    title: &str,
    default_filename: &str,
    filter_pairs: &[(&str, &str)],
) -> Option<PathBuf> {
    run_file_dialog(true, title, default_filename, filter_pairs)
}

fn run_file_dialog(
    save: bool,
    title: &str,
    default_filename: &str,
    filter_pairs: &[(&str, &str)],
) -> Option<PathBuf> {
    let mut filter_w: Vec<u16> = Vec::new();
    for (desc, pat) in filter_pairs {
        filter_w.extend(desc.encode_utf16());
        filter_w.push(0);
        filter_w.extend(pat.encode_utf16());
        filter_w.push(0);
    }
    if filter_w.is_empty() {
        filter_w.push(0);
    }
    filter_w.push(0);

    let mut file_buf = vec![0u16; 1024];
    for (i, ch) in default_filename.encode_utf16().take(file_buf.len() - 1).enumerate() {
        file_buf[i] = ch;
    }

    let derived_ext = filter_pairs
        .first()
        .and_then(|(_, pat)| pat.split(';').next())
        .map(|p| p.trim().trim_start_matches('*').trim_start_matches('.'))
        .filter(|ext| !ext.is_empty() && *ext != "*");
    let title_w = to_wide_null(title);
    let def_ext = derived_ext.map(to_wide_null);

    unsafe {
        let mut ofn: OpenFileNameW = std::mem::zeroed();
        ofn.l_struct_size = std::mem::size_of::<OpenFileNameW>() as u32;
        ofn.lpstr_filter = if filter_pairs.is_empty() {
            std::ptr::null()
        } else {
            filter_w.as_ptr()
        };
        ofn.n_filter_index = 1;
        ofn.lpstr_file = file_buf.as_mut_ptr();
        ofn.n_max_file = file_buf.len() as u32;
        ofn.lpstr_title = title_w.as_ptr();
        ofn.lpstr_def_ext = def_ext.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        ofn.flags = if save {
            OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR
        } else {
            OFN_PATHMUSTEXIST | OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR
        };

        let ok = if save {
            GetSaveFileNameW(&mut ofn)
        } else {
            GetOpenFileNameW(&mut ofn)
        };
        if ok == 0 {
            return None;
        }
        let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
        let s = String::from_utf16_lossy(&file_buf[..end]);
        if s.is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_rects_query_does_not_panic() {
        let _ = get_monitor_rects(0);
    }
}
