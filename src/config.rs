//! Persistent configuration for Interior Map Zoom.

use viper::{Game, Result};

/// Supported pause-map cursor snap radii (metres) for latching onto remote interiors.
pub const SNAP_RADIUS_OPTIONS: [f32; 4] = [20.0, 35.0, 60.0, 100.0];
pub const DEFAULT_SNAP_RADIUS_INDEX: usize = 1; // 35 m

pub const KEY_ENABLED: &str = "enabled";
pub const KEY_SNAP_RADIUS_INDEX: &str = "snap_radius_index";
pub const KEY_SHOW_HUD: &str = "show_hud_indicator";
pub const KEY_AUTO_CLEAR_ON_CLOSE: &str = "auto_clear_on_close";

/// Runtime settings persisted under `[mod]` in `mods/viper-interior-map-zoom/settings.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub snap_radius_index: usize,
    pub show_hud_indicator: bool,
    pub auto_clear_on_close: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            snap_radius_index: DEFAULT_SNAP_RADIUS_INDEX,
            show_hud_indicator: true,
            auto_clear_on_close: true,
        }
    }
}

impl Config {
    /// Active pause-map cursor snap radius in metres.
    pub fn snap_radius_m(self) -> f32 {
        SNAP_RADIUS_OPTIONS[self.snap_radius_index.min(SNAP_RADIUS_OPTIONS.len() - 1)]
    }

    /// Formatted label for the currently selected cursor snap radius.
    pub fn snap_radius_label(self) -> &'static str {
        const LABELS: [&str; 4] = ["20 m", "35 m", "60 m", "100 m"];
        LABELS[self.snap_radius_index.min(LABELS.len() - 1)]
    }

    /// Cycles through the cursor snap radius presets.
    pub fn cycle_snap_radius(&mut self) {
        self.snap_radius_index = (self.snap_radius_index + 1) % SNAP_RADIUS_OPTIONS.len();
    }

    /// Clamps a persisted index into the valid range.
    pub fn clamp_snap_radius_index(idx: usize) -> usize {
        idx.min(SNAP_RADIUS_OPTIONS.len() - 1)
    }

    /// Loads persisted settings from `g.settings()`, falling back to defaults.
    pub fn load(g: &Game<'_>) -> Self {
        let s = g.settings();
        let def = Self::default();
        Self {
            enabled: s.get_bool(KEY_ENABLED).unwrap_or(def.enabled),
            snap_radius_index: s
                .get_u64(KEY_SNAP_RADIUS_INDEX)
                .map(|v| Self::clamp_snap_radius_index(v as usize))
                .unwrap_or(def.snap_radius_index),
            show_hud_indicator: s
                .get_bool(KEY_SHOW_HUD)
                .unwrap_or(def.show_hud_indicator),
            auto_clear_on_close: s
                .get_bool(KEY_AUTO_CLEAR_ON_CLOSE)
                .unwrap_or(def.auto_clear_on_close),
        }
    }

    /// Saves all settings to `mods/viper-interior-map-zoom/settings.toml`.
    pub fn save(self, g: &Game<'_>) -> Result<()> {
        let s = g.settings();
        s.set(KEY_ENABLED, self.enabled)?;
        s.set(KEY_SNAP_RADIUS_INDEX, self.snap_radius_index)?;
        s.set(KEY_SHOW_HUD, self.show_hud_indicator)?;
        s.set(KEY_AUTO_CLEAR_ON_CLOSE, self.auto_clear_on_close)?;
        s.save()
    }
}
