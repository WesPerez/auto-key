use anyhow::{bail, Context, Result};
#[cfg(test)]
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use windows::core::PCWSTR;

use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};

pub const KEY_SLOT_COUNT: usize = 20;
pub const MIN_DELAY_MS: u32 = 20;
pub const MAX_DELAY_MS: u32 = 3_600_000;
pub const MAX_COMBO_KEYS: usize = 8;
const DEFAULT_RAPID_INTERVAL_MS: u32 = 20;
pub const DEFAULT_CONFIG_NAME: &str = "默认";
const DEFAULT_WINDOW_WIDTH: f32 = 1260.0;
pub const MIN_WINDOW_WIDTH: f32 = 880.0;
pub const MIN_WINDOW_HEIGHT: f32 = 470.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyConfig {
    pub combo_enabled: bool,
    pub rapid_fire: bool,
    #[serde(alias = "IsEnabled")]
    pub enabled: bool,
    #[serde(alias = "KeyCode")]
    pub vk_code: u16,
    #[serde(alias = "KeyName")]
    pub key_name: String,
    #[serde(alias = "Delay")]
    pub base_delay: u32,
    #[serde(alias = "RandomDelay")]
    pub random_range: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub combo_prefix: Vec<u16>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub combo_min_interval_ms: BTreeMap<u16, u32>,
}

impl Default for KeyConfig {
    fn default() -> Self {
        Self {
            // Older profiles applied every configured combo.
            combo_enabled: true,
            rapid_fire: false,
            enabled: false,
            vk_code: 0,
            key_name: "未设置".to_owned(),
            base_delay: 1000,
            random_range: 100,
            combo_prefix: Vec::new(),
            combo_min_interval_ms: BTreeMap::new(),
        }
    }
}

impl KeyConfig {
    pub fn active_combo_prefix(&self) -> &[u16] {
        if self.combo_enabled {
            &self.combo_prefix
        } else {
            &[]
        }
    }

    pub fn sanitize_combo(&mut self) {
        if self.vk_code == 0 {
            self.combo_prefix.clear();
            self.combo_min_interval_ms.clear();
            return;
        }
        let mut seen = [false; 256];
        let mut count = 0;
        self.combo_prefix.retain(|&key| {
            if key == self.vk_code
                || !supported_combo_key(key)
                || count == MAX_COMBO_KEYS
                || std::mem::replace(&mut seen[usize::from(key)], true)
            {
                return false;
            }
            count += 1;
            true
        });
        if self.combo_prefix.is_empty() {
            self.combo_min_interval_ms.clear();
        } else {
            self.combo_min_interval_ms.retain(|&key, interval| {
                *interval = (*interval).min(MAX_DELAY_MS);
                *interval > 0 && (key == self.vk_code || self.combo_prefix.contains(&key))
            });
        }
    }
}

pub fn supported_combo_key(key: u16) -> bool {
    matches!(key,
        0x08 | 0x09 | 0x0D | 0x1B | 0x20..=0x28 | 0x2D | 0x2E |
        0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F | 0x70..=0x87 |
        0xBA..=0xC0 | 0xDB..=0xDF | 0xE2)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub image_monitor: crate::monitor::Settings,
    // Read old profile tasks only for migration. New task edits live in tasks.json.
    #[serde(skip_serializing_if = "crate::workflow::TaskBook::is_empty")]
    pub workflow: crate::workflow::TaskBook,
    #[serde(alias = "Keys")]
    pub keys: Vec<KeyConfig>,
    #[serde(alias = "IndependentLoop")]
    pub independent_loop: bool,
    #[serde(alias = "GlobalRandomDelay")]
    pub global_random_delay: u32,
    pub rapid_interval_ms: u32,
    pub max_loops: i32,
    #[serde(
        alias = "anti_pattern_level",
        alias = "AntiPatternLevel",
        rename = "timing_variation_level"
    )]
    pub timing_variation_level: u8,
}

impl Default for Config {
    fn default() -> Self {
        let mut keys = vec![KeyConfig::default(); KEY_SLOT_COUNT];
        for key in keys.iter_mut().take(4) {
            key.enabled = true;
        }

        Self {
            keys,
            image_monitor: Default::default(),
            workflow: Default::default(),
            independent_loop: true,
            global_random_delay: 100,
            rapid_interval_ms: DEFAULT_RAPID_INTERVAL_MS,
            max_loops: -1,
            timing_variation_level: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPreferences {
    pub overlay_visible: bool,
    /// Physical desktop coordinates of the independent status window.
    pub overlay_position: Option<[i32; 2]>,
    #[serde(alias = "SelectedConfig")]
    pub selected_config: String,
    #[serde(deserialize_with = "deserialize_window_position")]
    pub window_x: f32,
    #[serde(deserialize_with = "deserialize_window_position")]
    pub window_y: f32,
    pub window_width: f32,
    pub window_height: f32,
}

fn deserialize_window_position<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<f32, D::Error> {
    // Unset coordinates serialize as JSON null; loading them must not discard
    // the selected profile and all other preferences on the next startup.
    Ok(Option::<f32>::deserialize(deserializer)?.unwrap_or(f32::NAN))
}

impl PartialEq for AppPreferences {
    fn eq(&self, other: &Self) -> bool {
        let same_position = |a: f32, b: f32| a == b || (a.is_nan() && b.is_nan());
        self.selected_config == other.selected_config
            && self.overlay_visible == other.overlay_visible
            && self.overlay_position == other.overlay_position
            && same_position(self.window_x, other.window_x)
            && same_position(self.window_y, other.window_y)
            && self.window_width == other.window_width
            && self.window_height == other.window_height
    }
}

impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            selected_config: DEFAULT_CONFIG_NAME.to_owned(),
            overlay_visible: false,
            overlay_position: None,
            window_x: f32::NAN,
            window_y: f32::NAN,
            window_width: DEFAULT_WINDOW_WIDTH,
            window_height: 700.0,
        }
    }
}

impl AppPreferences {
    pub fn sanitize(&mut self) {
        self.selected_config = sanitize_config_name(&self.selected_config);
        if !self.window_x.is_finite() {
            self.window_x = f32::NAN;
        }
        if !self.window_y.is_finite() {
            self.window_y = f32::NAN;
        }
        if !self.window_width.is_finite() {
            self.window_width = DEFAULT_WINDOW_WIDTH;
        }
        if !self.window_height.is_finite() {
            self.window_height = 700.0;
        }
        self.window_width = self.window_width.clamp(MIN_WINDOW_WIDTH, 7680.0);
        self.window_height = self.window_height.clamp(MIN_WINDOW_HEIGHT, 4320.0);
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
struct LegacyConfig {
    #[serde(rename = "Keys")]
    keys: Vec<KeyConfig>,
    #[serde(rename = "IndependentLoop")]
    independent_loop: bool,
    #[serde(rename = "GlobalRandomDelay")]
    global_random_delay: u32,
    #[serde(rename = "LoopMode")]
    loop_mode: String,
    #[serde(rename = "AntiPatternLevel")]
    timing_variation_level: u8,
}

impl Default for LegacyConfig {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            independent_loop: true,
            global_random_delay: 100,
            loop_mode: "循环到手动停止".to_owned(),
            timing_variation_level: 2,
        }
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        self.image_monitor.sanitize();
        self.keys.truncate(KEY_SLOT_COUNT);
        while self.keys.len() < KEY_SLOT_COUNT {
            self.keys.push(KeyConfig::default());
        }

        for key in &mut self.keys {
            key.key_name = key.key_name.trim().chars().take(24).collect();
            if key.key_name.is_empty() {
                key.key_name = "未设置".to_owned();
            }
            if !(1..=254).contains(&key.vk_code) {
                key.vk_code = 0;
            }
            key.base_delay = key.base_delay.clamp(MIN_DELAY_MS, MAX_DELAY_MS);
            key.random_range = key.random_range.min(MAX_DELAY_MS);
            key.sanitize_combo();
        }

        self.global_random_delay = self.global_random_delay.min(MAX_DELAY_MS);
        self.rapid_interval_ms = self.rapid_interval_ms.clamp(MIN_DELAY_MS, MAX_DELAY_MS);
        self.max_loops = self.max_loops.clamp(-1, 1_000_000);
        self.timing_variation_level = self.timing_variation_level.min(2);
    }

    pub fn validation_error(&self) -> Option<String> {
        if !self
            .keys
            .iter()
            .any(|key| key.enabled && (1..=254).contains(&key.vk_code))
            && !self.image_monitor.has_targets()
        {
            return Some("请设置并启用按键或监控图片".to_owned());
        }

        None
    }
}

pub fn initialize_store() -> Result<()> {
    fs::create_dir_all(config_directory())?;
    let migration_marker = app_directory().join("legacy-migration-v1.json");
    if !migration_marker.try_exists()? {
        migrate_previous_rust_store()?;
        migrate_old_csharp_configs()?;
        migrate_old_app_state()?;
        write_json_atomic(&migration_marker, &true)?;
    }

    let default_path = named_config_path(DEFAULT_CONFIG_NAME);
    if !default_path.exists() {
        let previous_single = app_directory().join(&crate::obfstr!("config.json"));
        let initial = if previous_single.exists() {
            read_config_file(&previous_single).unwrap_or_default()
        } else {
            Config::default()
        };
        write_json_atomic(&default_path, &initial)?;
    }
    Ok(())
}

pub fn load_preferences() -> AppPreferences {
    let path = preferences_path();
    let mut preferences: AppPreferences = match read_json(&path) {
        Ok(preferences) => preferences,
        Err(error) => {
            if path.exists() {
                crate::logging::log_error("load_preferences", &error);
            }
            AppPreferences::default()
        }
    };
    preferences.sanitize();
    preferences
}

pub fn save_preferences(preferences: &AppPreferences) -> Result<()> {
    let mut preferences = preferences.clone();
    preferences.sanitize();
    let path = preferences_path();
    if path.try_exists()? && read_json::<AppPreferences>(&path).is_err() {
        let backup = path.with_extension(format!("invalid-{}.bak", fastrand::u64(..)));
        fs::copy(&path, &backup).context("无法备份损坏的窗口偏好")?;
        crate::logging::log_event(
            "preferences_recovery",
            &format!("saved {}", backup.display()),
        );
    }
    write_json_atomic(&path, &preferences)
}

pub fn list_config_names() -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    names.insert(DEFAULT_CONFIG_NAME.to_owned());

    for entry in fs::read_dir(config_directory())? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("json") {
            if let Some(name) = path.file_stem().and_then(|value| value.to_str()) {
                names.insert(name.to_owned());
            }
        }
    }

    let mut result: Vec<String> = names.into_iter().collect();
    result.sort_by_key(|name| (name != DEFAULT_CONFIG_NAME, name.to_lowercase()));
    Ok(result)
}

pub fn load_named_config(name: &str) -> Result<Config> {
    let name = sanitize_config_name(name);
    let path = named_config_path(&name);
    if !path.exists() {
        bail!("配置 [{name}] 不存在");
    }
    read_config_file(&path)
}

#[cfg(test)]
pub fn save_named_config(name: &str, config: &Arc<RwLock<Config>>) -> Result<String> {
    let snapshot = {
        let mut config = config.write();
        config.sanitize();
        config.clone()
    };
    save_config_snapshot(name, &snapshot, true)
}

pub fn save_config_snapshot(name: &str, config: &Config, explicit_save: bool) -> Result<String> {
    let name = existing_config_name(name).unwrap_or_else(|_| sanitize_config_name(name));
    let path = named_config_path(&name);
    if path.try_exists()? && read_config_file(&path).is_err() {
        // Preserve damaged profiles on startup and during background saving.
        if !explicit_save {
            bail!("原配置无法读取，请另存为其他名称以保留原文件");
        }
        let backup = path.with_extension(format!("invalid-{}.bak", fastrand::u64(..)));
        fs::copy(&path, &backup).context("无法备份损坏的按键配置")?;
        crate::logging::log_event("profile_recovery", &format!("saved {}", backup.display()));
    }
    let mut snapshot = config.clone();
    snapshot.sanitize();
    write_json_atomic(&named_config_path(&name), &snapshot)?;
    Ok(name)
}

pub fn delete_named_config(name: &str) -> Result<()> {
    let name = existing_config_name(name)?;
    if name == DEFAULT_CONFIG_NAME {
        bail!("默认配置不能删除");
    }

    let path = named_config_path(&name);
    if !path.exists() {
        bail!("配置 [{name}] 不存在");
    }
    fs::remove_file(&path).with_context(|| format!("无法删除 {}", path.display()))
}

pub fn existing_config_name(name: &str) -> Result<String> {
    let name = sanitize_config_name(name);
    let path = named_config_path(&name);
    // Read the final Windows path to preserve the stored spelling of a profile.
    let file =
        fs::canonicalize(&path).with_context(|| format!("配置 [{name}] 不存在或无法访问"))?;
    file.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)
        .context("配置文件名称无效")
}

pub fn sanitize_config_name(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for character in name.trim().chars().take(64) {
        if character.is_control() || r#"<>:"/\|?*"#.contains(character) {
            result.push('_');
        } else {
            result.push(character);
        }
    }
    let result = result.trim_end_matches([' ', '.']).to_owned();
    if result.is_empty() || result == "." || result == ".." {
        DEFAULT_CONFIG_NAME.to_owned()
    } else {
        let device_name = result
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let reserved = matches!(
            device_name.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        if reserved {
            format!("_{result}")
        } else {
            result
        }
    }
}

pub fn app_directory() -> PathBuf {
    app_data_directory().join(&crate::obfstr!("AutoKey-Rust"))
}

pub fn config_directory() -> PathBuf {
    app_directory().join(&crate::obfstr!("configs"))
}

pub fn preferences_path() -> PathBuf {
    app_directory().join(&crate::obfstr!("app-state.json"))
}

fn app_data_directory() -> PathBuf {
    std::env::var_os("AUTOKEY_APPDATA_ROOT")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn named_config_path(name: &str) -> PathBuf {
    config_directory().join(format!("{}.json", sanitize_config_name(name)))
}

fn previous_rust_app_directory() -> PathBuf {
    app_data_directory().join(&crate::obfstr!("KeyScheduler"))
}

fn read_config_file(path: &Path) -> Result<Config> {
    let content =
        fs::read_to_string(path).with_context(|| format!("无法读取 {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&content)
        .with_context(|| format!("配置文件格式无效: {}", path.display()))?;

    let mut config = if value.get("Keys").is_some() {
        let legacy: LegacyConfig = serde_json::from_value(value)?;
        Config {
            workflow: Default::default(),
            image_monitor: Default::default(),
            keys: legacy.keys,
            independent_loop: legacy.independent_loop,
            global_random_delay: legacy.global_random_delay,
            rapid_interval_ms: DEFAULT_RAPID_INTERVAL_MS,
            max_loops: parse_legacy_loop_mode(&legacy.loop_mode),
            timing_variation_level: legacy.timing_variation_level,
        }
    } else {
        serde_json::from_value(value)?
    };
    config.sanitize();
    Ok(config)
}

fn parse_legacy_loop_mode(value: &str) -> i32 {
    if value.contains("手动停止") {
        return -1;
    }
    value
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(-1)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let content =
        fs::read_to_string(path).with_context(|| format!("无法读取 {}", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("JSON 格式无效: {}", path.display()))
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let content = serde_json::to_vec_pretty(value)?;
    let temp_path = path.with_extension(format!("{}.tmp", fastrand::u64(..)));
    let written = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| format!("无法创建临时文件 {}", temp_path.display()))?;
        if let Err(error) = file.write_all(&content).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&temp_path);
            return Err(error.into());
        }
        Ok(())
    })();
    written?;

    let temp_wide: Vec<u16> = temp_path.as_os_str().encode_wide().chain(Some(0)).collect();
    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Both UTF-16 buffers are NUL-terminated and valid for the call.
    let result = unsafe {
        MoveFileExW(
            PCWSTR(temp_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| format!("无法写入 {}", path.display()));
    }
    Ok(())
}

fn migrate_previous_rust_store() -> Result<()> {
    let old_directory = previous_rust_app_directory();
    if !old_directory.exists() || old_directory == app_directory() {
        return Ok(());
    }

    let old_configs = old_directory.join(&crate::obfstr!("configs"));
    if old_configs.exists() {
        for entry in fs::read_dir(old_configs)? {
            let entry = entry?;
            let source = entry.path();
            if source.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(name) = source.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            let destination = named_config_path(name);
            if destination.exists() {
                continue;
            }
            if let Ok(config) = read_config_file(&source) {
                write_json_atomic(&destination, &config)?;
            }
        }
    }

    let old_single_config = old_directory.join(&crate::obfstr!("config.json"));
    let default_path = named_config_path(DEFAULT_CONFIG_NAME);
    if !default_path.exists() && old_single_config.exists() {
        if let Ok(config) = read_config_file(&old_single_config) {
            write_json_atomic(&default_path, &config)?;
        }
    }

    let old_preferences = old_directory.join(&crate::obfstr!("app-state.json"));
    let new_preferences = preferences_path();
    if !new_preferences.exists() && old_preferences.exists() {
        let mut preferences: AppPreferences = read_json(&old_preferences).unwrap_or_default();
        preferences.sanitize();
        write_json_atomic(&new_preferences, &preferences)?;
    }

    Ok(())
}

fn migrate_old_csharp_configs() -> Result<()> {
    let old_directory = app_data_directory()
        .join(&crate::obfstr!("AutoKey"))
        .join(&crate::obfstr!("configs"));
    if !old_directory.exists() {
        return Ok(());
    }

    for entry in fs::read_dir(old_directory)? {
        let entry = entry?;
        let source = entry.path();
        if source.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = source.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let destination = named_config_path(name);
        if destination.exists() {
            continue;
        }
        if let Ok(config) = read_config_file(&source) {
            write_json_atomic(&destination, &config)?;
        }
    }
    Ok(())
}

fn migrate_old_app_state() -> Result<()> {
    let destination = preferences_path();
    if destination.exists() {
        return Ok(());
    }

    let old_directory = app_data_directory().join(&crate::obfstr!("AutoKey"));
    if !old_directory.exists() {
        return Ok(());
    }

    let old_state = old_directory.join(&crate::obfstr!("app-state.json"));
    let mut preferences: AppPreferences = read_json(&old_state).unwrap_or_default();
    preferences.sanitize();

    let old_config = old_directory
        .join(&crate::obfstr!("configs"))
        .join(format!("{}.json", preferences.selected_config));
    if let Ok(content) = fs::read_to_string(old_config) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(width) = value.get("WindowWidth").and_then(serde_json::Value::as_f64) {
                preferences.window_width = width as f32;
            }
            if let Some(height) = value
                .get("WindowHeight")
                .and_then(serde_json::Value::as_f64)
            {
                preferences.window_height = height as f32;
            }
            preferences.sanitize();
        }
    }

    write_json_atomic(&destination, &preferences)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_window_position_does_not_trigger_perpetual_autosaves() {
        let preferences = AppPreferences::default();
        assert_eq!(preferences, preferences.clone());
        let mut moved = preferences.clone();
        moved.window_x = 100.0;
        assert_ne!(preferences, moved);
    }

    #[test]
    fn hidden_startup_preferences_round_trip_with_unset_position() {
        let preferences = AppPreferences {
            selected_config: "second".to_owned(),
            ..AppPreferences::default()
        };
        let json = serde_json::to_string(&preferences).unwrap();
        let restored: AppPreferences = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, preferences);
        assert_eq!(restored.selected_config, "second");
    }

    #[test]
    fn overlay_preferences_round_trip_independently_of_main_window_and_profile() {
        let old: AppPreferences = serde_json::from_str(r#"{"selected_config":"second"}"#).unwrap();
        assert!(!old.overlay_visible);
        assert_eq!(old.overlay_position, None);
        for shown in [true, false] {
            let preferences = AppPreferences {
                overlay_visible: shown,
                overlay_position: Some([-1600, 220]),
                ..old.clone()
            };
            let restored: AppPreferences =
                serde_json::from_str(&serde_json::to_string(&preferences).unwrap()).unwrap();
            assert_eq!(restored, preferences);
            assert_eq!(restored.selected_config, "second");
            assert!(restored.window_x.is_nan());
        }
    }

    #[test]
    fn sanitizes_invalid_values_without_disabling_rows() {
        let mut config = Config {
            image_monitor: Default::default(),
            workflow: Default::default(),
            keys: vec![KeyConfig {
                combo_enabled: true,
                rapid_fire: false,
                enabled: true,
                vk_code: 0,
                key_name: "  ".to_owned(),
                base_delay: 1,
                random_range: u32::MAX,
                combo_prefix: vec![0x41],
                combo_min_interval_ms: BTreeMap::from([(0x41, 20_000)]),
            }],
            global_random_delay: u32::MAX,
            rapid_interval_ms: u32::MAX,
            max_loops: i32::MAX,
            timing_variation_level: 9,
            independent_loop: true,
        };

        config.sanitize();

        assert_eq!(config.keys.len(), KEY_SLOT_COUNT);
        assert!(config.keys[0].enabled);
        assert_eq!(config.keys[0].base_delay, MIN_DELAY_MS);
        assert_eq!(config.keys[0].random_range, MAX_DELAY_MS);
        assert_eq!(config.rapid_interval_ms, MAX_DELAY_MS);
        assert!(config.keys[0].combo_prefix.is_empty());
        assert!(config.keys[0].combo_min_interval_ms.is_empty());
        assert_eq!(config.timing_variation_level, 2);
        assert_eq!(config.max_loops, 1_000_000);
        assert!(config.validation_error().is_some());
    }

    #[test]
    fn one_configured_trigger_can_start_with_the_remaining_default_rows_empty() {
        let mut config = Config::default();
        assert!(config.validation_error().is_some());
        config.keys[0].vk_code = b'S'.into();
        config.keys[0].combo_prefix = vec![65, 68, 71];
        assert!(config.validation_error().is_none());
        config.keys[0].enabled = false;
        assert!(config.validation_error().is_some());
    }

    #[test]
    fn old_twelve_slot_profiles_expand_and_the_new_slots_round_trip() {
        let mut original = Config {
            keys: vec![KeyConfig::default(); 12],
            ..Config::default()
        };
        original.keys[11] = KeyConfig {
            combo_enabled: true,
            rapid_fire: false,
            enabled: true,
            vk_code: 0x7B,
            key_name: "F12".to_owned(),
            base_delay: 2350,
            random_range: 123,
            combo_prefix: vec![],
            combo_min_interval_ms: BTreeMap::new(),
        };
        let mut old_file = serde_json::to_value(&original).unwrap();
        let fields = old_file.as_object_mut().unwrap();
        fields.remove("rapid_interval_ms");
        for key in old_file["keys"].as_array_mut().unwrap() {
            key.as_object_mut().unwrap().remove("rapid_fire");
        }
        let mut expanded: Config = serde_json::from_value(old_file).unwrap();
        expanded.sanitize();

        assert_eq!(expanded.keys.len(), 20);
        assert_eq!(expanded.rapid_interval_ms, DEFAULT_RAPID_INTERVAL_MS);
        assert_eq!(&expanded.keys[..12], original.keys.as_slice());
        assert!(expanded.keys[12..]
            .iter()
            .all(|slot| *slot == KeyConfig::default()));

        expanded.keys[19] = KeyConfig {
            combo_enabled: true,
            rapid_fire: true,
            enabled: true,
            vk_code: 0x87,
            key_name: "F24".to_owned(),
            base_delay: 3500,
            random_range: 55,
            combo_prefix: vec![0x41, 0x44, 0x47],
            combo_min_interval_ms: BTreeMap::from([(0x47, 20_000), (0x87, 500)]),
        };
        expanded.rapid_interval_ms = 37;
        let mut previous_file = serde_json::to_value(&expanded).unwrap();
        previous_file["keys"][19]
            .as_object_mut()
            .unwrap()
            .remove("combo_enabled");
        previous_file["combo_gap_min_ms"] = 8.into();
        previous_file["combo_gap_max_ms"] = 19.into();
        let mut restored: Config = serde_json::from_value(previous_file).unwrap();
        restored.sanitize();
        assert_eq!(restored.keys, expanded.keys);
        assert_eq!(restored.rapid_interval_ms, 37);
        assert!(restored.validation_error().is_none());
        restored.keys[19].combo_enabled = false;
        let paused: Config =
            serde_json::from_value(serde_json::to_value(&restored).unwrap()).unwrap();
        assert_eq!(paused.keys[19], restored.keys[19]);
        assert!(paused.keys[19].active_combo_prefix().is_empty());
    }

    #[test]
    fn cleans_combo_prefix_preserving_order() {
        let mut key = KeyConfig {
            vk_code: 0x53,
            combo_prefix: vec![0x41, 0x53, 0x44, 0, 0x47, 0x41, 0x11, 256, 0x87],
            combo_min_interval_ms: BTreeMap::from([
                (0x41, 0),
                (0x47, 20_000),
                (0x53, u32::MAX),
                (0x5A, 5_000),
            ]),
            ..KeyConfig::default()
        };
        key.sanitize_combo();
        assert_eq!(key.combo_prefix, [0x41, 0x44, 0x47, 0x87]);
        assert_eq!(
            key.combo_min_interval_ms,
            BTreeMap::from([(0x47, 20_000), (0x53, MAX_DELAY_MS)])
        );
    }

    #[test]
    fn parses_legacy_loop_modes() {
        assert_eq!(parse_legacy_loop_mode("循环到手动停止"), -1);
        assert_eq!(parse_legacy_loop_mode("循环10次"), 10);
    }

    #[test]
    fn sanitizes_profile_names() {
        assert_eq!(sanitize_config_name(" demo:*? "), "demo___");
        assert_eq!(sanitize_config_name("   "), DEFAULT_CONFIG_NAME);
        assert_eq!(sanitize_config_name("demo... "), "demo");
        assert_eq!(sanitize_config_name("CON"), "_CON");
        assert_eq!(sanitize_config_name("lpt1.notes"), "_lpt1.notes");
    }

    #[test]
    fn sanitizes_preferences() {
        let mut preferences = AppPreferences {
            overlay_visible: false,
            overlay_position: None,
            selected_config: " demo? ".to_owned(),
            window_x: f32::NAN,
            window_y: f32::NAN,
            window_width: f32::NAN,
            window_height: 10.0,
        };
        preferences.sanitize();
        assert_eq!(preferences.selected_config, "demo_");
        assert_eq!(preferences.window_width, DEFAULT_WINDOW_WIDTH);
        assert_eq!(preferences.window_height, MIN_WINDOW_HEIGHT);
    }
}
