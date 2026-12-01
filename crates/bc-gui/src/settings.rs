//! Choices remembered between runs, stored as JSON in the per-user config folder:
//! `%APPDATA%\Bitflare` on Windows, `~/Library/Application Support/Bitflare` on macOS and
//! `$XDG_CONFIG_HOME/bitflare` (or `~/.config/bitflare`) elsewhere.
//!
//! A missing or unreadable file simply gives the defaults; settings are a convenience.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Label of the last selected drive, such as `F:`.
    pub drive: Option<String>,
    pub fs_index: i32,
    pub verify: bool,
    pub finalize: bool,
    pub audio_gap_index: i32,
    pub audio_cd_index: i32,
    pub rip_folder: Option<PathBuf>,
    pub rip_format_index: i32,
    pub rip_mode_index: i32,
    pub rip_offset: String,
    pub rip_accuraterip: bool,
    pub copy_verify: bool,
    pub copy_offset: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            drive: None,
            fs_index: 0,
            verify: true,
            finalize: true,
            audio_gap_index: 0,
            audio_cd_index: 0,
            rip_folder: None,
            rip_format_index: 0,
            rip_mode_index: 0,
            rip_offset: "0".into(),
            rip_accuraterip: true,
            copy_verify: true,
            copy_offset: "0".into(),
        }
    }
}

fn config_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        var("APPDATA").map(|d| d.join("Bitflare"))
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support/Bitflare"))
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config"))).map(|d| d.join("bitflare"))
    }
}

fn path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.json"))
}

impl Settings {
    pub fn from_json(v: &Value) -> Settings {
        let d = Settings::default();
        let int = |k: &str, def: i32| v.get(k).and_then(Value::as_i64).map(|n| n as i32).unwrap_or(def);
        let boolean = |k: &str, def: bool| v.get(k).and_then(Value::as_bool).unwrap_or(def);
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Settings {
            drive: text("drive"),
            fs_index: int("fs_index", d.fs_index),
            verify: boolean("verify", d.verify),
            finalize: boolean("finalize", d.finalize),
            audio_gap_index: int("audio_gap_index", d.audio_gap_index),
            audio_cd_index: int("audio_cd_index", d.audio_cd_index),
            rip_folder: text("rip_folder").map(PathBuf::from),
            rip_format_index: int("rip_format_index", d.rip_format_index),
            rip_mode_index: int("rip_mode_index", d.rip_mode_index),
            rip_offset: text("rip_offset").unwrap_or(d.rip_offset),
            rip_accuraterip: boolean("rip_accuraterip", d.rip_accuraterip),
            copy_verify: boolean("copy_verify", d.copy_verify),
            copy_offset: text("copy_offset").unwrap_or(d.copy_offset),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(d) = &self.drive {
            m.insert("drive".into(), json!(d));
        }
        if let Some(f) = &self.rip_folder {
            m.insert("rip_folder".into(), json!(f.to_string_lossy()));
        }
        for (k, v) in [
            ("fs_index", json!(self.fs_index)),
            ("verify", json!(self.verify)),
            ("finalize", json!(self.finalize)),
            ("audio_gap_index", json!(self.audio_gap_index)),
            ("audio_cd_index", json!(self.audio_cd_index)),
            ("rip_format_index", json!(self.rip_format_index)),
            ("rip_mode_index", json!(self.rip_mode_index)),
            ("rip_offset", json!(self.rip_offset)),
            ("rip_accuraterip", json!(self.rip_accuraterip)),
            ("copy_verify", json!(self.copy_verify)),
            ("copy_offset", json!(self.copy_offset)),
        ] {
            m.insert(k.into(), v);
        }
        Value::Object(m)
    }

    pub fn load() -> Settings {
        path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| Settings::from_json(&v))
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(p) = path() else { return Ok(()) };
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&self.to_json()).map_err(std::io::Error::other)?;
        // Write then rename, so a crash never leaves a half-written file.
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let s = Settings {
            drive: Some("F:".into()),
            fs_index: 1,
            verify: false,
            rip_folder: Some(PathBuf::from("D:/Music")),
            rip_offset: "6".into(),
            ..Default::default()
        };
        assert_eq!(Settings::from_json(&s.to_json()), s);
        // Unknown or missing keys and wrong types fall back to defaults.
        let partial = Settings::from_json(&json!({"verify": "yes", "fs_index": 1, "extra": 5}));
        assert_eq!(partial, Settings { fs_index: 1, ..Default::default() });
    }
}
