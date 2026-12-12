//! Desktop-only UI preferences (language, last room), stored next to the engine data
//! in `PARLEY_HOME/ui-prefs.json`. Engine settings stay in `config.toml`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::i18n::Lang;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub lang: Lang,
    #[serde(default)]
    pub last_repo: Option<String>,
    /// Room open when the app last closed.
    #[serde(default)]
    pub last_room: Option<String>,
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
