#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use slint::{Model, ModelRc, VecModel};
use std::rc::Rc;

slint::include_modules!();

fn make_sample_monitors() -> Vec<UiMonitor> {
    let asus = UiMonitor {
        id: 0,
        name: "ASUS TUF Gaming VG27A".into(),
        brand: "ASUS".into(),
        resolution: "2560x1440 | 165Hz".into(),
        is_primary: true,
        ddc_supported: true,
        is_internal_wmi: false,
        brightness: 75,
        brightness_max: 100,
        brightness_sup: true,
        contrast: 50,
        contrast_max: 100,
        contrast_sup: true,
        sharpness: 50,
        sharpness_max: 100,
        sharpness_sup: true,
        saturation: 50,
        saturation_max: 100,
        saturation_sup: true,
        red_gain: 50,
        green_gain: 50,
        blue_gain: 50,
        rgb_sup: true,
        color_temp: 0x05,
        color_temp_sup: true,
        volume: 40,
        volume_sup: true,
        input_source: 0x0F,
        input_sup: true,
        current_hz: 165,
        available_hz: ModelRc::from(Rc::new(VecModel::from(vec![60, 120, 144, 165]))),
        dpi_scale_pct: 100,
        available_dpi_scales: ModelRc::from(Rc::new(VecModel::from(vec![100, 125, 150, 175]))),
        orientation_deg: 0,
        is_asus: true,
        blue_light: 2,
        blue_light_max: 4,
        blue_light_sup: true,
        vivid_pixel: 25,
        vivid_pixel_max: 100,
        vivid_pixel_sup: true,
        shadow_boost: 1,
        shadow_boost_max: 3,
        shadow_boost_sup: true,
        variable_od: 3,
        variable_od_max: 5,
        variable_od_sup: true,
        elmb_sup: true,
        aspect_control_sup: true,
        aspect_control_options: ModelRc::from(Rc::new(VecModel::from(vec![
            UiVcpOption { value: 2, label: "Pieno (21:9)".into() },
            UiVcpOption { value: 3, label: "16:9 (Aspect)".into() },
            UiVcpOption { value: 1, label: "1:1 / Quadrato".into() },
            UiVcpOption { value: 4, label: "16:9 (27\" Sim.)".into() },
            UiVcpOption { value: 5, label: "16:9 (24.5\" Sim.)".into() },
        ]))),
        color_space_sup: true,
        bright_preset_1: 100,
        bright_preset_2: 65,
        bright_preset_3: 35,
        bright_preset_4: 15,
        adapter_name: "NVIDIA GeForce RTX 4070".into(),
        active_signal_res: "2560 x 1440".into(),
        bit_depth: "10 bit".into(),
        color_format: "RGB".into(),
        win_color_space: "SDR (Standard Dynamic Range)".into(),
        input_options: ModelRc::from(Rc::new(VecModel::from(vec![
            UiVcpOption { value: 15, label: "DisplayPort 1".into() },
            UiVcpOption { value: 17, label: "HDMI 1".into() },
            UiVcpOption { value: 18, label: "HDMI 2".into() },
        ]))),
        ..Default::default()
    };

    let aoc = UiMonitor {
        id: 1,
        name: "AOC Q27G2G4".into(),
        brand: "AOC".into(),
        resolution: "2560x1440 | 144Hz".into(),
        is_primary: false,
        ddc_supported: true,
        is_internal_wmi: false,
        brightness: 65,
        brightness_max: 100,
        brightness_sup: true,
        contrast: 50,
        contrast_max: 100,
        contrast_sup: true,
        sharpness: 50,
        sharpness_max: 100,
        sharpness_sup: true,
        saturation: 50,
        saturation_max: 100,
        saturation_sup: true,
        red_gain: 50,
        green_gain: 50,
        blue_gain: 50,
        rgb_sup: true,
        color_temp: 0x05,
        color_temp_sup: true,
        volume: 0,
        volume_sup: false,
        input_source: 0x0F,
        input_sup: true,
        current_hz: 144,
        available_hz: ModelRc::from(Rc::new(VecModel::from(vec![60, 120, 144]))),
        dpi_scale_pct: 100,
        available_dpi_scales: ModelRc::from(Rc::new(VecModel::from(vec![100, 125, 150]))),
        orientation_deg: 0,
        is_aoc: true,
        aoc_frame_counter_hw: true,
        aoc_dial_point_hw: true,
        aoc_low_blue: 1,
        aoc_low_blue_hw: true,
        aoc_overdrive: 2,
        aoc_overdrive_hw: true,
        aoc_shadow_control: 50,
        aoc_shadow_hw: true,
        aoc_game_color: 10,
        aoc_game_color_hw: true,
        bright_preset_1: 100,
        bright_preset_2: 65,
        bright_preset_3: 35,
        bright_preset_4: 15,
        adapter_name: "NVIDIA GeForce RTX 4070".into(),
        active_signal_res: "2560 x 1440".into(),
        bit_depth: "8 bit".into(),
        color_format: "RGB".into(),
        win_color_space: "SDR (Standard Dynamic Range)".into(),
        input_options: ModelRc::from(Rc::new(VecModel::from(vec![
            UiVcpOption { value: 15, label: "DisplayPort 1".into() },
            UiVcpOption { value: 17, label: "HDMI 1".into() },
        ]))),
        ..Default::default()
    };

    let laptop = UiMonitor {
        id: 2,
        name: "Schermo Integrato (eDP)".into(),
        brand: "Laptop".into(),
        resolution: "1920x1080 | 144Hz".into(),
        is_primary: false,
        ddc_supported: false,
        is_internal_wmi: true,
        brightness: 70,
        brightness_max: 100,
        brightness_sup: true,
        contrast: 50,
        contrast_max: 100,
        contrast_sup: false,
        current_hz: 144,
        available_hz: ModelRc::from(Rc::new(VecModel::from(vec![60, 144]))),
        dpi_scale_pct: 100,
        available_dpi_scales: ModelRc::from(Rc::new(VecModel::from(vec![100, 125, 150]))),
        orientation_deg: 0,
        bright_preset_1: 100,
        bright_preset_2: 65,
        bright_preset_3: 35,
        bright_preset_4: 15,
        adapter_name: "AMD Radeon(TM) Graphics".into(),
        active_signal_res: "1920 x 1080".into(),
        bit_depth: "8 bit".into(),
        color_format: "RGB".into(),
        win_color_space: "SDR (Standard Dynamic Range)".into(),
        ..Default::default()
    };

    vec![asus, aoc, laptop]
}

fn update_monitor<F: FnOnce(&mut UiMonitor)>(ui: &AppWindow, id: i32, f: F) {
    let model = ui.get_monitors();
    for i in 0..model.row_count() {
        if let Some(mut m) = model.row_data(i) {
            if m.id == id {
                f(&mut m);
                model.set_row_data(i, m);
                break;
            }
        }
    }
    ui.invoke_sync_current_values();
}

fn apply_vcp_to_monitor(m: &mut UiMonitor, code: i32, val: i32) {
    match code {
        0x10 => m.brightness = val,
        0x12 => m.contrast = val,
        0x14 => m.color_temp = val,
        0x16 => m.red_gain = val,
        0x18 => m.green_gain = val,
        0x1A => m.blue_gain = val,
        0x60 => m.input_source = val,
        0x62 => m.volume = val,
        0x87 => m.sharpness = val,
        0x8A => m.saturation = val,
        _ => {}
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    let monitors = Rc::new(VecModel::from(make_sample_monitors()));
    ui.set_monitors(ModelRc::from(monitors));
    let hotkeys = Rc::new(VecModel::from(vec![
        UiHotkeyItem { id: 1, action: "brightness_up".into(), label_it: "Aumenta Luminosità (+10)".into(), label_en: "Brightness Up (+10)".into(), shortcut: "Ctrl + Alt + Up".into(), enabled: true },
        UiHotkeyItem { id: 2, action: "brightness_down".into(), label_it: "Riduci Luminosità (-10)".into(), label_en: "Brightness Down (-10)".into(), shortcut: "Ctrl + Alt + Down".into(), enabled: true },
        UiHotkeyItem { id: 3, action: "cycle_gamevisual".into(), label_it: "Cicla Modalità GameVisual".into(), label_en: "Cycle GameVisual Mode".into(), shortcut: "Ctrl + Alt + G".into(), enabled: true },
        UiHotkeyItem { id: 4, action: "toggle_crosshair".into(), label_it: "Attiva / Disattiva Mirino GamePlus".into(), label_en: "Toggle GamePlus Crosshair".into(), shortcut: "Ctrl + Alt + X".into(), enabled: true },
        UiHotkeyItem { id: 5, action: "toggle_hdr".into(), label_it: "Attiva / Disattiva Display HDR".into(), label_en: "Toggle Display HDR".into(), shortcut: "Ctrl + Alt + H".into(), enabled: false },
        UiHotkeyItem { id: 6, action: "cycle_input".into(), label_it: "Cambia Sorgente Input (DP/HDMI)".into(), label_en: "Cycle Input Source (DP/HDMI)".into(), shortcut: "Ctrl + Alt + I".into(), enabled: true },
        UiHotkeyItem { id: 7, action: "night_care".into(), label_it: "Filtro Luce Blu (Cura Notturna)".into(), label_en: "Blue Light Night Care".into(), shortcut: "Ctrl + Alt + N".into(), enabled: true },
    ]));
    ui.set_hotkey_items(ModelRc::from(hotkeys));
    ui.invoke_sync_current_values();

    let ui_weak = ui.as_weak();
    ui.on_close_window(move || {
        if let Some(u) = ui_weak.upgrade() {
            let _ = u.hide();
            slint::quit_event_loop().ok();
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_minimize_window(move || {
        if let Some(u) = ui_weak.upgrade() {
            u.window().set_minimized(true);
        }
    });

    let handle_vcp = |u: &AppWindow, id: i32, code: i32, val: i32| {
        if u.get_sync_monitors() && (code == 0x10 || code == 0x12 || code == 0x8A || code == 0x62) {
            let model = u.get_monitors();
            for i in 0..model.row_count() {
                if let Some(mut m) = model.row_data(i) {
                    apply_vcp_to_monitor(&mut m, code, val);
                    model.set_row_data(i, m);
                }
            }
            u.invoke_sync_current_values();
        } else {
            update_monitor(u, id, |m| apply_vcp_to_monitor(m, code, val));
        }
    };

    let ui_weak = ui.as_weak();
    ui.on_set_vcp(move |id, code, val| {
        if let Some(u) = ui_weak.upgrade() {
            handle_vcp(&u, id, code, val);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_vcp_preview(move |id, code, val| {
        if let Some(u) = ui_weak.upgrade() {
            handle_vcp(&u, id, code, val);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_apply_preset(move |id, lum, con| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| {
                m.brightness = lum;
                if con >= 0 {
                    m.contrast = con;
                }
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_monitor_brightness_presets(move |id, p1, p2, p3, p4| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| {
                m.bright_preset_1 = p1;
                m.bright_preset_2 = p2;
                m.bright_preset_3 = p3;
                m.bright_preset_4 = p4;
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_reset_rgb(move |id| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| {
                m.red_gain = 50;
                m.green_gain = 50;
                m.blue_gain = 50;
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_gamevisual_setting(move |id, key, val| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| match key.as_str() {
                "blue_light" => m.blue_light = val,
                "vivid_pixel" => m.vivid_pixel = val,
                "shadow_boost" => m.shadow_boost = val,
                "variable_od" => m.variable_od = val,
                "elmb" => m.elmb = val,
                "aspect_control" => m.aspect_control = val,
                "color_space" => m.color_space = val,
                _ => {}
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_aoc_set_low_blue(move |id, val| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.aoc_low_blue = val);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_refresh_rate(move |id, hz| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.current_hz = hz);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_dpi_scale(move |id, pct| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.dpi_scale_pct = pct);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_orientation(move |id, deg| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.orientation_deg = deg);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_set_hdr_enabled(move |id, en| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.hdr_enabled = en);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_gp_set_crosshair(move |id, style| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.crosshair_style = style);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_gp_toggle_crosshair(move |id, enabled| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.crosshair_style = if enabled { 1 } else { 0 });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_gp_set_timer(move |id, preset| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.timer_preset = preset);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_gp_set_fps(move |id, enabled| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.fps_counter = enabled);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_gp_set_alignment(move |id, enabled| {
        if let Some(u) = ui_weak.upgrade() {
            update_monitor(&u, id, |m| m.alignment_grid = enabled);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toggle_hotkeys_global(move |en| {
        if let Some(u) = ui_weak.upgrade() {
            u.set_hotkeys_enabled(en);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toggle_hotkey_item(move |id, en| {
        if let Some(u) = ui_weak.upgrade() {
            let model = u.get_hotkey_items();
            for i in 0..model.row_count() {
                if let Some(mut item) = model.row_data(i) {
                    if item.id == id {
                        item.enabled = en;
                        model.set_row_data(i, item);
                        break;
                    }
                }
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_update_hotkey_shortcut(move |id, sc| {
        if let Some(u) = ui_weak.upgrade() {
            let model = u.get_hotkey_items();
            for i in 0..model.row_count() {
                if let Some(mut item) = model.row_data(i) {
                    if item.id == id {
                        item.shortcut = sc;
                        model.set_row_data(i, item);
                        break;
                    }
                }
            }
        }
    });

    ui.run()
}
