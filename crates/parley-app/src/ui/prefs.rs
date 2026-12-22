//! Desktop-only UI preferences (language, last room), stored next to the engine data
//! in `PARLEY_HOME/ui-prefs.json`. Engine settings stay in `config.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use parley_core::Vendor;
use serde::{Deserialize, Serialize};

use super::fonts::FontKind;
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
    #[serde(default)]
    pub font: FontKind,
    /// `welcome::TERMS_VERSION` the user has been through; 0 shows the tour.
    #[serde(default)]
    pub terms_seen: u32,
    /// Room IDs pinned to the top of the sidebar list.
    #[serde(default)]
    pub pinned_rooms: Vec<String>,
    /// Sidebar hidden (Ctrl+B).
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// Project groups folded in the sidebar (repo paths; empty string = no project).
    #[serde(default)]
    pub folded_projects: Vec<String>,
    /// Animations (they also stay off while Windows has its own animation effects off).
    #[serde(default = "default_true")]
    pub motion: bool,
    /// Model and effort picked per member on the home screen, for the next new chats.
    #[serde(default)]
    pub home_models: BTreeMap<Vendor, HomeModel>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HomeModel {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
}

fn default_true() -> bool {
    true
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            lang: Lang::default(),
            last_repo: None,
            last_room: None,
            theme: ThemeKind::default(),
            font: FontKind::default(),
            terms_seen: 0,
            pinned_rooms: Vec::new(),
            sidebar_collapsed: false,
            folded_projects: Vec::new(),
            motion: true,
            home_models: BTreeMap::new(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_prefs_pinned_rooms_defaults_and_roundtrips() {
        let legacy: UiPrefs = serde_json::from_str(r#"{"lang":"zh","serif_ai":true}"#).unwrap();
        assert!(legacy.pinned_rooms.is_empty());
        assert!(!legacy.sidebar_collapsed);
        assert_eq!(legacy.font, FontKind::MiSans);
        assert!(legacy.folded_projects.is_empty());
        assert!(legacy.home_models.is_empty());

        let opus = HomeModel { model: "opus".into(), effort: "high".into() };
        let prefs = UiPrefs {
            home_models: BTreeMap::from([(Vendor::Claude, opus.clone())]),
            pinned_rooms: vec!["room-a".into(), "room-b".into()],
            ..UiPrefs::default()
        };
        let raw = serde_json::to_string(&prefs).unwrap();
        let back: UiPrefs = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.pinned_rooms, vec!["room-a", "room-b"]);
        assert_eq!(back.home_models.get(&Vendor::Claude), Some(&opus));
    }
}
