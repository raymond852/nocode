//! UI 语言解析（对齐原版 `packages/i18n/src/locale.ts`）。
//!
//! 环境探测只读 `LC_ALL`、`LC_MESSAGES`、`LANG`、`LANGUAGE`；原版最后还会问
//! `Intl`，Rust 没有对应物，探测不到时落到 [`DEFAULT_LOCALE`]。

use std::collections::BTreeMap;

use crate::config::{LoadedConfig, UiLocale};

pub const DEFAULT_LOCALE: UiLocale = UiLocale::EnUs;
/// `ui.locale` 的取值，`/locale` 的提示按这个顺序列出。
pub const CONFIGURABLE_LOCALES: [UiLocale; 3] = [UiLocale::Auto, UiLocale::EnUs, UiLocale::ZhCn];

const LOCALE_ENV_KEYS: [&str; 4] = ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"];
const LANGUAGE_LIST_SEPARATOR: char = ':';
const NON_LANGUAGE_LOCALES: [&str; 2] = ["c", "posix"];

/// `zh_CN.UTF-8`、`en-GB@euro` 这类写法归一到支持的语言；不支持时返回 `None`。
pub fn normalize_locale(value: &str) -> Option<UiLocale> {
    let tag = strip_locale_decorators(value.trim()).replace('_', "-");
    let lower = tag.to_lowercase();
    if tag.is_empty() || NON_LANGUAGE_LOCALES.contains(&lower.as_str()) {
        return None;
    }
    if lower == "en" || lower.starts_with("en-") {
        return Some(UiLocale::EnUs);
    }
    if lower == "zh" || lower.starts_with("zh-") {
        return Some(UiLocale::ZhCn);
    }
    None
}

fn strip_locale_decorators(value: &str) -> &str {
    let without_encoding = value.split('.').next().unwrap_or_default();
    without_encoding.split('@').next().unwrap_or_default()
}

/// 从环境变量探测；结果不会是 `auto`。
pub fn detect_locale(env: &BTreeMap<String, String>) -> Option<UiLocale> {
    LOCALE_ENV_KEYS
        .iter()
        .filter_map(|key| env.get(*key).map(|value| (*key, value.trim())))
        .flat_map(|(key, value)| {
            if key == "LANGUAGE" {
                value.split(LANGUAGE_LIST_SEPARATOR).collect::<Vec<_>>()
            } else {
                vec![value]
            }
        })
        .find_map(normalize_locale)
}

/// `auto` 取探测结果，其余取请求值，都没有时用默认语言。
pub fn resolve_locale(requested: UiLocale, detected: Option<UiLocale>) -> UiLocale {
    match requested {
        UiLocale::Auto => detected.unwrap_or(DEFAULT_LOCALE),
        locale => locale,
    }
}

/// 当前进程环境里探测到的语言。
pub fn detect_process_locale() -> Option<UiLocale> {
    detect_locale(&std::env::vars().collect())
}

/// 配置决定的有效语言：缺省按 `auto` 走环境探测。
pub fn effective_locale(config: &LoadedConfig) -> UiLocale {
    resolve_locale(
        config.ui.locale.unwrap_or(UiLocale::Auto),
        detect_process_locale(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn locale_tags_are_normalized_or_refused() {
        assert_eq!(normalize_locale(" zh_CN.UTF-8 "), Some(UiLocale::ZhCn));
        assert_eq!(normalize_locale("zh-TW"), Some(UiLocale::ZhCn));
        assert_eq!(normalize_locale("en_GB@euro"), Some(UiLocale::EnUs));
        assert_eq!(normalize_locale("EN"), Some(UiLocale::EnUs));
        assert_eq!(normalize_locale("C"), None);
        assert_eq!(normalize_locale("POSIX.UTF-8"), None);
        assert_eq!(normalize_locale("fr_FR.UTF-8"), None);
        assert_eq!(normalize_locale(""), None);
    }

    #[test]
    fn detection_walks_the_keys_in_order_and_skips_useless_values() {
        let found = detect_locale(&env(&[("LC_ALL", "C"), ("LANG", "zh_CN.UTF-8")]));
        assert_eq!(found, Some(UiLocale::ZhCn));
        let found = detect_locale(&env(&[("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "zh_CN")]));
        assert_eq!(found, Some(UiLocale::ZhCn), "LC_MESSAGES 优先于 LANG");
        let found = detect_locale(&env(&[("LANGUAGE", "fr:de:zh_CN:en")]));
        assert_eq!(found, Some(UiLocale::ZhCn), "LANGUAGE 是冒号分隔的清单");
        assert_eq!(detect_locale(&env(&[("LANG", "fr_FR")])), None);
        assert_eq!(detect_locale(&env(&[])), None);
    }

    #[test]
    fn auto_uses_detection_and_explicit_values_win() {
        assert_eq!(
            resolve_locale(UiLocale::Auto, Some(UiLocale::ZhCn)),
            UiLocale::ZhCn
        );
        assert_eq!(resolve_locale(UiLocale::Auto, None), DEFAULT_LOCALE);
        assert_eq!(
            resolve_locale(UiLocale::EnUs, Some(UiLocale::ZhCn)),
            UiLocale::EnUs
        );
    }
}
