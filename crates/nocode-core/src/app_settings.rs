//! 桌面端应用设置 `v2/setting.json`（原版 `SettingService`）里 runtime 也要读的项。
//! 文件在默认数据根下（`NOCODE_DATA_DIR` 或 `~/.nocode`），换了数据存储路径也不搬。
//!
//! 文件缺失、损坏或字段类型不对都按缺省处理；写入只改这一项，其余字段原样保留，
//! 文件解析不了时拒绝写入而不是覆盖。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::tool_search::ToolSearchMode;

/// 默认数据根下的 `v2/setting.json`。
pub fn setting_path() -> PathBuf {
    nocode_providers::config::bootstrap_setting_path()
}

fn read_object(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// 工作区记忆总开关 `memoryEnabled`：只有显式 `true` 才开（原版默认关闭），新会话生效。
pub fn memory_enabled() -> bool {
    memory_enabled_in(&setting_path())
}

fn memory_enabled_in(path: &Path) -> bool {
    read_object(path).get("memoryEnabled") == Some(&Value::Bool(true))
}

/// 写 `memoryEnabled`。
pub fn set_memory_enabled(enabled: bool) -> Result<(), String> {
    set_memory_enabled_in(&setting_path(), enabled)
}

fn set_memory_enabled_in(path: &Path, enabled: bool) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| {
        root.insert("memoryEnabled".to_string(), Value::Bool(enabled));
    })
}

/// 工具搜索模式 `toolSearchMode`（原版默认 off）：非法值一律当 off。
pub fn tool_search_mode() -> ToolSearchMode {
    tool_search_mode_in(&setting_path())
}

fn tool_search_mode_in(path: &Path) -> ToolSearchMode {
    read_object(path)
        .get("toolSearchMode")
        .and_then(Value::as_str)
        .and_then(ToolSearchMode::parse)
        .unwrap_or_default()
}

pub fn set_tool_search_mode(mode: ToolSearchMode) -> Result<(), String> {
    set_tool_search_mode_in(&setting_path(), mode)
}

fn set_tool_search_mode_in(path: &Path, mode: ToolSearchMode) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| {
        root.insert(
            "toolSearchMode".to_string(),
            Value::String(mode.as_str().to_string()),
        );
    })
}

/// 提问自动继续 `askUserQuestionAutoResolutionEnabled`：原版默认开，只有显式 `false` 才关。
/// 登记提问时读，关掉不影响已经停表的问题。
pub fn question_auto_continue() -> bool {
    question_auto_continue_in(&setting_path())
}

fn question_auto_continue_in(path: &Path) -> bool {
    read_object(path).get(QUESTION_AUTO_CONTINUE_KEY) != Some(&Value::Bool(false))
}

pub fn set_question_auto_continue(enabled: bool) -> Result<(), String> {
    set_question_auto_continue_in(&setting_path(), enabled)
}

fn set_question_auto_continue_in(path: &Path, enabled: bool) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| {
        root.insert(QUESTION_AUTO_CONTINUE_KEY.to_string(), Value::Bool(enabled));
    })
}

const QUESTION_AUTO_CONTINUE_KEY: &str = "askUserQuestionAutoResolutionEnabled";

/// 终端字体 `terminalFontFamily`：去掉首尾空白，空的按没设（自动继承系统终端）。新开的终端生效。
pub fn terminal_font_family() -> Option<String> {
    terminal_font_family_in(&setting_path())
}

fn terminal_font_family_in(path: &Path) -> Option<String> {
    let value = read_object(path);
    let font = value.get(TERMINAL_FONT_FAMILY_KEY)?.as_str()?.trim();
    (!font.is_empty()).then(|| font.to_string())
}

/// 写终端字体；空白就删掉这一项。
pub fn set_terminal_font_family(font: &str) -> Result<(), String> {
    set_terminal_font_family_in(&setting_path(), font)
}

fn set_terminal_font_family_in(path: &Path, font: &str) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| match font.trim() {
        "" => {
            root.remove(TERMINAL_FONT_FAMILY_KEY);
        }
        font => {
            root.insert(
                TERMINAL_FONT_FAMILY_KEY.to_string(),
                Value::String(font.to_string()),
            );
        }
    })
}

const TERMINAL_FONT_FAMILY_KEY: &str = "terminalFontFamily";

/// 继承系统终端 Profile `terminalInheritSystemProfile`：原版默认开，只有显式 `false` 才关。
pub fn terminal_inherit_system_profile() -> bool {
    terminal_inherit_system_profile_in(&setting_path())
}

fn terminal_inherit_system_profile_in(path: &Path) -> bool {
    read_object(path).get(TERMINAL_INHERIT_PROFILE_KEY) != Some(&Value::Bool(false))
}

pub fn set_terminal_inherit_system_profile(enabled: bool) -> Result<(), String> {
    set_terminal_inherit_system_profile_in(&setting_path(), enabled)
}

fn set_terminal_inherit_system_profile_in(path: &Path, enabled: bool) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| {
        root.insert(
            TERMINAL_INHERIT_PROFILE_KEY.to_string(),
            Value::Bool(enabled),
        );
    })
}

const TERMINAL_INHERIT_PROFILE_KEY: &str = "terminalInheritSystemProfile";

/// 写数据存储路径 `dataBaseDir`；`None` 删掉这一项（回到用户主目录）。重启后生效，
/// 读取见 `nocode_providers::config::data_dir`。
pub fn set_data_base_dir(dir: Option<&Path>) -> Result<(), String> {
    set_data_base_dir_in(&setting_path(), dir)
}

fn set_data_base_dir_in(path: &Path, dir: Option<&Path>) -> Result<(), String> {
    crate::config::patch_config_file(path, |root| match dir {
        Some(dir) => {
            root.insert(
                DATA_BASE_DIR_KEY.to_string(),
                Value::String(dir.to_string_lossy().into_owned()),
            );
        }
        None => {
            root.remove(DATA_BASE_DIR_KEY);
        }
    })
}

const DATA_BASE_DIR_KEY: &str = "dataBaseDir";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_switch_defaults_off_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("setting.json");
        assert!(!memory_enabled_in(&path));

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"dataBaseDir":"/x","memoryEnabled":"yes"}"#).unwrap();
        assert!(!memory_enabled_in(&path), "only a real true turns it on");

        set_memory_enabled_in(&path, true).unwrap();
        assert!(memory_enabled_in(&path));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["dataBaseDir"], "/x");

        set_memory_enabled_in(&path, false).unwrap();
        assert!(!memory_enabled_in(&path));

        std::fs::write(&path, "{not json").unwrap();
        assert!(
            set_memory_enabled_in(&path, true).is_err(),
            "never clobbers a broken file"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn tool_search_mode_defaults_off_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("setting.json");
        assert_eq!(tool_search_mode_in(&path), ToolSearchMode::Off);

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"memoryEnabled":true,"toolSearchMode":"auto"}"#).unwrap();
        assert_eq!(tool_search_mode_in(&path), ToolSearchMode::Auto);

        set_tool_search_mode_in(&path, ToolSearchMode::Local).unwrap();
        assert_eq!(tool_search_mode_in(&path), ToolSearchMode::Local);
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["memoryEnabled"], true);
    }

    #[test]
    fn question_auto_continue_defaults_on_and_only_false_turns_it_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("setting.json");
        assert!(question_auto_continue_in(&path));

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"askUserQuestionAutoResolutionEnabled":"no"}"#).unwrap();
        assert!(
            question_auto_continue_in(&path),
            "only a real false turns it off"
        );

        set_question_auto_continue_in(&path, false).unwrap();
        assert!(!question_auto_continue_in(&path));
        set_question_auto_continue_in(&path, true).unwrap();
        assert!(question_auto_continue_in(&path));
    }

    #[test]
    fn terminal_settings_default_to_inherit_and_no_custom_font() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("setting.json");
        assert_eq!(terminal_font_family_in(&path), None);
        assert!(terminal_inherit_system_profile_in(&path));

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"terminalFontFamily":"   ","terminalInheritSystemProfile":"no","memoryEnabled":true}"#,
        )
        .unwrap();
        assert_eq!(terminal_font_family_in(&path), None, "blank means unset");
        assert!(
            terminal_inherit_system_profile_in(&path),
            "only a real false turns it off"
        );

        set_terminal_font_family_in(&path, "  MesloLGS NF, monospace ").unwrap();
        assert_eq!(
            terminal_font_family_in(&path).as_deref(),
            Some("MesloLGS NF, monospace")
        );
        set_terminal_inherit_system_profile_in(&path, false).unwrap();
        assert!(!terminal_inherit_system_profile_in(&path));

        set_terminal_font_family_in(&path, " ").unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.get("terminalFontFamily").is_none(), "{saved}");
        assert_eq!(saved["memoryEnabled"], true);
        assert_eq!(saved["terminalInheritSystemProfile"], false);
    }

    #[test]
    fn data_base_dir_is_written_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2").join("setting.json");
        set_data_base_dir_in(&path, Some(Path::new("/Volumes/data"))).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["dataBaseDir"], "/Volumes/data");

        set_memory_enabled_in(&path, true).unwrap();
        set_data_base_dir_in(&path, None).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.get("dataBaseDir").is_none(), "{saved}");
        assert_eq!(saved["memoryEnabled"], true);
    }
}
