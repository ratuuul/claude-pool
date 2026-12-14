use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// User-visible settings. Stored at
/// `$XDG_CONFIG_HOME/claude-pool/settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// `dark`, `light` or `system`.
    pub theme: String,
    /// `auto`, `http` or `webkit`.
    pub transport_mode: String,
    /// `sticky` keeps the account that answered last on a conversation;
    /// `balanced` spreads turns across the pool by LRU.
    pub account_selection: String,
    /// Model id from `models::catalog()`, e.g. `claude-haiku-5-5`.
    pub model: String,
    /// `low`, `medium` or `high`.
    pub effort: String,
    pub default_cooldown_minutes: i64,
    pub max_rotations_per_message: u32,
    pub context_messages_after_rotation: u32,
    /// Enables debug-level tracing (still never logs secrets or full prompts).
    pub debug_trace: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            transport_mode: "auto".into(),
            account_selection: "sticky".into(),
            model: crate::models::DEFAULT_MODEL.into(),
            effort: crate::models::DEFAULT_EFFORT.into(),
            default_cooldown_minutes: 60,
            max_rotations_per_message: 5,
            context_messages_after_rotation: 6,
            debug_trace: false,
        }
    }
}

impl Settings {
    /// Clamp values to something safe and valid. Unknown enum values fall back
    /// to defaults so a hand-edited file can never break startup.
    pub fn normalized(mut self) -> Self {
        self.theme = match self.theme.as_str() {
            "dark" | "light" | "system" => self.theme,
            _ => "dark".to_string(),
        };
        self.transport_mode = match self.transport_mode.as_str() {
            "auto" | "http" | "webkit" => self.transport_mode,
            _ => "auto".to_string(),
        };
        self.account_selection = match self.account_selection.as_str() {
            "sticky" | "balanced" => self.account_selection,
            _ => "sticky".to_string(),
        };
        if !crate::models::is_selectable(&self.model) {
            self.model = crate::models::DEFAULT_MODEL.to_string();
        }
        self.effort = crate::models::normalize_effort(&self.effort).to_string();
        self.default_cooldown_minutes = self.default_cooldown_minutes.clamp(1, 1440);
        self.max_rotations_per_message = self.max_rotations_per_message.clamp(1, 10);
        self.context_messages_after_rotation = self.context_messages_after_rotation.clamp(0, 20);
        self
    }

    pub fn cooldown_secs(&self) -> i64 {
        self.default_cooldown_minutes * 60
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("claude-pool")
}

fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn load() -> Settings {
    fs::read_to_string(settings_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
        .unwrap_or_default()
        .normalized()
}

pub fn save(settings: Settings) -> Result<Settings, String> {
    let settings = settings.normalized();
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create config dir: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Could not save settings: {e}"));
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let s = Settings::default().normalized();
        assert_eq!(s.theme, "dark");
        assert_eq!(s.transport_mode, "auto");
        assert_eq!(s.account_selection, "sticky");
        assert_eq!(s.model, "claude-haiku-5-5");
        assert_eq!(s.effort, "medium");
        assert_eq!(s.cooldown_secs(), 3600);
        assert_eq!(s.context_messages_after_rotation, 6);
    }

    #[test]
    fn clamps_and_rejects_unknown_values() {
        let s = Settings {
            theme: "neon".into(),
            transport_mode: "carrier-pigeon".into(),
            account_selection: "round-robin".into(),
            model: "claude-nope".into(),
            effort: "maximum".into(),
            default_cooldown_minutes: 99_999,
            max_rotations_per_message: 0,
            context_messages_after_rotation: 999,
            debug_trace: true,
        }
        .normalized();
        assert_eq!(s.theme, "dark");
        assert_eq!(s.transport_mode, "auto");
        assert_eq!(s.account_selection, "sticky");
        assert_eq!(s.model, "claude-haiku-5-5");
        assert_eq!(s.effort, "medium");
        assert_eq!(s.default_cooldown_minutes, 1440);
        assert_eq!(s.max_rotations_per_message, 1);
        assert_eq!(s.context_messages_after_rotation, 20);
        assert!(s.debug_trace);
    }

    #[test]
    fn pro_model_falls_back_to_default() {
        let s = Settings {
            model: "claude-opus-5-5".into(),
            ..Settings::default()
        }
        .normalized();
        assert_eq!(s.model, "claude-haiku-5-5");
    }

    #[test]
    fn serde_roundtrips_camel_case() {
        let s = Settings::default();
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("defaultCooldownMinutes"));
        assert!(json.contains("contextMessagesAfterRotation"));
        assert!(json.contains("accountSelection"));
        assert!(json.contains("\"model\""));
        assert!(json.contains("\"effort\""));
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.theme, s.theme);
    }
}
