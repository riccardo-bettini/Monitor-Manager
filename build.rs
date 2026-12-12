use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=ui");

    slint_build::compile("ui/appwindow.slint").expect("Errore compilazione ui/appwindow.slint");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }
}

fn parse_version_quad(pkg_ver: &str) -> (u16, u16, u16, u16) {
    let mut parts = pkg_ver.split('.').filter_map(|p| p.parse::<u16>().ok());
    (
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn build_ico_bytes() -> Vec<u8> {
    let w = 32u32;
    let h = 32u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];

    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let dx = (x as f32 - 15.5).abs();
            let dy = (y as f32 - 15.5).abs();
            if dx <= 14.5
                && dy <= 14.5
                && (dx < 11.5
                    || dy < 11.5
                    || ((dx - 11.5).powi(2) + (dy - 11.5).powi(2)).sqrt() <= 3.2)
            {
                let t = (x + y) as f32 / 64.0;
                // Sfondo Dark Matte Titanium con monitor Coral Neon
                rgba[idx] = (36.0 * (1.0 - t) + 24.0 * t) as u8;
                rgba[idx + 1] = (41.0 * (1.0 - t) + 27.0 * t) as u8;
                rgba[idx + 2] = (52.0 * (1.0 - t) + 35.0 * t) as u8;
                rgba[idx + 3] = 255;

                let in_screen_border = (x >= 6 && x <= 25 && (y == 7 || y == 19))
                    || (y >= 7 && y <= 19 && (x == 6 || x == 25));
                let in_stand_neck = (x == 15 || x == 16) && (y >= 20 && y <= 23);
                let in_stand_base = y == 24 && (x >= 11 && x <= 20);

                if in_screen_border || in_stand_neck || in_stand_base {
                    rgba[idx] = 240;
                    rgba[idx + 1] = 90;
                    rgba[idx + 2] = 70;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }

    let xor_size = w * h * 4;
    let and_row_bytes = ((w + 31) / 32) * 4;
    let and_size = and_row_bytes * h;
    let bmp_size = 40 + xor_size + and_size;

    let mut ico = Vec::with_capacity((6 + 16 + bmp_size) as usize);
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());

    ico.push(w as u8);
    ico.push(h as u8);
    ico.push(0);
    ico.push(0);
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&bmp_size.to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());

    ico.extend_from_slice(&40u32.to_le_bytes());
    ico.extend_from_slice(&(w as i32).to_le_bytes());
    ico.extend_from_slice(&((h * 2) as i32).to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes());
    ico.extend_from_slice(&(xor_size + and_size).to_le_bytes());
    ico.extend_from_slice(&0i32.to_le_bytes());
    ico.extend_from_slice(&0i32.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes());

    for y in (0..h).rev() {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            ico.push(rgba[idx + 2]);
            ico.push(rgba[idx + 1]);
            ico.push(rgba[idx]);
            ico.push(rgba[idx + 3]);
        }
    }

    ico.extend(std::iter::repeat(0u8).take(and_size as usize));
    ico
}

fn find_windres() -> Option<&'static str> {
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        if Command::new(tool).arg("--version").output().is_ok() {
            return Some(tool);
        }
    }
    None
}

fn build_manifest(assembly_name: &str, version_quad: &str, description: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="{version_quad}" processorArchitecture="amd64" name="{assembly_name}" type="win32"/>
  <description>{description}</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#
    )
}

fn build_rc(
    manifest_file: &str,
    ver_csv: &str,
    ver_str: &str,
    description: &str,
    internal_name: &str,
    original_filename: &str,
) -> String {
    format!(
        r#"1 ICON "monitor_manager.ico"
1 24 "{manifest_file}"

1 VERSIONINFO
FILEVERSION {ver_csv}
PRODUCTVERSION {ver_csv}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Riccardo Bettini\0"
      VALUE "FileDescription", "{description}\0"
      VALUE "FileVersion", "{ver_str}\0"
      VALUE "InternalName", "{internal_name}\0"
      VALUE "LegalCopyright", "Copyright (C) 2026 Riccardo Bettini\0"
      VALUE "OriginalFilename", "{original_filename}\0"
      VALUE "ProductName", "Monitor Manager\0"
      VALUE "ProductVersion", "{ver_str}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    )
}

fn compile_rc_for_bin(windres: &str, out_dir: &Path, rc_name: &str, obj_name: &str, bin_name: &str) {
    let status = Command::new(windres)
        .current_dir(out_dir)
        .args([
            "--input-format=rc",
            "--output-format=coff",
            rc_name,
            "-o",
            obj_name,
        ])
        .status();

    match status {
        Ok(s) if s.success() => {
            let obj_path = out_dir.join(obj_name);
            println!("cargo:rustc-link-arg-bin={}={}", bin_name, obj_path.display());
        }
        Ok(s) => {
            println!(
                "cargo:warning=windres terminato con codice {:?} per {}",
                s.code(),
                bin_name
            );
        }
        Err(e) => {
            println!("cargo:warning=impossibile eseguire windres per {}: {}", bin_name, e);
        }
    }
}

fn embed_windows_resources() {
    let Some(windres) = find_windres() else {
        println!("cargo:warning=windres non trovato nel PATH: metadati PE Windows non incorporati");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR mancante"));
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.0.0".to_string());
    let (maj, min, patch, build) = parse_version_quad(&pkg_ver);
    let ver_csv = format!("{},{},{},{}", maj, min, patch, build);
    let ver_quad = format!("{}.{}.{}.{}", maj, min, patch, build);

    let ico_path = out_dir.join("monitor_manager.ico");
    fs::write(&ico_path, build_ico_bytes()).expect("Scrittura monitor_manager.ico fallita");

    // 1. Risorse per monitor-manager.exe
    let app_manifest = build_manifest(
        "RiccardoBettini.MonitorManager",
        &ver_quad,
        "Monitor Manager - Native Windows DDC/CI Display Controller",
    );
    fs::write(out_dir.join("monitor_manager.manifest"), app_manifest)
        .expect("Scrittura monitor_manager.manifest fallita");

    let app_rc = build_rc(
        "monitor_manager.manifest",
        &ver_csv,
        &ver_quad,
        "Monitor Manager - Native Windows DDC/CI Display Controller",
        "monitor-manager",
        "monitor-manager.exe",
    );
    fs::write(out_dir.join("monitor_manager.rc"), app_rc)
        .expect("Scrittura monitor_manager.rc fallita");
    compile_rc_for_bin(
        windres,
        &out_dir,
        "monitor_manager.rc",
        "monitor_manager_res.o",
        "monitor-manager",
    );

    // 2. Risorse per Monitor-Manager-Setup.exe
    let setup_manifest = build_manifest(
        "RiccardoBettini.MonitorManagerSetup",
        &ver_quad,
        "Monitor Manager Setup Installer",
    );
    fs::write(out_dir.join("monitor_manager_setup.manifest"), setup_manifest)
        .expect("Scrittura monitor_manager_setup.manifest fallita");

    let setup_rc = build_rc(
        "monitor_manager_setup.manifest",
        &ver_csv,
        &ver_quad,
        "Monitor Manager Setup Installer",
        "Monitor-Manager-Setup",
        "Monitor-Manager-Setup.exe",
    );
    fs::write(out_dir.join("monitor_manager_setup.rc"), setup_rc)
        .expect("Scrittura monitor_manager_setup.rc fallita");
    compile_rc_for_bin(
        windres,
        &out_dir,
        "monitor_manager_setup.rc",
        "monitor_manager_setup_res.o",
        "Monitor-Manager-Setup",
    );
}
