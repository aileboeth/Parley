//! Desktop-only UI preferences (language, last room), stored next to the engine data
//! in `PARLEY_HOME/ui-prefs.json`. Engine settings stay in `config.toml`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::i18n::Lang;
use super::theme::ThemeKind;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub lang: Lang,
    #[serde(default)]
    pub last_repo: Option<String>,
    /// Room open when the app last closed.
    #[serde(default)]
    pub last_room: Option<String>,
    /// Look: "crisp" (清爽工具, default) or "ivory" (米白).
    #[serde(default)]
    pub theme: ThemeKind,
    /// In the ivory look, set AI replies in the serif reading face.
    #[serde(default = "default_true")]
    pub serif_ai: bool,
}

fn default_true() -> bool {
    true
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self { lang: Lang::default(), last_repo: None, last_room: None, theme: ThemeKind::default(), serif_ai: true }
    }
}

fn prefs_path(parley_home: &Path) -> PathBuf {
    parley_home.join("ui-prefs.json")
}

impl UiPrefs {
    pub fn load(parley_home: &Path) -> Self {
        std::fs::read_to_string(prefs_path(parley_home))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, parley_home: &Path) {
        if let Ok(raw) = serde_json::to_string_pretty(self) {
            if let Err(e) = std::fs::write(prefs_path(parley_home), raw) {
                tracing::warn!("Could not save UI preferences: {e}");
            }
        }
    }
}
