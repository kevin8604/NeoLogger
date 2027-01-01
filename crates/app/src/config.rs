use std::env;
use std::fs;
use std::path::PathBuf;

use neolog_core::{Rgb, SessionSnapshot};
use serde::{Deserialize, Serialize};

#[cfg(test)]
thread_local! { pub static TEST_CONFIG:std::cell::RefCell<Option<PathBuf>>=const{std::cell::RefCell::new(None)}; }
pub fn config_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_CONFIG.with(|p| p.borrow().clone()) {
        return p;
    }
    if let Some(appdata) = env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("neo-log");
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("neo-log");
    }
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home).join(".config").join("neo-log");
    }
    PathBuf::from(".neo-log")
}

pub fn plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

fn ui_path() -> PathBuf {
    config_dir().join("ui.conf")
}

fn user_path() -> PathBuf {
    config_dir().join("user.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub query: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicPreset {
    pub name: String,
    pub topics: Vec<String>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserState {
    #[serde(default)]
    pub layouts: Vec<(String, crate::app::workspace_ui::Preset)>,
    #[serde(default)]
    pub recent_files: Vec<std::path::PathBuf>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub schemes: Vec<crate::annotations::Scheme>,
    #[serde(default)]
    pub find_history: Vec<String>,
    #[serde(default)]
    pub query_history: Vec<String>,
    #[serde(default)]
    pub presets: Vec<Preset>,
    #[serde(default)]
    pub topic_presets: Vec<TopicPreset>,
    #[serde(default)]
    pub mcap_favorites: Vec<crate::mcap_tree::Item>,
}

pub fn load_user() -> UserState {
    let Ok(text) = fs::read_to_string(user_path()) else {
        return UserState::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_user(state: &UserState) -> Result<(), String> {
    let path = user_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建配置目录失败: {error}"))?;
    }
    let json = serde_json::to_string_pretty(state).map_err(|error| error.to_string())?;
    fs::write(path, json).map_err(|error| format!("写入查找历史失败: {error}"))
}

/// UI preferences live in a tiny key=value file next to the session, so chrome
/// layout choices survive restarts without touching the session schema.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiPrefs {
    pub theme: Option<String>,
    pub sidebar_open: Option<bool>,
    pub sidebar_width: Option<u16>,
    pub reading: Option<String>,
    pub snapshot_layout: Option<String>,
    pub analysis_layout: Option<String>,
    pub sidebar_pinned: Option<bool>,
    pub stats_open: Option<bool>,
    pub workbench_float: Option<bool>,
    pub filter_bar_open: Option<bool>,
    pub warn_bg: Option<Rgb>,
    pub error_bg: Option<Rgb>,
    pub fatal_bg: Option<Rgb>,
    pub warn_fg: Option<Rgb>,
    pub error_fg: Option<Rgb>,
    pub fatal_fg: Option<Rgb>,
}

pub fn load_ui() -> UiPrefs {
    fs::read_to_string(ui_path())
        .map(|text| parse_ui(&text))
        .unwrap_or_default()
}

fn parse_ui(text: &str) -> UiPrefs {
    let mut prefs = UiPrefs::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "theme" if !value.is_empty() => prefs.theme = Some(value.to_string()),
            "sidebar_width" => prefs.sidebar_width = value.parse().ok(),
            "reading" => prefs.reading = Some(value.into()),
            "snapshot_layout" => prefs.snapshot_layout = Some(value.to_owned()),
            "analysis_layout" => prefs.analysis_layout = Some(value.to_owned()),
            "sidebar_pinned" => prefs.sidebar_pinned = parse_bool(value),
            "sidebar" => prefs.sidebar_open = parse_bool(value),
            "stats" => prefs.stats_open = parse_bool(value),
            "workbench_float" => prefs.workbench_float = parse_bool(value),
            "filter_bar" => prefs.filter_bar_open = parse_bool(value),
            "warn_bg" => prefs.warn_bg = parse_rgb(value),
            "error_bg" => prefs.error_bg = parse_rgb(value),
            "fatal_bg" => prefs.fatal_bg = parse_rgb(value),
            "warn_fg" => prefs.warn_fg = parse_rgb(value),
            "error_fg" => prefs.error_fg = parse_rgb(value),
            "fatal_fg" => prefs.fatal_fg = parse_rgb(value),
            _ => {}
        }
    }
    prefs
}

fn parse_rgb(value: &str) -> Option<Rgb> {
    let mut parts = value.split(',');
    let r = parts.next()?.trim().parse().ok()?;
    let g = parts.next()?.trim().parse().ok()?;
    let b = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Rgb::new(r, g, b))
}

fn write_rgb(text: &mut String, key: &str, color: Option<Rgb>) {
    if let Some(Rgb(r, g, b)) = color {
        text.push_str(&format!("{key}={r},{g},{b}\n"));
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    }
}

pub fn save_ui(prefs: &UiPrefs) -> Result<(), String> {
    let path = ui_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建配置目录失败: {error}"))?;
    }
    let mut text = String::new();
    if let Some(theme) = &prefs.theme {
        text.push_str(&format!("theme={theme}\n"));
    }
    if let Some(open) = prefs.sidebar_open {
        text.push_str(&format!("sidebar={}\n", open as u8));
    }
    if let Some(width) = prefs.sidebar_width {
        text.push_str(&format!("sidebar_width={width}\n"));
    }
    if let Some(reading) = &prefs.reading {
        text.push_str(&format!("reading={}\n", reading));
    }
    if let Some(layout) = &prefs.snapshot_layout {
        text.push_str(&format!("snapshot_layout={}\n", layout));
    }
    if let Some(layout) = &prefs.analysis_layout {
        text.push_str(&format!("analysis_layout={}\n", layout));
    }
    if let Some(pin) = prefs.sidebar_pinned {
        text.push_str(&format!("sidebar_pinned={}\n", pin as u8));
    }
    if let Some(open) = prefs.stats_open {
        text.push_str(&format!("stats={}\n", open as u8));
    }
    if let Some(floating) = prefs.workbench_float {
        text.push_str(&format!("workbench_float={}\n", floating as u8));
    }
    if let Some(open) = prefs.filter_bar_open {
        text.push_str(&format!("filter_bar={}\n", open as u8));
    }
    write_rgb(&mut text, "warn_bg", prefs.warn_bg);
    write_rgb(&mut text, "error_bg", prefs.error_bg);
    write_rgb(&mut text, "fatal_bg", prefs.fatal_bg);
    write_rgb(&mut text, "warn_fg", prefs.warn_fg);
    write_rgb(&mut text, "error_fg", prefs.error_fg);
    write_rgb(&mut text, "fatal_fg", prefs.fatal_fg);
    fs::write(&path, text).map_err(|error| format!("写入界面配置失败: {error}"))
}

pub fn load_snapshot(path: &std::path::Path) -> Result<Option<SessionSnapshot>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取会话失败: {error}")),
    };
    SessionSnapshot::from_json(&text).map(Some)
}

pub fn save_snapshot(path: &std::path::Path, snapshot: &SessionSnapshot) -> Result<(), String> {
    save_atomic(path, &snapshot.to_json()?)
}
pub fn save_atomic(path: &std::path::Path, json: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建配置目录失败: {error}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|error| format!("写入会话失败: {error}"))?;
    let bak = path.with_extension("json.bak");
    if path.exists() {
        if bak.exists() {
            let _ = fs::remove_file(&bak);
        }
        if let Err(error) = fs::rename(path, &bak) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("写入会话失败: {error}"));
        }
    }
    if let Err(error) = fs::rename(&tmp, path) {
        if bak.exists() {
            let _ = fs::rename(&bak, path);
        }
        return Err(format!("写入会话失败: {error}"));
    }
    if bak.exists() {
        let _ = fs::remove_file(&bak);
    }
    Ok(())
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 48
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
}
pub fn active_workspace() -> String {
    fs::read_to_string(config_dir().join("current.txt"))
        .ok()
        .filter(|n| valid_name(n))
        .unwrap_or_default()
}
pub fn workspace_path(name: &str) -> PathBuf {
    if valid_name(name) {
        config_dir()
            .join("workspaces")
            .join(format!("ws-{name}.json"))
    } else {
        config_dir().join("session.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_state_reads_legacy_files_and_roundtrips_topic_presets() {
        let legacy: UserState =
            serde_json::from_str("{\"find_history\":[\"boom\"],\"presets\":[]}").unwrap();
        assert_eq!(legacy.find_history, ["boom"]);
        assert!(legacy.topic_presets.is_empty());
        assert!(legacy.mcap_favorites.is_empty());

        let state = UserState {
            mcap_favorites: vec![crate::mcap_tree::Item::Field(
                "/vehicle".into(),
                "speed".into(),
            )],
            topic_presets: vec![TopicPreset {
                name: "驾驶".into(),
                topics: vec!["/imu".into(), "/camera/image".into()],
            }],
            ..UserState::default()
        };
        let restored: UserState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
    }

    #[test]
    fn ui_prefs_parse_known_keys_and_ignore_junk() {
        let prefs =
            parse_ui("theme=light\nsidebar=1\nstats=off\nfilter_bar=true\nunknown=3\nmalformed\n");
        assert_eq!(prefs.theme.as_deref(), Some("light"));
        assert_eq!(prefs.sidebar_open, Some(true));
        assert_eq!(prefs.stats_open, Some(false));
        assert_eq!(prefs.filter_bar_open, Some(true));
        assert_eq!(prefs.error_bg, None);
    }

    #[test]
    fn ui_prefs_parse_level_colors() {
        let prefs = parse_ui("error_bg=120,30,30\nwarn_fg=255, 200, 80\nbad=1,2\n");
        assert_eq!(prefs.error_bg, Some(Rgb::new(120, 30, 30)));
        assert_eq!(prefs.warn_fg, Some(Rgb::new(255, 200, 80)));
        assert_eq!(prefs.warn_bg, None);
    }

    #[test]
    fn ui_prefs_missing_keys_stay_none() {
        let prefs = parse_ui("theme=\nsidebar=maybe\n");
        assert_eq!(prefs.theme, None);
        assert_eq!(prefs.sidebar_open, None);
        assert_eq!(prefs.stats_open, None);
    }
}
