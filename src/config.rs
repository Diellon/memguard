//! Settings in %APPDATA%\MemGuard\config.json. Missing keys take their defaults, so old
//! files keep working; a broken file is set aside, never silently overwritten.

use crate::policy::Thresholds;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Trim background apps when available memory is critical (never under a fullscreen
    /// game or on battery).
    pub auto_purge: bool,
    /// With `auto_purge`, also purge a big cache under commit pressure. Cached pages are
    /// available already, so this gains nothing in our measurements: off by default.
    pub auto_purge_cache: bool,
    /// Trim background apps once when a fullscreen app (a game) takes over.
    pub trim_on_game_start: bool,
    pub clean_on_game_exit: bool,
    pub clean_on_lock: bool,
    pub clean_on_idle: bool,
    /// Balloons for finished manual actions. Failures and warnings always show.
    pub notifications: bool,
    pub timer_resolution: bool,
    /// Runs "Trim background apps", e.g. "Ctrl+Alt+Shift+M". Empty turns it off.
    pub hotkey: String,
    /// Executable names a trim must never touch, e.g. "game.exe".
    pub skip_processes: Vec<String>,
    pub thresholds: Thresholds,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_purge: true,
            auto_purge_cache: false,
            trim_on_game_start: true,
            clean_on_game_exit: false,
            clean_on_lock: false,
            clean_on_idle: false,
            notifications: true,
            timer_resolution: false,
            hotkey: "Ctrl+Alt+Shift+M".into(),
            skip_processes: Vec::new(),
            thresholds: Thresholds::default(),
        }
    }
}

impl Config {
    /// Parses and clamps every threshold into a range that can't misbehave (e.g. a
    /// critical level of 100% would trim nonstop).
    pub fn from_json(s: &str) -> Result<Self, String> {
        // Notepad and PowerShell can save UTF-8 with a byte-order mark; JSON has none.
        let s = s.trim_start_matches('\u{feff}');
        let mut c: Config = serde_json::from_str(s).map_err(|e| e.to_string())?;
        let t = &mut c.thresholds;
        t.critical_available_pct = t.critical_available_pct.min(20);
        t.free_low_pct = t.free_low_pct.clamp(0.0, 10.0);
        t.standby_big_pct = t.standby_big_pct.min(100);
        t.commit_pressure_pct = t.commit_pressure_pct.min(100);
        t.commit_warn_pct = t.commit_warn_pct.clamp(50, 100);
        Ok(c)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("plain data always serializes")
    }
}

/// The settings on disk, or `fallback` when there are none or they are unusable (then with
/// an error to show).
pub fn load(path: &Path, fallback: Config) -> (Config, Option<String>) {
    let error = match std::fs::read(path) {
        Ok(bytes) => match std::str::from_utf8(&bytes)
            .map_err(|_| "the file is not UTF-8 text".to_string())
            .and_then(Config::from_json)
        {
            Ok(c) => return (c, None),
            Err(e) => {
                // Keep the user's edits: move the broken file aside before a save replaces it.
                let bad = backup_path(path);
                match std::fs::rename(path, &bad) {
                    Ok(()) => format!("{e}. Kept that file as {}.", bad.display()),
                    Err(_) => e,
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (fallback, None),
        Err(e) => e.to_string(),
    };
    (fallback, Some(error))
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bad")
}

/// Write-then-rename, so a crash mid-save never leaves a half-written file.
pub fn save(path: &Path, c: &Config) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, c.to_json())?;
    std::fs::rename(tmp, path)
}

/// Win32 MOD_* bits.
pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

/// "Ctrl+Alt+Shift+M" -> (MOD_* bits, virtual-key code). Needs at least one modifier, so
/// a hotkey can never swallow plain typing. Keys: A-Z, 0-9, F1-F24.
pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0;
    let mut vk = None;
    for part in s.split('+').map(str::trim) {
        let upper = part.to_ascii_uppercase();
        let m = match upper.as_str() {
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            "WIN" => MOD_WIN,
            _ => 0,
        };
        if m != 0 {
            mods |= m;
            continue;
        }
        if vk.is_some() {
            return None; // two keys
        }
        let b = upper.as_bytes();
        vk = match b {
            [c] if c.is_ascii_alphanumeric() => Some(*c as u32),
            [b'F', n @ ..] => {
                let n: u32 = std::str::from_utf8(n).ok()?.parse().ok()?;
                (1..=24).contains(&n).then_some(0x70 + n - 1)
            }
            _ => None,
        };
        vk?;
    }
    (mods != 0).then_some((mods, vk?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_take_defaults_and_unknown_keys_are_ignored() {
        let c = Config::from_json(r#"{"auto_purge": false, "future_key": 1}"#).unwrap();
        assert!(!c.auto_purge);
        assert!(c.trim_on_game_start);
        assert_eq!(c.thresholds, Thresholds::default());
        let t = Config::from_json(r#"{"thresholds": {"commit_warn_pct": 80}}"#).unwrap();
        assert_eq!(t.thresholds.commit_warn_pct, 80);
        assert_eq!(t.thresholds.critical_available_pct, 6);
        let bom = Config::from_json("\u{feff}{\"auto_purge\": false}").unwrap();
        assert!(!bom.auto_purge, "UTF-8 with a byte-order mark");
    }

    #[test]
    fn thresholds_are_clamped() {
        let c = Config::from_json(
            r#"{"thresholds": {"critical_available_pct": 100, "free_low_pct": -1,
                "standby_big_pct": 500, "commit_pressure_pct": 101, "commit_warn_pct": 0}}"#,
        )
        .unwrap();
        let t = c.thresholds;
        assert_eq!(t.critical_available_pct, 20);
        assert_eq!(t.free_low_pct, 0.0);
        assert_eq!(t.standby_big_pct, 100);
        assert_eq!(t.commit_pressure_pct, 100);
        assert_eq!(t.commit_warn_pct, 50);
        assert_eq!(
            Config::from_json("{}").unwrap(),
            Config::default(),
            "defaults are in range"
        );
    }

    #[test]
    fn round_trips() {
        let c = Config {
            skip_processes: vec!["game.exe".into()],
            hotkey: String::new(),
            ..Config::default()
        };
        assert_eq!(Config::from_json(&c.to_json()).unwrap(), c);
    }

    #[test]
    fn broken_file_is_set_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("memguard-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        let current = Config {
            skip_processes: vec!["game.exe".into()],
            ..Config::default()
        };
        let missing = load(&path, current.clone());
        assert_eq!(missing, (current.clone(), None), "missing file");

        // Bad JSON, and text saved in a legacy code page (0xEB is e-diaeresis in 1252).
        for broken in [
            &b"{ not json"[..],
            b"{\"skip_processes\": [\"loj\xEB.exe\"]}",
        ] {
            std::fs::write(&path, broken).unwrap();
            let (c, err) = load(&path, current.clone());
            assert_eq!(c, current, "the settings in use stay");
            assert!(err.unwrap().contains("config.json.bad"));
            assert_eq!(std::fs::read(backup_path(&path)).unwrap(), broken);
        }

        let custom = Config {
            clean_on_lock: true,
            ..Config::default()
        };
        save(&path, &custom).unwrap();
        assert_eq!(load(&path, Config::default()), (custom, None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hotkeys_parse_and_bad_ones_are_rejected() {
        assert_eq!(
            parse_hotkey("Ctrl+Alt+Shift+M"),
            Some((MOD_CONTROL | MOD_ALT | MOD_SHIFT, b'M' as u32))
        );
        assert_eq!(parse_hotkey("win + f12"), Some((MOD_WIN, 0x7B)));
        assert_eq!(parse_hotkey("Ctrl+1"), Some((MOD_CONTROL, b'1' as u32)));
        assert_eq!(parse_hotkey("Ctrl+F1"), Some((MOD_CONTROL, 0x70)));
        for bad in [
            "",
            "M",
            "Ctrl",
            "Ctrl+F25",
            "Ctrl+F0",
            "Ctrl+A+B",
            "Ctrl+Space",
            "Ctrl+é",
        ] {
            assert_eq!(parse_hotkey(bad), None, "{bad:?}");
        }
    }
}
