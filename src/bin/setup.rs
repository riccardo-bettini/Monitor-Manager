#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

use slint::{ComponentHandle, SharedString};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

const APP_VERSION: &str = "2.00";
const APP_NAME: &str = "Monitor Manager";
const PAYLOAD_EXE: &[u8] = include_bytes!("../../target/release/monitor-manager.exe");
const ICON_ICO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/monitor_manager.ico"));

fn apply_windows_rounded_corners() {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    let my_pid = std::process::id();

    unsafe extern "system" fn find_hwnd_cb(hwnd: HWND, lparam: isize) -> i32 {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let my_pid = *(lparam as *const u32);
        if pid == my_pid && IsWindowVisible(hwnd) != 0 {
            let target_ptr = (lparam as *mut usize).add(1) as *mut HWND;
            *target_ptr = hwnd;
            return 0;
        }
        1
    }

    let mut state: [usize; 2] = [my_pid as usize, 0];
    unsafe {
        EnumWindows(Some(find_hwnd_cb), state.as_mut_ptr() as isize);
        let found_hwnd = state[1] as HWND;
        if !found_hwnd.is_null() {
            let preference: u32 = 2; // DWMWCP_ROUND
            let _ = DwmSetWindowAttribute(
                found_hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &preference as *const _ as *const _,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

#[derive(Debug, Clone)]
struct InstallOptions {
    desktop_shortcut: bool,
    start_menu_shortcut: bool,
    autostart: bool,
}

fn get_install_dir() -> PathBuf {
    let base = env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("C:\\Program Files"));
    base.join("Programs").join("Monitor Manager")
}

fn create_windows_shortcut(lnk_path: &Path, target_exe: &Path, icon_path: &Path, work_dir: &Path) {
    let ps_script = format!(
        "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{}'); $s.TargetPath = '{}'; $s.IconLocation = '{},0'; $s.WorkingDirectory = '{}'; $s.Description = 'Monitor Manager - Controllo Universale Monitor DDC/CI'; $s.Save()",
        lnk_path.display().to_string().replace('\'', "''"),
        target_exe.display().to_string().replace('\'', "''"),
        icon_path.display().to_string().replace('\'', "''"),
        work_dir.display().to_string().replace('\'', "''"),
    );

    use std::os::windows::process::CommandExt;
    let _ = Command::new("powershell")
        .creation_flags(0x0800_0000)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &ps_script,
        ])
        .status();
}

fn register_uninstaller_and_autostart(
    install_dir: &Path,
    exe_path: &Path,
    icon_path: &Path,
    autostart: bool,
) {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_SZ,
    };

    unsafe {
        let subkey: Vec<u16> =
            "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\MonitorManager\0"
                .encode_utf16()
                .collect();
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegCreateKeyW(HKEY_CURRENT_USER, subkey.as_ptr(), &mut hkey) == 0 && !hkey.is_null() {
            let set_sz = |name: &str, val: &str| {
                let n: Vec<u16> = format!("{}\0", name).encode_utf16().collect();
                let v: Vec<u16> = format!("{}\0", val).encode_utf16().collect();
                let _ = RegSetValueExW(
                    hkey,
                    n.as_ptr(),
                    0,
                    REG_SZ,
                    v.as_ptr() as *const u8,
                    (v.len() * 2) as u32,
                );
            };
            let set_dword = |name: &str, val: u32| {
                let n: Vec<u16> = format!("{}\0", name).encode_utf16().collect();
                let _ = RegSetValueExW(
                    hkey,
                    n.as_ptr(),
                    0,
                    REG_DWORD,
                    &val as *const u32 as *const u8,
                    4,
                );
            };

            set_sz("DisplayName", APP_NAME);
            set_sz("DisplayVersion", APP_VERSION);
            set_sz("Publisher", "Riccardo Bettini");
            set_sz("DisplayIcon", &icon_path.display().to_string());
            set_sz("InstallLocation", &install_dir.display().to_string());
            set_sz(
                "UninstallString",
                &format!("\"{}\" --uninstall", exe_path.display()),
            );
            set_dword("NoModify", 1);
            set_dword("NoRepair", 1);
            set_dword("EstimatedSize", (PAYLOAD_EXE.len() / 1024) as u32);

            let _ = RegCloseKey(hkey);
        }

        let run_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
            .encode_utf16()
            .collect();
        let mut hrun: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, run_key.as_ptr(), 0, KEY_SET_VALUE, &mut hrun) == 0
            && !hrun.is_null()
        {
            let val_name: Vec<u16> = "MonitorManager\0".encode_utf16().collect();
            if autostart {
                let cmd: Vec<u16> = format!("\"{}\" --minimized\0", exe_path.display())
                    .encode_utf16()
                    .collect();
                let _ = RegSetValueExW(
                    hrun,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    cmd.as_ptr() as *const u8,
                    (cmd.len() * 2) as u32,
                );
            } else {
                let _ = RegDeleteValueW(hrun, val_name.as_ptr());
            }
            let _ = RegCloseKey(hrun);
        }
    }
}

fn perform_installation<F>(options: &InstallOptions, mut on_progress: F) -> Result<PathBuf, String>
where
    F: FnMut(f32, &str),
{
    on_progress(0.15, "Chiusura eventuali istanze attive...");
    // Termina altre istanze in esecuzione dell'app, escludendo rigorosamente il processo dell'installer corrente
    let my_pid = std::process::id();
    let filter = format!("PID ne {}", my_pid);
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .creation_flags(0x0800_0000)
            .args(["/F", "/FI", &filter, "/IM", "monitor-manager.exe"])
            .output();
    }

    // Breve pausa per assicurarsi che i file handle siano stati rilasciati da Windows
    thread::sleep(std::time::Duration::from_millis(300));

    on_progress(0.35, "Creazione cartella di installazione...");
    let install_dir = get_install_dir();
    fs::create_dir_all(&install_dir)
        .map_err(|e| format!("Impossibile creare la cartella di installazione: {}", e))?;

    // Rimuove eventuali residui WebView2 di versioni precedenti (v1.00 / v1.01)
    let _ = fs::remove_file(install_dir.join("WebView2Loader.dll"));
    let _ = fs::remove_dir_all(install_dir.join("monitor-manager.exe.WebView2"));

    let exe_path = install_dir.join("monitor-manager.exe");
    let icon_path = install_dir.join("MonitorManager.ico");

    on_progress(0.60, "Estrazione eseguibile Monitor Manager...");
    fs::write(&exe_path, PAYLOAD_EXE)
        .map_err(|e| format!("Impossibile scrivere monitor-manager.exe: {}", e))?;

    let _ = fs::write(&icon_path, ICON_ICO);

    on_progress(0.80, "Creazione collegamenti di sistema...");
    if options.start_menu_shortcut {
        if let Ok(appdata) = env::var("APPDATA") {
            let start_dir = PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
            let _ = fs::create_dir_all(&start_dir);
            let start_lnk = start_dir.join("Monitor Manager.lnk");
            create_windows_shortcut(&start_lnk, &exe_path, &icon_path, &install_dir);
        }
    }

    if options.desktop_shortcut {
        if let Ok(userprofile) = env::var("USERPROFILE") {
            let desktop_lnk = PathBuf::from(userprofile)
                .join("Desktop")
                .join("Monitor Manager.lnk");
            create_windows_shortcut(&desktop_lnk, &exe_path, &icon_path, &install_dir);
        }
    }

    on_progress(0.95, "Registrazione impostazioni Windows...");
    register_uninstaller_and_autostart(&install_dir, &exe_path, &icon_path, options.autostart);
    sync_settings_autostart(options.autostart);
    on_progress(1.0, "Installazione completata!");
    Ok(exe_path)
}

fn has_existing_autostart() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };
    let run_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "MonitorManager\0".encode_utf16().collect();
    unsafe {
        let mut hrun: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, run_key.as_ptr(), 0, KEY_READ, &mut hrun) == 0
            && !hrun.is_null()
        {
            let mut kind: u32 = 0;
            let mut size: u32 = 0;
            let exists = RegQueryValueExW(
                hrun,
                val_name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            ) == 0;
            let _ = RegCloseKey(hrun);
            return exists;
        }
    }
    false
}

fn sync_settings_autostart(autostart: bool) {
    let Ok(appdata) = env::var("APPDATA") else {
        return;
    };
    let dir = PathBuf::from(appdata).join("MonitorManager");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("settings.json");
    if let Ok(content) = fs::read_to_string(&path) {
        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "start_with_windows".to_string(),
                    serde_json::Value::Bool(autostart),
                );
                if let Ok(json) = serde_json::to_string_pretty(&val) {
                    let _ = fs::write(&path, json);
                }
            }
        }
    }
}

fn main() {
    if env::var("SLINT_BACKEND").is_err() {
        env::set_var("SLINT_BACKEND", "winit-software");
    }

    if env::args().any(|a| a == "--silent") {
        let opts = InstallOptions {
            desktop_shortcut: true,
            start_menu_shortcut: true,
            autostart: has_existing_autostart(),
        };
        let _ = perform_installation(&opts, |_, _| {});
        return;
    }

    let ui = SetupWindow::new().expect("Errore avvio finestra Setup Slint");
    ui.set_app_version(SharedString::from(APP_VERSION));
    ui.set_install_path(SharedString::from(
        get_install_dir().display().to_string().as_str(),
    ));

    let uw = ui.as_weak();
    ui.on_start_install(move || {
        if let Some(u) = uw.upgrade() {
            u.set_installing(true);
            u.set_install_progress(0.05);
            u.set_status_text(SharedString::from(
                format!("Installazione di Monitor Manager v{} in corso...", APP_VERSION).as_str(),
            ));
            let opts = InstallOptions {
                desktop_shortcut: u.get_opt_desktop(),
                start_menu_shortcut: u.get_opt_start_menu(),
                autostart: u.get_opt_autostart(),
            };
            let uw_thread = uw.clone();
            thread::spawn(move || {
                let uw_prog = uw_thread.clone();
                let res = perform_installation(&opts, |pct, msg| {
                    let uw_ui = uw_prog.clone();
                    let m = msg.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = uw_ui.upgrade() {
                            u.set_install_progress(pct);
                            u.set_status_text(SharedString::from(m.as_str()));
                        }
                    });
                });
                match res {
                    Ok(_) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = uw_thread.upgrade() {
                                u.set_install_progress(1.0);
                                u.set_installing(false);
                                u.set_installed(true);
                                u.set_status_text(SharedString::from(
                                    format!(
                                        "✓ Monitor Manager v{} installato con successo!",
                                        APP_VERSION
                                    )
                                    .as_str(),
                                ));
                            }
                        });
                    }
                    Err(err) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = uw_thread.upgrade() {
                                u.set_installing(false);
                                u.set_status_text(SharedString::from(err.as_str()));
                            }
                        });
                    }
                }
            });
        }
    });

    let uw_fin = ui.as_weak();
    ui.on_finish_setup(move || {
        if let Some(u) = uw_fin.upgrade() {
            if u.get_opt_launch() {
                let exe_path = get_install_dir().join("monitor-manager.exe");
                let _ = Command::new(exe_path).spawn();
            }
        }
        let _ = slint::quit_event_loop();
    });

    let _ = ui.show();
    apply_windows_rounded_corners();
    thread::spawn(|| {
        thread::sleep(std::time::Duration::from_millis(80));
        apply_windows_rounded_corners();
    });

    let _ = slint::run_event_loop_until_quit();
}
