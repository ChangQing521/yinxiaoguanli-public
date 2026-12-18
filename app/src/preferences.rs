use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuditionMode {
    Waveform,
    Hover,
    Manual,
}
impl AuditionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Waveform => "点击波形",
            Self::Hover => "悬停试听",
            Self::Manual => "手动播放",
        }
    }
    pub fn next(self) -> Self {
        match self {
            Self::Waveform => Self::Hover,
            Self::Hover => Self::Manual,
            Self::Manual => Self::Waveform,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub light: bool,
    pub audition: AuditionMode,
    pub auto_next: bool,
    pub loop_track: bool,
    pub volume: f32,
    pub sidebar_width: f32,
    #[serde(deserialize_with = "deserialize_column_widths")]
    pub column_widths: [f32; 4],
    pub grid: bool,
    pub search_history: Vec<String>,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            light: false,
            audition: AuditionMode::Waveform,
            auto_next: false,
            loop_track: false,
            volume: 0.72,
            sidebar_width: 280.0,
            column_widths: [380.0, 430.0, 110.0, 180.0],
            grid: false,
            search_history: Vec::new(),
        }
    }
}
fn deserialize_column_widths<'de, D>(deserializer: D) -> Result<[f32; 4], D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut widths = Vec::<f32>::deserialize(deserializer)?;
    match widths.len() {
        3 => {
            let duration = widths.pop().unwrap_or(110.0);
            let wave = widths.pop().unwrap_or(610.0);
            let name = widths.pop().unwrap_or(380.0);
            Ok([name, (wave - 180.0).max(180.0), duration, 180.0])
        }
        4 => Ok([widths[0], widths[1], widths[2], widths[3].max(140.0)]),
        _ => Ok([380.0, 430.0, 110.0, 180.0]),
    }
}
impl Preferences {
    fn path() -> Result<PathBuf, String> {
        Ok(sound_library_core::storage::paths()?
            .data_directory
            .join("native-ui-preferences.json"))
    }
    pub fn load() -> Self {
        if std::env::var_os("SOUND_LIBRARY_NATIVE_SNAPSHOT").is_some() {
            return Self {
                light: std::env::args().any(|a| a == "--light"),
                grid: std::env::args().any(|a| a == "--grid"),
                volume: 0.0,
                ..Self::default()
            };
        }
        Self::path()
            .ok()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Self>(&b).ok())
            .map(|mut p| {
                p.volume = p.volume.clamp(0.0, 1.0);
                p.sidebar_width = p.sidebar_width.clamp(200.0, 500.0);
                p.search_history.truncate(30);
                p
            })
            .unwrap_or_default()
    }
    pub fn save(&self) -> Result<(), String> {
        if std::env::var_os("SOUND_LIBRARY_NATIVE_SNAPSHOT").is_some() {
            return Ok(());
        }
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temporary = path.with_extension("json.tmp");
        fs::write(
            &temporary,
            serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        fs::rename(temporary, path).map_err(|e| e.to_string())
    }
    pub fn remember(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        self.search_history.retain(|q| q != query);
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(30);
    }
}

#[cfg(test)]
mod tests {
    use super::Preferences;
    #[test]
    fn history_is_bounded_unique_most_recent_first_and_survives_serialization() {
        let mut prefs = Preferences::default();
        for index in 0..40 {
            prefs.remember(&format!("音效 {index}"));
        }
        prefs.remember("  音效 12  ");
        prefs.remember(" ");
        assert_eq!(prefs.search_history.len(), 30);
        assert_eq!(prefs.search_history[0], "音效 12");
        assert_eq!(
            prefs
                .search_history
                .iter()
                .filter(|q| q.as_str() == "音效 12")
                .count(),
            1
        );
        let restored: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
        assert_eq!(restored.search_history, prefs.search_history);
        let legacy: Preferences = serde_json::from_str("{\"volume\":0.5}").unwrap();
        assert!(legacy.search_history.is_empty());
    }

    #[test]
    fn legacy_three_column_preferences_gain_a_tag_column_without_losing_other_settings() {
        let legacy: Preferences = serde_json::from_str(
            r#"{"column_widths":[380.0,610.0,110.0],"grid":true,"global_search":false,"volume":0.5}"#,
        )
        .unwrap();
        assert_eq!(legacy.column_widths, [380.0, 430.0, 110.0, 180.0]);
        assert!(legacy.grid);
        assert_eq!(legacy.volume, 0.5);
        assert!(
            serde_json::to_value(&legacy)
                .unwrap()
                .get("global_search")
                .is_none()
        );

        let four: Preferences =
            serde_json::from_str(r#"{"column_widths":[340.0,300.0,110.0,90.0]}"#).unwrap();
        assert_eq!(four.column_widths, [340.0, 300.0, 110.0, 140.0]);
    }
}
