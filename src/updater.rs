use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "riccardo-bettini/Monitor-Manager";
const MAX_UPDATE_BYTES: u64 = 100 * 1024 * 1024; // 100 MB hard safety ceiling
const MAX_REDIRECTS: usize = 5;
static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePhase {
    Downloading,
    Installing,
}

#[derive(Debug, Clone)]
pub struct UpdateProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub fraction: f32,
    pub speed_bps: f64,
    pub phase: UpdatePhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_notes: String,
    pub html_url: String,
    pub download_url: Option<String>,
    pub download_size: u64,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    pub status_message: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    body: Option<String>,
    html_url: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Rimuove eventuali file `.old.exe` lasciati da un aggiornamento precedente
pub fn cleanup_old_executable() {
    if let Ok(exe) = env::current_exe() {
        let old_exe = exe.with_extension("old.exe");
        if old_exe.exists() {
            let _ = fs::remove_file(old_exe);
        }
    }
}

/// Valida che l'URL pagina release appartenga rigorosamente al repository GitHub ufficiale.
pub fn is_allowed_release_page_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || trimmed.contains('@')
    {
        return false;
    }
    let prefix = format!("https://github.com/{}/", GITHUB_REPO.to_ascii_lowercase());
    trimmed.to_ascii_lowercase().starts_with(&prefix)
}

/// Valida che l'URL di download/redirect sia HTTPS verso host GitHub ufficiali.
pub fn is_allowed_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return false;
    };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    match host.as_str() {
        "github.com" => {
            let repo_prefix = format!("/{}/", GITHUB_REPO.to_ascii_lowercase());
            path_and_query.to_ascii_lowercase().starts_with(&repo_prefix)
        }
        "objects.githubusercontent.com"
        | "release-assets.githubusercontent.com"
        | "github-releases.githubusercontent.com" => true,
        _ => false,
    }
}

/// Estrae il nome file dell'asset dall'URL (prima di `?` e `#`).
fn url_asset_filename(url: &str) -> &str {
    let without_frag = url.split('#').next().unwrap_or(url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    without_query.rsplit('/').next().unwrap_or("")
}

/// Sanitizza una stringa versione per l'uso sicuro nei nomi file (solo cifre e punti).
pub fn sanitize_version_for_filename(ver: &str) -> String {
    let cleaned: String = ver
        .trim()
        .trim_start_matches(['v', 'V'])
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() || trimmed.contains("..") {
        APP_VERSION.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Verifica se una tag indica una pre-release (es. `v2.2.0-beta.1`).
pub fn is_prerelease_tag(ver: &str) -> bool {
    ver.trim().contains('-')
}

/// Converte una stringa di versione come "v1.19", "v2.02", "2.1.0" in `(major, minor, patch)`.
/// Gestisce correttamente il formato legacy a 2 segmenti con zero iniziale (es. `"v2.02"` -> `(2, 0, 2)`),
/// così che `v2.02` non risulti mai più recente di `v2.1.0`.
pub fn parse_version_tuple(ver: &str) -> (u32, u32, u32) {
    let clean = ver.trim().trim_start_matches(['v', 'V']);
    let core = clean
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .trim();
    if core.is_empty() {
        return (0, 0, 0);
    }
    let raw_parts: Vec<&str> = core.split('.').map(|p| p.trim()).collect();
    let maj = raw_parts
        .first()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    if raw_parts.len() == 2 {
        let second = raw_parts[1];
        let val = second.parse::<u32>().unwrap_or(0);
        // Legacy 2-segment zero-padded format (e.g. "2.02" = 2.0.2, not 2.2.0)
        if second.len() >= 2 && second.starts_with('0') {
            return (maj, 0, val);
        }
        return (maj, val, 0);
    }
    let min = raw_parts
        .get(1)
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    let patch = raw_parts
        .get(2)
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(0);
    (maj, min, patch)
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(15))
        .redirects(0)
        .build()
}

/// Esegue GET HTTPS validando manualmente ogni redirect (max 5 hop) contro l'allowlist GitHub.
fn get_validated_download(url: &str, user_agent: &str) -> Result<ureq::Response, String> {
    let agent = http_agent();
    let mut current_url = url.trim().to_string();

    for _hop in 0..=MAX_REDIRECTS {
        if !is_allowed_download_url(&current_url) {
            return Err("URL aggiornamento non autorizzato o non HTTPS.".to_string());
        }
        let resp = agent
            .get(&current_url)
            .set("User-Agent", user_agent)
            .call()
            .map_err(|e| format!("Errore download aggiornamento: {}", e))?;

        let status = resp.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(loc) = resp.header("Location") else {
                return Err("Redirect aggiornamento senza intestazione Location.".to_string());
            };
            current_url = loc.trim().to_string();
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(format!("Risposta HTTP inattesa durante il download: {}", status));
        }
        return Ok(resp);
    }

    Err("Troppi redirect durante il download dell'aggiornamento.".to_string())
}

/// Verifica se la cartella dell'eseguibile corrente è scrivibile (false es. in `C:\Program Files`).
fn is_current_exe_dir_writable() -> bool {
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let probe = dir.join(format!(
        ".mm_write_probe_{}_{}.tmp",
        std::process::id(),
        STAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Restituisce una cartella privata per l'utente in cui salvare gli installer scaricati.
fn private_updates_dir() -> Result<PathBuf, String> {
    let base = env::var("LOCALAPPDATA")
        .or_else(|_| env::var("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::temp_dir());
    let dir = base.join("MonitorManager").join("updates");
    fs::create_dir_all(&dir).map_err(|e| format!("Impossibile creare cartella aggiornamenti: {}", e))?;
    Ok(dir)
}

/// Minimal pure-Rust SHA-256 (FIPS 180-4) — zero external crate overhead.
struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256Hasher {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&self.total_bits.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{:08x}", word);
        }
        out
    }
}

/// Estrae l'hash SHA-256 atteso per `asset_name` da un file `SHA256SUMS` (se presente nella release).
fn fetch_expected_sha256(assets: &[GitHubAsset], asset_name: &str, ua: &str) -> Option<String> {
    let sum_asset = assets.iter().find(|a| {
        let n = a.name.to_ascii_lowercase();
        n == "sha256sums" || n == "sha256sums.txt" || n == format!("{}.sha256", asset_name.to_ascii_lowercase())
    })?;
    if sum_asset.size > 256 * 1024 {
        return None;
    }
    let resp = get_validated_download(&sum_asset.browser_download_url, ua).ok()?;
    let mut reader = resp.into_reader().take(256 * 1024);
    let mut text = String::new();
    reader.read_to_string(&mut text).ok()?;
    parse_sha256_for_asset(&text, asset_name)
}

fn parse_sha256_for_asset(text: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.to_ascii_lowercase();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        match parts.next() {
            Some(file_part) => {
                let clean_file = file_part.trim_start_matches('*').rsplit(['/', '\\']).next().unwrap_or("");
                if clean_file.to_ascii_lowercase() == target {
                    return Some(hash);
                }
            }
            None => {
                // Single-hash `.sha256` file without filename
                return Some(hash);
            }
        }
    }
    None
}

pub fn check_for_updates() -> UpdateCheckResult {
    let api_url = format!(
        "https://api.github.com/repos/{}/releases/latest",
        GITHUB_REPO
    );
    let ua = format!("Monitor-Manager-Updater/{}", APP_VERSION);

    let response = http_agent()
        .get(&api_url)
        .set("User-Agent", &ua)
        .set("Accept", "application/vnd.github+json")
        .call();

    let fallback_releases_url = format!("https://github.com/{}/releases", GITHUB_REPO);

    match response {
        Ok(resp) => {
            if let Ok(release) = resp.into_json::<GitHubRelease>() {
                let latest_clean = release
                    .tag_name
                    .trim()
                    .trim_start_matches(['v', 'V'])
                    .to_string();
                let current_ver = parse_version_tuple(APP_VERSION);
                let latest_ver = parse_version_tuple(&latest_clean);
                let is_stable = !release.prerelease && !release.draft && !is_prerelease_tag(&latest_clean);
                let update_available = is_stable && latest_ver > current_ver;

                let prefer_setup = !is_current_exe_dir_writable();
                let exe_asset = if prefer_setup {
                    release
                        .assets
                        .iter()
                        .find(|a| {
                            let n = a.name.to_ascii_lowercase();
                            n.ends_with(".exe") && n.contains("setup")
                        })
                        .or_else(|| {
                            release
                                .assets
                                .iter()
                                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
                        })
                } else {
                    release
                        .assets
                        .iter()
                        .find(|a| {
                            let n = a.name.to_ascii_lowercase();
                            n == "monitor-manager.exe"
                                || (n.ends_with(".exe") && !n.contains("setup"))
                        })
                        .or_else(|| {
                            release
                                .assets
                                .iter()
                                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
                        })
                };

                let (download_url, download_size, expected_sha256) = match exe_asset {
                    Some(a) if is_allowed_download_url(&a.browser_download_url) => {
                        let sha = if update_available {
                            fetch_expected_sha256(&release.assets, &a.name, &ua)
                        } else {
                            None
                        };
                        (Some(a.browser_download_url.clone()), a.size, sha)
                    }
                    _ => (None, 0, None),
                };

                let safe_html_url = if is_allowed_release_page_url(&release.html_url) {
                    release.html_url
                } else {
                    fallback_releases_url
                };

                let status_message = if update_available {
                    format!("Nuova versione v{} disponibile su GitHub!", latest_clean)
                } else {
                    format!("Monitor Manager è aggiornato (v{})", APP_VERSION)
                };

                UpdateCheckResult {
                    current_version: APP_VERSION.to_string(),
                    latest_version: latest_clean,
                    update_available,
                    release_notes: release.body.unwrap_or_default(),
                    html_url: safe_html_url,
                    download_url,
                    download_size,
                    expected_sha256,
                    status_message,
                }
            } else {
                UpdateCheckResult {
                    current_version: APP_VERSION.to_string(),
                    latest_version: APP_VERSION.to_string(),
                    update_available: false,
                    release_notes: String::new(),
                    html_url: fallback_releases_url,
                    download_url: None,
                    download_size: 0,
                    expected_sha256: None,
                    status_message: "Risposta GitHub non valida.".to_string(),
                }
            }
        }
        Err(ureq::Error::Status(404, _)) => UpdateCheckResult {
            current_version: APP_VERSION.to_string(),
            latest_version: APP_VERSION.to_string(),
            update_available: false,
            release_notes: String::new(),
            html_url: fallback_releases_url,
            download_url: None,
            download_size: 0,
            expected_sha256: None,
            status_message: format!("Sei all'ultima versione disponibile (v{})", APP_VERSION),
        },
        Err(e) => UpdateCheckResult {
            current_version: APP_VERSION.to_string(),
            latest_version: APP_VERSION.to_string(),
            update_available: false,
            release_notes: String::new(),
            html_url: fallback_releases_url,
            download_url: None,
            download_size: 0,
            expected_sha256: None,
            status_message: format!("Impossibile verificare aggiornamenti: {}", e),
        },
    }
}

/// Formatta percentuale, MB scaricati e velocità per la UI della barra di progressione
pub fn format_progress_detail(downloaded: u64, total: u64, speed_bps: f64) -> String {
    let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
    let speed_str = if speed_bps > 1024.0 {
        format!(" · {:.1} MB/s", speed_bps / (1024.0 * 1024.0))
    } else {
        String::new()
    };
    if total > 0 {
        let tot_mb = total as f64 / (1024.0 * 1024.0);
        let pct = ((downloaded as f64 / total as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u32;
        format!("{}% · {:.1} / {:.1} MB{}", pct, dl_mb, tot_mb, speed_str)
    } else {
        format!("{:.1} MB{}", dl_mb, speed_str)
    }
}

/// Rimuove il file temporaneo di staging se non committato.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
    fn disarm(&mut self) -> Option<PathBuf> {
        self.path.take()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn create_unique_staging_file(dir: &Path, stem: &str) -> Result<(PathBuf, fs::File), String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    for attempt in 0..8u32 {
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{}.{}.{}.{}.exe", stem, pid, ts, seq + attempt as u64));
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Errore creazione file temporaneo aggiornamento: {}", e)),
        }
    }
    Err("Impossibile creare un file temporaneo univoco per l'aggiornamento.".to_string())
}

/// Scarica l'aggiornamento in streaming su disco validando URL, dimensione, header PE `MZ`
/// ed eventuale SHA-256, quindi restituisce il percorso dell'eseguibile da avviare al riavvio.
pub fn perform_self_update_with_progress<F>(
    download_url: &str,
    target_version: &str,
    fallback_total_bytes: u64,
    expected_sha256: Option<&str>,
    cancel_flag: &AtomicBool,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(UpdateProgress),
{
    if cancel_flag.load(Ordering::SeqCst) {
        return Err("Aggiornamento annullato.".to_string());
    }

    if !is_allowed_download_url(download_url) {
        return Err("URL aggiornamento rifiutato: dominio non ufficiale o non HTTPS.".to_string());
    }

    let current_exe = env::current_exe().map_err(|e| format!("Percorso exe non trovato: {}", e))?;
    let asset_filename = url_asset_filename(download_url).to_ascii_lowercase();
    let is_setup = asset_filename.contains("setup");

    let ua = format!("Monitor-Manager-Updater/{}", APP_VERSION);
    let resp = get_validated_download(download_url, &ua)?;

    let header_len = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if header_len > MAX_UPDATE_BYTES {
        return Err("File di aggiornamento troppo grande (>100 MB): download bloccato.".to_string());
    }
    let total_bytes = if header_len > 0 {
        header_len
    } else {
        fallback_total_bytes.min(MAX_UPDATE_BYTES)
    };

    let (stage_path, stage_file) = if is_setup {
        let updates_dir = private_updates_dir()?;
        let ver_clean = sanitize_version_for_filename(target_version);
        create_unique_staging_file(&updates_dir, &format!("Monitor-Manager-Setup-v{}", ver_clean))?
    } else {
        let exe_dir = current_exe
            .parent()
            .ok_or_else(|| "Cartella eseguibile non valida.".to_string())?;
        create_unique_staging_file(exe_dir, "monitor-manager.new")?
    };

    let mut stage_guard = TempFileGuard::new(stage_path.clone());
    let mut writer = BufWriter::with_capacity(64 * 1024, stage_file);
    let mut hasher = Sha256Hasher::new();
    let mut reader = resp.into_reader();
    let mut chunk = [0u8; 32768];
    let mut downloaded: u64 = 0;
    let mut last_reported_bytes: u64 = 0;
    let mut magic = [0u8; 2];
    let mut magic_len: usize = 0;
    let start_time = Instant::now();

    on_progress(UpdateProgress {
        downloaded_bytes: 0,
        total_bytes,
        fraction: 0.0,
        speed_bps: 0.0,
        phase: UpdatePhase::Downloading,
    });

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err("Aggiornamento annullato.".to_string());
        }
        let read_n = reader
            .read(&mut chunk)
            .map_err(|e| format!("Errore lettura stream download: {}", e))?;
        if read_n == 0 {
            break;
        }
        let next_total = downloaded.saturating_add(read_n as u64);
        if next_total > MAX_UPDATE_BYTES {
            return Err("Download interrotto: superato il limite massimo di sicurezza (100 MB).".to_string());
        }

        let slice = &chunk[..read_n];
        if magic_len < 2 {
            let take = (2 - magic_len).min(read_n);
            magic[magic_len..magic_len + take].copy_from_slice(&slice[..take]);
            magic_len += take;
        }
        writer
            .write_all(slice)
            .map_err(|e| format!("Errore scrittura file aggiornamento: {}", e))?;
        hasher.update(slice);
        downloaded = next_total;

        if downloaded.saturating_sub(last_reported_bytes) >= 65_536
            || (total_bytes > 0 && downloaded >= total_bytes)
        {
            last_reported_bytes = downloaded;
            let elapsed = start_time.elapsed().as_secs_f64().max(0.05);
            let speed_bps = downloaded as f64 / elapsed;
            let fraction = if total_bytes > 0 {
                (downloaded as f32 / total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            on_progress(UpdateProgress {
                downloaded_bytes: downloaded,
                total_bytes,
                fraction,
                speed_bps,
                phase: UpdatePhase::Downloading,
            });
        }
    }

    if cancel_flag.load(Ordering::SeqCst) {
        return Err("Aggiornamento annullato.".to_string());
    }

    writer
        .flush()
        .map_err(|e| format!("Errore flush file aggiornamento: {}", e))?;
    if let Ok(file) = writer.into_inner() {
        let _ = file.sync_all();
    }

    if downloaded < 64 * 1024 || magic != *b"MZ" {
        return Err("Il file scaricato non è un eseguibile Windows PE valido.".to_string());
    }
    if header_len > 0 && downloaded != header_len {
        return Err(format!(
            "Download incompleto ({} / {} byte): aggiornamento annullato per sicurezza.",
            downloaded, header_len
        ));
    }

    if let Some(expected) = expected_sha256 {
        let actual = hasher.finalize_hex();
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err("Verifica integrità SHA-256 fallita: file corrotto o alterato.".to_string());
        }
    }

    let elapsed = start_time.elapsed().as_secs_f64().max(0.05);
    on_progress(UpdateProgress {
        downloaded_bytes: downloaded,
        total_bytes: if total_bytes > 0 { total_bytes } else { downloaded },
        fraction: 1.0,
        speed_bps: downloaded as f64 / elapsed,
        phase: UpdatePhase::Installing,
    });

    if is_setup {
        stage_guard.disarm();
        Ok(stage_path)
    } else {
        let old_exe = current_exe.with_extension("old.exe");
        if old_exe.exists() {
            let _ = fs::remove_file(&old_exe);
        }

        fs::rename(&current_exe, &old_exe)
            .map_err(|e| format!("Impossibile rinominare l'eseguibile in uso: {}", e))?;

        if let Err(e) = fs::rename(&stage_path, &current_exe) {
            let _ = fs::rename(&old_exe, &current_exe);
            return Err(format!("Impossibile attivare il nuovo eseguibile: {}", e));
        }

        stage_guard.disarm();
        Ok(current_exe)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_detail_formats_percent_and_megabytes() {
        let full = format_progress_detail(5 * 1024 * 1024, 10 * 1024 * 1024, 2.5 * 1024.0 * 1024.0);
        assert_eq!(full, "50% · 5.0 / 10.0 MB · 2.5 MB/s");

        let unknown = format_progress_detail(2 * 1024 * 1024, 0, 0.0);
        assert_eq!(unknown, "2.0 MB");
    }

    #[test]
    fn cancel_flag_aborts_before_network_request() {
        let cancel = AtomicBool::new(true);
        let mut updates = Vec::new();
        let res = perform_self_update_with_progress(
            "https://github.com/riccardo-bettini/Monitor-Manager/releases/download/v2.1.0/monitor-manager.exe",
            "2.1.0",
            1000,
            None,
            &cancel,
            |p| updates.push(p),
        );
        assert!(res.is_err());
        assert!(updates.is_empty());
    }

    #[test]
    fn parse_version_tuple_orders_legacy_and_semver_correctly() {
        assert_eq!(parse_version_tuple("v1.20"), (1, 20, 0));
        assert_eq!(parse_version_tuple("1.2.3"), (1, 2, 3));
        assert_eq!(parse_version_tuple("v2.02"), (2, 0, 2));
        assert_eq!(parse_version_tuple("2.1.0"), (2, 1, 0));
        assert!(parse_version_tuple("2.1.0") > parse_version_tuple("v2.02"));
        assert!(parse_version_tuple("v1.10") > parse_version_tuple("v1.9"));
        assert!(parse_version_tuple("1.20") > parse_version_tuple("1.19"));
        assert!(is_prerelease_tag("v2.2.0-beta.1"));
        assert!(!is_prerelease_tag("v2.1.0"));
    }

    #[test]
    fn url_validation_rejects_untrusted_hosts_and_schemes() {
        assert!(is_allowed_download_url(
            "https://github.com/riccardo-bettini/Monitor-Manager/releases/download/v2.1.0/monitor-manager.exe"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/abc"
        ));
        assert!(!is_allowed_download_url(
            "http://github.com/riccardo-bettini/Monitor-Manager/releases/download/v2.1.0/monitor-manager.exe"
        ));
        assert!(!is_allowed_download_url("https://evil.example/monitor-manager.exe"));
        assert!(!is_allowed_download_url("https://github.com/other-user/repo/releases/download/v1/a.exe"));
        assert!(!is_allowed_release_page_url("https://github.com/riccardo-bettini/Monitor-Manager/releases & calc.exe"));
        assert!(is_allowed_release_page_url("https://github.com/riccardo-bettini/Monitor-Manager/releases/tag/v2.1.0"));
    }

    #[test]
    fn version_filename_sanitizer_strips_traversal() {
        assert_eq!(sanitize_version_for_filename("v2.1.0"), "2.1.0");
        assert_eq!(sanitize_version_for_filename(r"..\..\evil"), APP_VERSION);
        assert_eq!(sanitize_version_for_filename("v2.1.0-rc1"), "2.1.01");
    }

    #[test]
    fn sha256_matches_standard_test_vector() {
        let mut h = Sha256Hasher::new();
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let sums = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad *monitor-manager.exe\n";
        assert_eq!(
            parse_sha256_for_asset(sums, "monitor-manager.exe").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }
}
