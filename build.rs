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

fn sd_rounded_box(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = (x1 - x0) * 0.5 - r;
    let hy = (y1 - y0) * 0.5 - r;
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

fn blend_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0.0; 4];
    }
    [
        (src[0] * sa + dst[0] * da * (1.0 - sa)) / out_a,
        (src[1] * sa + dst[1] * da * (1.0 - sa)) / out_a,
        (src[2] * sa + dst[2] * da * (1.0 - sa)) / out_a,
        out_a,
    ]
}

fn sample_vector_monitor(u: f32, v: f32, outline_pad: f32) -> [f32; 4] {
    // Geometria esatta del logo vettoriale in appwindow.slint (24x24)
    let d_frame = sd_rounded_box(u, v, 1.0, 2.0, 23.0, 17.0, 3.0);
    let d_screen = sd_rounded_box(u, v, 2.8, 3.8, 21.2, 15.2, 1.4);
    let d_gloss = sd_rounded_box(u, v, 4.3, 5.1, 18.2, 12.4, 1.0);
    let d_stem = sd_rounded_box(u, v, 10.5, 16.5, 13.5, 20.8, 0.3);
    let d_base = sd_rounded_box(u, v, 5.5, 20.3, 18.5, 22.5, 1.0);

    let d_union_white = d_frame.min(d_stem).min(d_base);
    let mut px = [0.0f32; 4];

    // Sottile contorno scuro esterno (1px visivo) per contrasto su barra/sfondi chiari
    if d_union_white <= outline_pad && d_screen > 0.0 {
        px = blend_over(px, [17.0 / 255.0, 20.0 / 255.0, 26.0 / 255.0, 0.88]);
    }

    // Sagoma bianca del monitor (cornice, gambo, base)
    if d_union_white <= 0.0 {
        px = blend_over(px, [1.0, 1.0, 1.0, 1.0]);
    }

    // Schermo interno scuro (#1a202c) con riflesso tenue in alto a sinistra (#ffffff40)
    if d_screen <= 0.0 {
        px = blend_over(px, [26.0 / 255.0, 32.0 / 255.0, 44.0 / 255.0, 1.0]);
        if d_gloss <= 0.0 {
            px = blend_over(px, [1.0, 1.0, 1.0, 0.25]);
        }
    }

    px
}

fn render_vector_monitor_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let ss = 4u32;
    let inv_samples = 1.0 / ((ss * ss) as f32);
    let outline_pad = (24.0 / size as f32).clamp(0.45, 1.25);

    for y in 0..size {
        for x in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let u = ((x as f32) + (sx as f32 + 0.5) / (ss as f32)) / (size as f32) * 24.0;
                    let v = ((y as f32) + (sy as f32 + 0.5) / (ss as f32)) / (size as f32) * 24.0;
                    let s = sample_vector_monitor(u, v, outline_pad);
                    acc[0] += s[0] * s[3];
                    acc[1] += s[1] * s[3];
                    acc[2] += s[2] * s[3];
                    acc[3] += s[3];
                }
            }
            let a = (acc[3] * inv_samples).clamp(0.0, 1.0);
            let idx = ((y * size + x) * 4) as usize;
            if a > 1e-4 {
                let inv_a = inv_samples / a;
                rgba[idx] = ((acc[0] * inv_a) * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = ((acc[1] * inv_a) * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = ((acc[2] * inv_a) * 255.0).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    rgba
}

fn build_ico_bytes() -> Vec<u8> {
    let sizes: [u32; 6] = [16, 24, 32, 48, 64, 128];
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());

    for &size in &sizes {
        let rgba = render_vector_monitor_rgba(size);
        let xor_size = size * size * 4;
        let and_row_bytes = size.div_ceil(32) * 4;
        let and_size = and_row_bytes * size;
        let bmp_size = 40 + xor_size + and_size;

        let mut bmp = Vec::with_capacity(bmp_size as usize);
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(size as i32).to_le_bytes());
        bmp.extend_from_slice(&((size * 2) as i32).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&(xor_size + and_size).to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0i32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());

        for y in (0..size).rev() {
            for x in 0..size {
                let idx = ((y * size + x) * 4) as usize;
                bmp.push(rgba[idx + 2]);
                bmp.push(rgba[idx + 1]);
                bmp.push(rgba[idx]);
                bmp.push(rgba[idx + 3]);
            }
        }

        bmp.extend(std::iter::repeat_n(0u8, and_size as usize));
        entries.push((size, bmp));
    }

    let count = entries.len() as u16;
    let mut offset = 6u32 + (entries.len() as u32) * 16;
    let total_bytes: usize = offset as usize + entries.iter().map(|(_, b)| b.len()).sum::<usize>();
    let mut ico = Vec::with_capacity(total_bytes);

    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&count.to_le_bytes());

    for (size, bmp) in &entries {
        ico.push(if *size >= 256 { 0 } else { *size as u8 });
        ico.push(if *size >= 256 { 0 } else { *size as u8 });
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(bmp.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += bmp.len() as u32;
    }

    for (_, bmp) in entries {
        ico.extend_from_slice(&bmp);
    }
    ico
}

enum RcCompiler {
    MsvcRc(PathBuf),
    Windres(&'static str),
}

fn find_msvc_rc() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_roots = [
        env::var("ProgramFiles(x86)")
            .ok()
            .map(|p| PathBuf::from(p).join("Windows Kits").join("10").join("bin")),
        env::var("ProgramFiles")
            .ok()
            .map(|p| PathBuf::from(p).join("Windows Kits").join("10").join("bin")),
    ];
    for root in kits_roots.into_iter().flatten() {
        if let Ok(entries) = fs::read_dir(&root) {
            let mut versions: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            for ver_dir in versions {
                let candidate = ver_dir.join("x64").join("rc.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        let direct = root.join("x64").join("rc.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

fn find_rc_compiler() -> Option<RcCompiler> {
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        if let Some(rc) = find_msvc_rc() {
            return Some(RcCompiler::MsvcRc(rc));
        }
    }
    if let Some(tool) = ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"]
        .into_iter()
        .find(|&tool| Command::new(tool).arg("--version").output().is_ok())
    {
        return Some(RcCompiler::Windres(tool));
    }
    find_msvc_rc().map(RcCompiler::MsvcRc)
}

fn build_manifest(assembly_name: &str, version_quad: &str, description: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="{version_quad}" processorArchitecture="*" name="{assembly_name}" type="win32"/>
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

fn compile_rc_for_bin(compiler: &RcCompiler, out_dir: &Path, rc_name: &str, obj_name: &str, bin_name: &str) {
    match compiler {
        RcCompiler::MsvcRc(rc_path) => {
            let res_name = Path::new(obj_name)
                .with_extension("res")
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("{}.res", bin_name));
            let res_path = out_dir.join(&res_name);
            let status = Command::new(rc_path)
                .current_dir(out_dir)
                .args(["/nologo", "/fo", &res_name, rc_name])
                .status();
            match status {
                Ok(s) if s.success() => {
                    println!("cargo:rustc-link-arg-bin={}={}", bin_name, res_path.display());
                }
                Ok(s) => {
                    println!("cargo:warning=rc.exe terminato con codice {:?} per {}", s.code(), bin_name);
                }
                Err(e) => {
                    println!("cargo:warning=impossibile eseguire rc.exe per {}: {}", bin_name, e);
                }
            }
        }
        RcCompiler::Windres(windres) => {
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
    }
}

fn embed_windows_resources() {
    let Some(compiler) = find_rc_compiler() else {
        println!("cargo:warning=né rc.exe né windres trovati: metadati PE Windows non incorporati");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR mancante"));
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.0.0".to_string());
    let (maj, min, patch, build) = parse_version_quad(&pkg_ver);
    let ver_csv = format!("{},{},{},{}", maj, min, patch, build);
    let ver_quad = format!("{}.{}.{}.{}", maj, min, patch, build);

    let ico_bytes = build_ico_bytes();
    let ico_path = out_dir.join("monitor_manager.ico");
    fs::write(&ico_path, &ico_bytes).expect("Scrittura monitor_manager.ico fallita");

    // Esporta l'icona vettoriale anche in target/MonitorManager.ico per Inno Setup (setup.iss)
    if let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") {
        let shared_ico = PathBuf::from(manifest_dir).join("target").join("MonitorManager.ico");
        if let Some(parent) = shared_ico.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let needs_write = fs::read(&shared_ico).map(|cur| cur != ico_bytes).unwrap_or(true);
        if needs_write {
            let _ = fs::write(&shared_ico, &ico_bytes);
        }
    }

    // Risorse per monitor-manager.exe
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
        &compiler,
        &out_dir,
        "monitor_manager.rc",
        "monitor_manager_res.o",
        "monitor-manager",
    );
}
