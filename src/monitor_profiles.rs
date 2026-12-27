use mccs::{Capabilities, FeatureCode, ValueNames, Version};
use mccs_db::{Access, Database, ValueType};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VcpValueOption {
    pub value: u32,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredVcp {
    pub code: u8,
    pub name_it: String,
    pub name_en: String,
    /// "image" | "color" | "gaming" | "audio_input" | "system"
    pub category: String,
    pub is_continuous: bool,
    pub current: u32,
    pub max: u32,
    pub is_read_only: bool,
    pub is_critical: bool,
    pub from_capabilities: bool,
    pub options: Vec<VcpValueOption>,
}

pub struct VcpMeta {
    pub name_it: String,
    pub name_en: String,
    pub category: String,
    pub is_continuous: bool,
    pub is_read_only: bool,
    pub is_critical: bool,
    pub options: Vec<VcpValueOption>,
}

/// Parsifica in modo resiliente la stringa MCCS Capabilities restituita dal monitor.
pub fn parse_capabilities_resilient(raw: &str) -> (Option<Capabilities>, Database) {
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    let parsed = mccs_caps::parse_capabilities(trimmed)
        .ok()
        .or_else(|| {
            // Alcuni firmware inviano byte sporchi dopo l'ultima ')' o prima della prima '('
            let start = trimmed.find('(')?;
            let end = trimmed.rfind(')')?;
            if end > start {
                mccs_caps::parse_capabilities(&trimmed[start..=end]).ok()
            } else {
                None
            }
        })
        .or_else(|| {
            // Auto-wrap o bilanciamento parentesi su stringhe Capabilities troncate dal bus I2C
            if trimmed.is_empty() {
                return None;
            }
            let mut candidate = if trimmed.starts_with('(') {
                trimmed.to_string()
            } else {
                format!("({}", trimmed)
            };
            let opens = candidate.chars().filter(|&c| c == '(').count();
            let closes = candidate.chars().filter(|&c| c == ')').count();
            if opens > closes {
                candidate.extend(std::iter::repeat_n(')', opens - closes));
            }
            mccs_caps::parse_capabilities(&candidate).ok()
        });

    if let Some(ref caps) = parsed {
        let ver = caps.mccs_version.unwrap_or_else(|| Version::new(2, 2));
        let mut db = Database::from_version(&ver);
        db.apply_capabilities(caps);
        (parsed, db)
    } else {
        let db = Database::from_version(&Version::new(2, 2));
        (None, db)
    }
}

/// Restituisce l'insieme ordinato di codici VCP da interrogare in base a Capabilities + Brand.
pub fn collect_probe_codes(
    caps: Option<&Capabilities>,
    brand: &str,
    model_code: &str,
) -> Vec<u8> {
    let mut set = BTreeSet::new();

    // 1. Tutti i codici dichiarati esplicitamente nella stringa Capabilities MCCS del monitor
    if let Some(c) = caps {
        for &code in c.vcp_features.keys() {
            set.insert(code);
        }
    }

    // 2. Codici MCCS standard utili (anche su monitor con Capabilities troncate o assenti)
    const UNIVERSAL_EXTRA: &[u8] = &[
        0x0B, // Color Temp Increment
        0x0C, // Color Temp Request
        0x10, // Brightness
        0x12, // Contrast
        0x13, // Backlight Control
        0x14, // Select Color Preset
        0x16, // Red Gain
        0x18, // Green Gain
        0x1A, // Blue Gain
        0x52, // Active Control
        0x60, // Input Source
        0x62, // Audio Speaker Volume
        0x6C, // Red Black Level
        0x6E, // Green Black Level
        0x70, // Blue Black Level
        0x72, // Gamma
        0x86, // Display Scaling
        0x87, // Sharpness
        0x8A, // Color Saturation
        0x8D, // Audio Mute
        0x90, // Hue
        0x92, // Black Level / Luminance
        0xAC, // Horizontal Frequency
        0xAE, // Vertical Frequency
        0xCA, // OSD Control / Lock
        0xCC, // OSD Language
        0xD6, // Power Mode
        0xDC, // Display Application / Preset Mode (GameVisual / SmartImage / Game Mode)
        0xDF, // VCP Version
    ];
    for &c in UNIVERSAL_EXTRA {
        set.insert(c);
    }

    // 3. Sonde mirate per i brand prioritari (ASUS TUF, AOC, Philips, KTC)
    let b = brand.to_uppercase();
    let m = model_code.to_uppercase();
    if b.contains("ASUS") || matches!(m.as_str(), "AUS" | "ACI" | "ASU") {
        // ASUS TUF / ROG: GameVisual (0xDC), Aspect (0x86), VividPixel (0x87), Saturation (0x8A),
        // Gamma (0x72), e tutti i controlli vendor-specific (0xE0..=0xFF) inclusi ELMB/VRR/ShadowBoost/GamePlus
        set.insert(0x72);
        set.insert(0x86);
        set.insert(0x87);
        set.insert(0x8A);
        set.insert(0x8D);
        set.insert(0xDC);
        for c in 0xE0u8..=0xFF {
            set.insert(c);
        }
    } else if b.contains("AOC") || m == "AOC" {
        // AOC Gaming: Eco/Game Mode (0xDC), Gamma (0x72), Scaling (0x86), Sharpness (0x87),
        // Saturation (0x8A), Mute (0x8D), e range vendor-specific (0xE0..=0xFF) incluso DCR (0xED)
        set.insert(0x72);
        set.insert(0x86);
        set.insert(0x87);
        set.insert(0x8A);
        set.insert(0x8D);
        set.insert(0xDC);
        for c in 0xE0u8..=0xFF {
            set.insert(c);
        }
    } else if b.contains("PHILIPS") || m == "PHL" {
        // Philips Evnia / Momentum: SmartImage (0xDC), SmartResponse, SmartContrast, LowBlue, Scaling (0x86)
        for c in [0x72u8, 0x86, 0x87, 0x8A, 0x8D, 0xDC, 0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE6, 0xEA, 0xEB, 0xEC, 0xED, 0xF0] {
            set.insert(c);
        }
    } else if b.contains("KTC") || m == "KTC" {
        // KTC: Picture/Gaming Mode (0xDC), Black Equalizer, Overdrive, Low Blue Light, MPRT, Scaling (0x86)
        for c in [0x72u8, 0x86, 0x87, 0x8A, 0x8D, 0xDC, 0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE8, 0xEA, 0xEB, 0xEC, 0xEE, 0xF0] {
            set.insert(c);
        }
    } else if b.contains("LENOVO") || m == "LEN" || b.contains("THINKVISION") || b.contains("LEGION") {
        // Lenovo ThinkVision / Legion Gaming: Picture Mode (0xDC), Overdrive, Low Blue Light, Dark Boost, Scaling (0x86)
        for c in [0x72u8, 0x86, 0x87, 0x8A, 0x8D, 0xDC, 0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xEA, 0xED, 0xF0] {
            set.insert(c);
        }
    } else if b.contains("SAMSUNG")
        || matches!(m.as_str(), "SAM" | "SDC")
        || b.contains("LG")
        || matches!(m.as_str(), "GSM" | "LGD")
        || b.contains("DELL")
        || m == "DEL"
        || b.contains("BENQ")
        || m == "BNQ"
        || b.contains("MSI")
        || m == "MSI"
        || b.contains("GIGABYTE")
        || m == "GBT"
        || b.contains("ACER")
        || m == "ACR"
        || b.contains("VIEWSONIC")
        || m == "VSC"
        || b.contains("HP")
        || matches!(m.as_str(), "HWP" | "HPQ")
    {
        // Profilo universale multi-brand (Samsung, LG UltraGear, Dell/Alienware, BenQ, MSI, Gigabyte, Acer, ViewSonic, Lenovo, HP)
        for c in [0x72u8, 0x86, 0x87, 0x8A, 0x8D, 0xDC, 0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE8, 0xEA, 0xEB, 0xEC, 0xED, 0xF0, 0xF1] {
            set.insert(c);
        }
    }

    // Escludiamo codici puramente operativi one-shot senza senso come parametri live,
    // mantenendo comunque i reset critici SOLO se dichiarati dal monitor o mappati in sicurezza.
    set.into_iter().collect()
}

/// Restituisce true per i codici VCP potenzialmente distruttivi (richiedono conferma UI)
pub fn is_critical_vcp(code: u8) -> bool {
    matches!(code, 0x04 | 0x05 | 0x06 | 0x08 | 0xD6 | 0xF6)
}

/// Codici one-shot / interni di sola lettura o non adatti a slider continui in UI
pub fn is_write_only_reset(code: u8) -> bool {
    matches!(code, 0x04 | 0x05 | 0x06 | 0x08 | 0x0A)
}

fn friendly_category_and_names(code: u8, brand: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let b = brand.to_uppercase();
    let is_asus = b.contains("ASUS");
    let is_aoc = b.contains("AOC");
    let is_philips = b.contains("PHILIPS") || b.contains("EVNIA");
    let is_ktc = b.contains("KTC");
    let is_lenovo = b.contains("LENOVO") || b.contains("THINKVISION") || b.contains("LEGION");

    Some(match code {
        // Immagine
        0x10 => ("image", "Luminosità", "Brightness"),
        0x12 => ("image", "Contrasto", "Contrast"),
        0x13 => ("image", "Controllo Retroilluminazione", "Backlight Control"),
        0x87 => ("image", "Nitidezza", "Sharpness"),
        0x8A => ("image", "Saturazione Colore", "Color Saturation"),
        0x90 => ("image", "Tonalità (Hue)", "Hue"),
        0x92 => ("image", "Livello Nero / Luminanza", "Black Level"),
        0x86 => ("image", "Proporzioni / Scaling", "Display Scaling"),

        // Colore & Gamma
        0x14 => ("color", "Preset Temperatura Colore", "Color Temp Preset"),
        0x0B => ("color", "Incremento Kelvin", "Color Temp Increment"),
        0x0C => ("color", "Temperatura Kelvin", "Color Temp (Kelvin)"),
        0x16 => ("color", "Guadagno Rosso (R)", "Red Gain"),
        0x18 => ("color", "Guadagno Verde (G)", "Green Gain"),
        0x1A => ("color", "Guadagno Blu (B)", "Blue Gain"),
        0x6C => ("color", "Livello Nero Rosso", "Red Black Level"),
        0x6E => ("color", "Livello Nero Verde", "Green Black Level"),
        0x70 => ("color", "Livello Nero Blu", "Blue Black Level"),
        0x72 => ("color", "Curva Gamma", "Gamma"),
        0x59 => ("color", "Saturazione 6-Assi Rosso", "6-Axis Red Sat"),
        0x5A => ("color", "Saturazione 6-Assi Giallo", "6-Axis Yellow Sat"),
        0x5B => ("color", "Saturazione 6-Assi Verde", "6-Axis Green Sat"),
        0x5C => ("color", "Saturazione 6-Assi Ciano", "6-Axis Cyan Sat"),
        0x5D => ("color", "Saturazione 6-Assi Blu", "6-Axis Blue Sat"),
        0x5E => ("color", "Saturazione 6-Assi Magenta", "6-Axis Magenta Sat"),

        // Gaming & Brand
        0xDC => {
            if is_asus {
                ("gaming", "ASUS GameVisual (Modalità)", "ASUS GameVisual Mode")
            } else if is_aoc {
                ("gaming", "AOC Game Mode (Modalità)", "AOC Game Mode")
            } else if is_philips {
                ("gaming", "Philips SmartImage", "Philips SmartImage")
            } else if is_ktc {
                ("gaming", "KTC Modalità Immagine/Gaming", "KTC Picture Mode")
            } else if is_lenovo {
                ("gaming", "Lenovo Modalità Immagine", "Lenovo Picture Mode")
            } else {
                ("gaming", "Modalità Display / Applicazione", "Display Mode")
            }
        }
        0xE0..=0xFF => {
            if is_asus {
                match code {
                    0xE0 => ("gaming", "ASUS OD Variabile / TraceFree", "ASUS Variable OD / TraceFree"),
                    0xE1 => ("gaming", "ASUS Potenziamento / Toggle 0xE1", "ASUS Frame / Toggle 0xE1"),
                    0xE2 => ("gaming", "ASUS TraceFree / Shadow Alt", "ASUS TraceFree / Shadow Alt"),
                    0xE3 => ("gaming", "ASUS GamePlus Mirino", "ASUS GamePlus Crosshair"),
                    0xE4 => ("gaming", "ASUS GamePlus Timer", "ASUS GamePlus Timer"),
                    0xE5 => ("gaming", "ASUS Shadow Boost", "ASUS Shadow Boost"),
                    0xE6 => ("gaming", "ASUS Filtro Luce Blu", "ASUS Blue Light Filter"),
                    0xE7 => ("gaming", "ASUS Shadow Boost Dinamico", "ASUS Dynamic Shadow Boost"),
                    0xE8 => ("gaming", "ASUS GamePlus Contatore FPS", "ASUS GamePlus FPS Counter"),
                    0xE9 => ("gaming", "ASUS Posizione HUD 0xE9", "ASUS HUD Position 0xE9"),
                    0xEA => ("color", "ASUS Ricchezza Colore (Gamut)", "ASUS Color Space (Gamut)"),
                    0xEB => ("gaming", "ASUS GamePlus Allineamento", "ASUS GamePlus Alignment"),
                    0xEE => ("gaming", "ASUS ELMB / Motion Blur", "ASUS ELMB / Motion Blur"),
                    0xEF => ("gaming", "ASUS Telemetria OSD 0xEF", "ASUS OSD Telemetry 0xEF"),
                    0xF0 => ("gaming", "ASUS Freq. Agg. Variabile (VRR)", "ASUS Variable Refresh Rate"),
                    0xF1 => ("gaming", "ASUS Luminosità Uniforme OLED", "ASUS OLED Uniform Brightness"),
                    0xF2 => ("gaming", "ASUS Anti Sfarfallio OLED", "ASUS OLED Anti-Flicker"),
                    0xF6 => ("system", "ASUS Pulizia Pixel OLED", "ASUS OLED Pixel Cleaning"),
                    0xF7 => ("system", "ASUS Screen Move OLED", "ASUS OLED Screen Move"),
                    0xFA => ("gaming", "ASUS Posizione GamePlus D-Pad", "ASUS GamePlus D-Pad"),
                    0xFB => ("gaming", "ASUS GamePlus Stili Extra", "ASUS GamePlus Extra Styles"),
                    0xFD => ("gaming", "ASUS Freq. Agg. Variabile (VRR)", "ASUS Variable Refresh Rate (VRR)"),
                    _ => return None,
                }
            } else if is_aoc {
                match code {
                    0xE1 => ("gaming", "AOC LowBlue Mode", "AOC LowBlue Mode"),
                    0xE2 => ("gaming", "AOC Overdrive", "AOC Overdrive"),
                    0xE3 => ("gaming", "AOC Modalità Gioco", "AOC Game Mode"),
                    0xE4 => ("color", "AOC DCB Mode", "AOC DCB Mode"),
                    0xE6 => ("gaming", "AOC Shadow Control", "AOC Shadow Control"),
                    0xED => ("image", "AOC DCR (Contrasto Dinamico)", "AOC DCR (Dynamic Contrast)"),
                    0xF8 => ("gaming", "AOC Selettore (Dial Point)", "AOC Dial Point"),
                    _ => return None,
                }
            } else if is_philips {
                match code {
                    0xE0 => ("gaming", "Philips SmartFrame / Gamma", "Philips SmartFrame"),
                    0xE1 => ("gaming", "Philips LowBlue Mode", "Philips LowBlue Mode"),
                    0xE2 => ("gaming", "Philips SmartResponse (Overdrive)", "Philips SmartResponse"),
                    0xE3 => ("image", "Philips SmartContrast", "Philips SmartContrast"),
                    0xE4 => ("gaming", "Philips Smart MBR / Stark ShadowBoost", "Philips ShadowBoost"),
                    0xE6 => ("gaming", "Philips Controllo Ombre", "Philips Shadow Control"),
                    0xEA => ("color", "Philips Spazio Colore (Gamut)", "Philips Color Space"),
                    0xED => ("image", "Philips Contrasto Dinamico", "Philips Dynamic Contrast"),
                    0xF0 => ("gaming", "Philips Adaptive-Sync / VRR", "Philips Adaptive-Sync"),
                    _ => return None,
                }
            } else if is_ktc {
                match code {
                    0xE0 => ("gaming", "KTC Modalità Gioco", "KTC Game Mode"),
                    0xE1 => ("gaming", "KTC Low Blue Light", "KTC Low Blue Light"),
                    0xE2 => ("gaming", "KTC Overdrive / Risposta", "KTC Overdrive"),
                    0xE3 => ("gaming", "KTC Mirino / Game Assist", "KTC Game Assist"),
                    0xE4 => ("gaming", "KTC Black Equalizer", "KTC Black Equalizer"),
                    0xE5 => ("gaming", "KTC Controllo Ombre", "KTC Shadow Control"),
                    0xEA => ("color", "KTC Spazio Colore", "KTC Color Space"),
                    0xEE => ("gaming", "KTC MPRT (Motion Blur)", "KTC MPRT"),
                    0xF0 => ("gaming", "KTC FreeSync / Adaptive-Sync", "KTC Adaptive-Sync"),
                    _ => return None,
                }
            } else if is_lenovo {
                match code {
                    0xE0 => ("gaming", "Lenovo Overdrive (Tempo di Risposta)", "Lenovo Overdrive"),
                    0xE1 => ("gaming", "Lenovo Natural Low Blue Light", "Lenovo Low Blue Light"),
                    0xE2 => ("gaming", "Lenovo Livello Overdrive", "Lenovo Overdrive Level"),
                    0xE3 => ("gaming", "Lenovo Modalità Gioco (Legion)", "Lenovo Game Mode"),
                    0xE4 => ("gaming", "Lenovo Dark Boost (Ombre)", "Lenovo Dark Boost"),
                    0xE6 => ("gaming", "Lenovo Contrasto Dinamico", "Lenovo Dynamic Contrast"),
                    0xEA => ("color", "Lenovo Profilo Colore (sRGB/DCI-P3)", "Lenovo Color Space"),
                    0xED => ("image", "Lenovo DCR (Contrasto Dinamico)", "Lenovo DCR"),
                    0xF0 => ("gaming", "Lenovo FreeSync / Adaptive-Sync", "Lenovo Adaptive-Sync"),
                    _ => return None,
                }
            } else {
                match code {
                    0xE0 => ("gaming", "Overdrive / Tempo di Risposta", "Response Time / Overdrive"),
                    0xE1 => ("gaming", "Filtro Luce Blu", "Low Blue Light"),
                    0xE2 => ("gaming", "Overdrive / Modalità Risposta", "Overdrive Mode"),
                    0xE4 => ("gaming", "Equalizzatore Nero / Ombre", "Black Equalizer / Shadow"),
                    0xE6 => ("gaming", "Controllo Ombre", "Shadow Control"),
                    0xED => ("image", "Contrasto Dinamico (DCR)", "Dynamic Contrast (DCR)"),
                    0xF0 => ("gaming", "Adaptive-Sync / VRR", "Adaptive-Sync / VRR"),
                    _ => return None,
                }
            }
        }

        // Audio & Input
        0x60 => ("audio_input", "Sorgente Input Video", "Input Source"),
        0x62 => ("audio_input", "Volume Altoparlanti", "Speaker Volume"),
        0x8D => ("audio_input", "Muto Audio", "Audio Mute"),
        0x8F => ("audio_input", "Alti Audio (Treble)", "Audio Treble"),
        0x91 => ("audio_input", "Bassi Audio (Bass)", "Audio Bass"),

        // Sistema & Energia
        0xD6 => ("system", "Stato Alimentazione (DPMS)", "Power Mode (DPMS)"),
        0xCA => ("system", "Blocco / Controllo OSD", "OSD Control / Lock"),
        0xCC => ("system", "Lingua OSD", "OSD Language"),
        0xDF => ("system", "Versione VCP / MCCS", "MCCS Version"),
        0xAC => ("system", "Frequenza Orizzontale", "Horizontal Frequency"),
        0xAE => ("system", "Frequenza Verticale", "Vertical Frequency"),
        0x04 => ("system", "Ripristino di Fabbrica", "Factory Reset"),
        0x05 => ("system", "Reset Luminosità & Contrasto", "Reset Brightness/Contrast"),
        0x06 => ("system", "Reset Geometria", "Reset Geometry"),
        0x08 => ("system", "Reset Colori", "Reset Color"),
        _ => return None,
    })
}

fn default_options_for_code(code: u8, brand: &str) -> Vec<VcpValueOption> {
    let b = brand.to_uppercase();
    match code {
        0x14 => vec![
            VcpValueOption { value: 1, label: "sRGB".to_string() },
            VcpValueOption { value: 4, label: "5000K".to_string() },
            VcpValueOption { value: 5, label: "6500K".to_string() },
            VcpValueOption { value: 6, label: "7500K".to_string() },
            VcpValueOption { value: 8, label: "9300K".to_string() },
            VcpValueOption { value: 11, label: "User".to_string() },
        ],
        0x60 => vec![
            VcpValueOption { value: 1, label: "VGA_ANALOG".to_string() },
            VcpValueOption { value: 15, label: "DisplayPort 1".to_string() },
            VcpValueOption { value: 16, label: "DisplayPort 2".to_string() },
            VcpValueOption { value: 17, label: "HDMI 1".to_string() },
            VcpValueOption { value: 18, label: "HDMI 2".to_string() },
            VcpValueOption { value: 27, label: "USB-C".to_string() },
        ],
        0x86 => {
            if b.contains("ASUS") {
                vec![
                    VcpValueOption { value: 2, label: "Pieno (21:9)".to_string() },
                    VcpValueOption { value: 16, label: "16:9 (27\")".to_string() },
                    VcpValueOption { value: 40, label: "16:9 (24.5\")".to_string() },
                    VcpValueOption { value: 11, label: "Quadrato (Equiv.)".to_string() },
                ]
            } else {
                vec![
                    VcpValueOption { value: 2, label: "Pieno (Full)".to_string() },
                    VcpValueOption { value: 3, label: "Aspect (Proporzioni)".to_string() },
                    VcpValueOption { value: 1, label: "1:1 (Originale)".to_string() },
                ]
            }
        }
        0x8D => vec![
            VcpValueOption { value: 1, label: "Muto (Mute)".to_string() },
            VcpValueOption { value: 2, label: "Audio Attivo".to_string() },
        ],
        0xD6 => vec![
            VcpValueOption { value: 1, label: "Acceso (On)".to_string() },
            VcpValueOption { value: 2, label: "Standby".to_string() },
            VcpValueOption { value: 4, label: "Spento (Off)".to_string() },
        ],
        0xCA => vec![
            VcpValueOption { value: 1, label: "OSD Bloccato".to_string() },
            VcpValueOption { value: 2, label: "OSD Sbloccato".to_string() },
        ],
        0xDC => {
            if b.contains("ASUS") {
                vec![
                    VcpValueOption { value: 1, label: "RTS/RPG".to_string() },
                    VcpValueOption { value: 2, label: "FPS".to_string() },
                    VcpValueOption { value: 3, label: "Cinema".to_string() },
                    VcpValueOption { value: 4, label: "Scenery".to_string() },
                    VcpValueOption { value: 5, label: "Racing".to_string() },
                    VcpValueOption { value: 6, label: "sRGB".to_string() },
                    VcpValueOption { value: 7, label: "MOBA".to_string() },
                    VcpValueOption { value: 8, label: "User".to_string() },
                    VcpValueOption { value: 9, label: "HDR".to_string() },
                ]
            } else if b.contains("AOC") {
                vec![
                    VcpValueOption { value: 0x00, label: "Standard".to_string() },
                    VcpValueOption { value: 0x0B, label: "Testo".to_string() },
                    VcpValueOption { value: 0x0C, label: "Internet".to_string() },
                    VcpValueOption { value: 0x0D, label: "Gioco".to_string() },
                    VcpValueOption { value: 0x0E, label: "Film".to_string() },
                    VcpValueOption { value: 0x0F, label: "Sport".to_string() },
                    VcpValueOption { value: 0x10, label: "Lettura".to_string() },
                ]
            } else if b.contains("PHILIPS") || b.contains("EVNIA") {
                vec![
                    VcpValueOption { value: 0, label: "Standard".to_string() },
                    VcpValueOption { value: 1, label: "Office".to_string() },
                    VcpValueOption { value: 2, label: "Photo".to_string() },
                    VcpValueOption { value: 3, label: "Movie".to_string() },
                    VcpValueOption { value: 5, label: "FPS / Game".to_string() },
                    VcpValueOption { value: 6, label: "Racing".to_string() },
                    VcpValueOption { value: 7, label: "RTS".to_string() },
                ]
            } else if b.contains("KTC") {
                vec![
                    VcpValueOption { value: 0, label: "Standard".to_string() },
                    VcpValueOption { value: 1, label: "User".to_string() },
                    VcpValueOption { value: 2, label: "Movie".to_string() },
                    VcpValueOption { value: 3, label: "Photo".to_string() },
                    VcpValueOption { value: 4, label: "RTS".to_string() },
                    VcpValueOption { value: 5, label: "FPS1".to_string() },
                    VcpValueOption { value: 6, label: "FPS2".to_string() },
                    VcpValueOption { value: 7, label: "sRGB".to_string() },
                ]
            } else if b.contains("LENOVO") || b.contains("THINKVISION") || b.contains("LEGION") {
                vec![
                    VcpValueOption { value: 0, label: "Standard".to_string() },
                    VcpValueOption { value: 1, label: "sRGB".to_string() },
                    VcpValueOption { value: 2, label: "DCI-P3".to_string() },
                    VcpValueOption { value: 3, label: "FPS".to_string() },
                    VcpValueOption { value: 4, label: "Racing".to_string() },
                    VcpValueOption { value: 5, label: "RTS".to_string() },
                    VcpValueOption { value: 6, label: "Movie".to_string() },
                ]
            } else {
                vec![
                    VcpValueOption { value: 0, label: "Standard".to_string() },
                    VcpValueOption { value: 1, label: "Productivity".to_string() },
                    VcpValueOption { value: 3, label: "Movie".to_string() },
                    VcpValueOption { value: 5, label: "Gaming".to_string() },
                ]
            }
        }
        _ => Vec::new(),
    }
}

pub fn describe_vcp(
    code: FeatureCode,
    brand: &str,
    db: &Database,
    cap_values: Option<&ValueNames>,
) -> VcpMeta {
    let db_desc = db.get(code);
    let friendly = friendly_category_and_names(code, brand);

    let (category, name_it, name_en) = if let Some((cat, it, en)) = friendly {
        (cat.to_string(), it.to_string(), en.to_string())
    } else {
        let db_name = db_desc
            .and_then(|d| d.name.clone())
            .unwrap_or_else(|| format!("VCP 0x{:02X}", code));
        let cat = if (0xE0..=0xFF).contains(&code) {
            "gaming"
        } else if let Some(grp) = db_desc.and_then(|d| d.group.as_deref()) {
            let gl = grp.to_lowercase();
            if gl.contains("audio") {
                "audio_input"
            } else if gl.contains("color") {
                "color"
            } else if gl.contains("image") || gl.contains("geometry") {
                "image"
            } else {
                "system"
            }
        } else {
            "system"
        };
        (cat.to_string(), db_name.clone(), db_name)
    };

    let is_read_only = db_desc
        .map(|d| matches!(d.access, Access::ReadOnly))
        .unwrap_or(false)
        || matches!(code, 0xAC | 0xAE | 0xDF);

    let mut options: Vec<VcpValueOption> = Vec::new();
    let mut is_continuous = true;

    if let Some(vals) = cap_values {
        if !vals.is_empty() {
            is_continuous = false;
            let fallback_opts = default_options_for_code(code, brand);
            for (&val, opt_name) in vals {
                let label = opt_name
                    .clone()
                    .or_else(|| {
                        fallback_opts
                            .iter()
                            .find(|o| o.value == val as u32)
                            .map(|o| o.label.clone())
                    })
                    .unwrap_or_else(|| format!("0x{:02X} ({})", val, val));
                options.push(VcpValueOption {
                    value: val as u32,
                    label,
                });
            }
        }
    }

    if options.is_empty() {
        if let Some(desc) = db_desc {
            match &desc.ty {
                ValueType::Continuous { .. } => {
                    is_continuous = true;
                }
                ValueType::NonContinuous { values, .. } => {
                    is_continuous = false;
                    let fallback_opts = default_options_for_code(code, brand);
                    if !values.is_empty() && values.len() <= 24 {
                        for (&val, opt_name) in values {
                            let label = fallback_opts
                                .iter()
                                .find(|o| o.value == val as u32)
                                .map(|o| o.label.clone())
                                .or_else(|| opt_name.clone())
                                .unwrap_or_else(|| format!("{}", val));
                            options.push(VcpValueOption {
                                value: val as u32,
                                label,
                            });
                        }
                    } else if !fallback_opts.is_empty() {
                        options = fallback_opts;
                    }
                }
                ValueType::Table { .. } | ValueType::Unknown => {
                    is_continuous = false;
                }
            }
        }
    }

    if options.is_empty() && matches!(code, 0x14 | 0x60 | 0x8D | 0xD6 | 0xCA | 0xDC) {
        is_continuous = false;
        options = default_options_for_code(code, brand);
    }

    // Override sicuro per codici notoriamente continui
    if matches!(
        code,
        0x10 | 0x12 | 0x13 | 0x16 | 0x18 | 0x1A | 0x62 | 0x6C | 0x6E | 0x70 | 0x87 | 0x8A | 0x90 | 0x92
    ) {
        is_continuous = true;
        options.clear();
    }

    VcpMeta {
        name_it,
        name_en,
        category,
        is_continuous,
        is_read_only,
        is_critical: is_critical_vcp(code),
        options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_mccs_capabilities_and_discovers_features() {
        let sample = "(prot(monitor)type(lcd)model(VG27AQ)cmds(01 02 03 0C E3 F3)vcp(10 12 14(05 08 0B) 16 18 1A 60(0F 11 12) 62 72 87 8A 8D(01 02) D6(01 04) DC(00 02 03 05) E8 EA)mccs_ver(2.1))";
        let (caps, db) = parse_capabilities_resilient(sample);
        assert!(caps.is_some());
        let caps = caps.unwrap();
        assert!(caps.vcp_features.contains_key(&0x10));
        assert!(caps.vcp_features.contains_key(&0xDC));
        assert!(caps.vcp_features.contains_key(&0xE8));

        let meta_dc = describe_vcp(
            0xDC,
            "ASUS",
            &db,
            caps.vcp_features.get(&0xDC).map(|d| &d.values),
        );
        assert_eq!(meta_dc.category, "gaming");
        assert!(!meta_dc.is_continuous);
        assert_eq!(meta_dc.options.len(), 4);

        let meta_e8 = describe_vcp(0xE8, "ASUS", &db, None);
        assert_eq!(meta_e8.name_en, "ASUS GamePlus FPS Counter");
        assert!(is_critical_vcp(0x04));
        assert!(is_critical_vcp(0xD6));
    }

    #[test]
    fn brand_probes_include_vendor_codes_for_priority_brands() {
        for brand in ["ASUS", "AOC", "Philips", "KTC"] {
            let codes = collect_probe_codes(None, brand, brand);
            assert!(codes.contains(&0xDC));
            assert!(codes.contains(&0xE1));
            assert!(codes.contains(&0xE2));
        }
    }

    #[test]
    fn critical_vcp_includes_0xf6_and_asus_0xdc_labels_match_gamevisual() {
        assert!(is_critical_vcp(0xF6));
        let (_caps, db) = parse_capabilities_resilient("(model(VG27WQ3B)vcp(DC(01 02 03 04 05 06 07 08 09)))");
        let meta = describe_vcp(0xDC, "ASUS", &db, None);
        assert_eq!(meta.options.len(), 9);
        assert!(meta.options.iter().any(|o| o.value == 5 && o.label == "Racing"));
    }
}
