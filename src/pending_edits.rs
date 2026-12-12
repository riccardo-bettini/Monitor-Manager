use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEdit {
    pub baseline: i32,
    pub current: i32,
    pub default_value: i32,
}

/// Gestisce le modifiche in anteprima (non ancora salvate) per i parametri *specifici*.
/// I parametri immediati (luminosità, luce notturna Windows, volume, input, preset modalità,
/// HDR, mirino/overlay, risoluzione/Hz/DPI/orientamento) NON passano da questo manager.
#[derive(Debug, Default)]
pub struct PendingEditsManager {
    edits: HashMap<(u32, String), PendingEdit>,
}

/// Restituisce il valore di fabbrica/predefinito ragionevole per il pulsante "Ripristina".
pub fn default_value_for_param(key: &str) -> i32 {
    match key {
        "contrast" => 50,
        "sharpness" => 50,
        "saturation" => 50,
        "color_temp" => 5,
        "red_gain" | "green_gain" | "blue_gain" => 100,
        "vivid_pixel" => 0,
        "variable_od" => 0,
        "blue_light" => 0,
        "shadow_boost" => 0,
        "dynamic_shadow_boost" => 0,
        "elmb" => 0,
        "oled_flicker" => 0,
        "uniform_brightness" => 0,
        "aspect_control" => 0,
        "color_space" => 0,
        "aoc_shadow_control" => 50,
        "aoc_game_color" => 10,
        "aoc_dcb_mode" => 0,
        "aoc_overdrive" => 0,
        "aoc_gamma_mode" => 0,
        "aoc_low_blue" => 0,
        "aoc_dcr" => 0,
        "aoc_image_ratio" => 0,
        "sw_gamma" => 100,
        "sw_warmth" => 0,
        "sw_contrast" => 100,
        "sw_red" | "sw_green" | "sw_blue" => 100,
        _ => 50,
    }
}

impl PendingEditsManager {
    pub fn new() -> Self {
        Self {
            edits: HashMap::new(),
        }
    }

    /// Registra o aggiorna una modifica in anteprima.
    /// Alla prima modifica viene salvato `baseline_if_new`.
    /// Se `new_value` coincide nuovamente con `baseline`, la voce viene rimossa (non più dirty).
    pub fn preview(
        &mut self,
        monitor_id: u32,
        key: &str,
        baseline_if_new: i32,
        new_value: i32,
        default_value: i32,
    ) {
        let map_key = (monitor_id, key.to_string());
        if let Some(entry) = self.edits.get_mut(&map_key) {
            entry.current = new_value;
            if entry.current == entry.baseline {
                self.edits.remove(&map_key);
            }
        } else if new_value != baseline_if_new {
            self.edits.insert(
                map_key,
                PendingEdit {
                    baseline: baseline_if_new,
                    current: new_value,
                    default_value,
                },
            );
        }
    }

    /// Conferma definitivamente la modifica pendente e restituisce il valore salvato.
    pub fn save(&mut self, monitor_id: u32, key: &str) -> Option<i32> {
        self.edits
            .remove(&(monitor_id, key.to_string()))
            .map(|e| e.current)
    }

    /// Annulla la modifica pendente e restituisce il valore `baseline` da ripristinare su hardware.
    pub fn undo(&mut self, monitor_id: u32, key: &str) -> Option<i32> {
        self.edits
            .remove(&(monitor_id, key.to_string()))
            .map(|e| e.baseline)
    }

    /// Porta il parametro in anteprima al valore predefinito di fabbrica.
    /// Rimane pendente finché l'utente non preme "Salva" (salvo coincida già col baseline).
    pub fn reset_to_default(
        &mut self,
        monitor_id: u32,
        key: &str,
        baseline_if_new: i32,
        default_value: i32,
    ) -> i32 {
        self.preview(monitor_id, key, baseline_if_new, default_value, default_value);
        default_value
    }

    #[allow(dead_code)]
    pub fn is_dirty(&self, monitor_id: u32, key: &str) -> bool {
        self.edits.contains_key(&(monitor_id, key.to_string()))
    }

    #[allow(dead_code)]
    pub fn has_any_dirty(&self) -> bool {
        !self.edits.is_empty()
    }

    pub fn dirty_keys_for_monitor(&self, monitor_id: u32) -> HashSet<String> {
        self.edits
            .keys()
            .filter(|(id, _)| *id == monitor_id)
            .map(|(_, k)| k.clone())
            .collect()
    }

    /// Svuota tutte le modifiche non salvate restituendo `(monitor_id, param_key, baseline)`.
    pub fn take_all_to_revert(&mut self) -> Vec<(u32, String, i32)> {
        self.edits
            .drain()
            .map(|((id, key), edit)| (id, key, edit.baseline))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_undo_restores_baseline() {
        let mut mgr = PendingEditsManager::new();
        mgr.preview(1, "contrast", 50, 75, 50);
        assert!(mgr.is_dirty(1, "contrast"));
        mgr.preview(1, "contrast", 99, 80, 50);
        assert_eq!(mgr.undo(1, "contrast"), Some(50));
        assert!(!mgr.is_dirty(1, "contrast"));
    }

    #[test]
    fn preview_save_commits_and_clears_dirty() {
        let mut mgr = PendingEditsManager::new();
        mgr.preview(2, "sharpness", 40, 65, 50);
        assert!(mgr.has_any_dirty());
        assert_eq!(mgr.save(2, "sharpness"), Some(65));
        assert!(!mgr.is_dirty(2, "sharpness"));
        assert!(!mgr.has_any_dirty());
    }

    #[test]
    fn preview_back_to_baseline_clears_dirty() {
        let mut mgr = PendingEditsManager::new();
        mgr.preview(1, "saturation", 50, 70, 50);
        assert!(mgr.is_dirty(1, "saturation"));
        mgr.preview(1, "saturation", 50, 50, 50);
        assert!(!mgr.is_dirty(1, "saturation"));
    }

    #[test]
    fn reset_to_default_stays_dirty_until_saved() {
        let mut mgr = PendingEditsManager::new();
        let val = mgr.reset_to_default(1, "contrast", 80, 50);
        assert_eq!(val, 50);
        assert!(mgr.is_dirty(1, "contrast"));
        assert_eq!(mgr.undo(1, "contrast"), Some(80));
        assert!(!mgr.is_dirty(1, "contrast"));
    }

    #[test]
    fn take_all_to_revert_drains_multiple_monitors() {
        let mut mgr = PendingEditsManager::new();
        mgr.preview(1, "contrast", 60, 80, 50);
        mgr.preview(1, "vcp:16", 45, 55, 50);
        mgr.preview(2, "aoc_low_blue", 0, 2, 0);
        assert_eq!(mgr.dirty_keys_for_monitor(1).len(), 2);
        assert_eq!(mgr.dirty_keys_for_monitor(2).len(), 1);
        let reverted = mgr.take_all_to_revert();
        assert_eq!(reverted.len(), 3);
        assert!(!mgr.has_any_dirty());
    }
}
