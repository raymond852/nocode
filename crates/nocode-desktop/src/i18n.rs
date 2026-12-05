//! 主进程文案的语言：菜单、托盘、通知和确认框都在原生层，读不到页面的词条表，
//! 这里只区分两种语言，词条写在各调用点。页面启动后经 `desktop_sync_prefs` 同步。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    ZhCn,
    EnUs,
}

impl Locale {
    /// 语言标记（`zh-CN`、`en_US.UTF-8`）。只认中文，其余一律英文，与原版一致。
    pub fn parse(tag: &str) -> Self {
        if tag.trim().to_lowercase().starts_with("zh") {
            Locale::ZhCn
        } else {
            Locale::EnUs
        }
    }

    /// 页面同步之前的语言。从访达启动时环境变量为空，先按中文，页面一加载就会纠正。
    pub fn system() -> Self {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
            .map(|tag| Locale::parse(&tag))
            .unwrap_or(Locale::ZhCn)
    }

    pub fn pick(self, zh: &'static str, en: &'static str) -> &'static str {
        match self {
            Locale::ZhCn => zh,
            Locale::EnUs => en,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_only_treats_chinese_tags_as_chinese() {
        assert_eq!(Locale::parse("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::parse("zh_CN.UTF-8"), Locale::ZhCn);
        assert_eq!(Locale::parse(" ZH-tw "), Locale::ZhCn);
        assert_eq!(Locale::parse("en-US"), Locale::EnUs);
        assert_eq!(Locale::parse("fr_FR"), Locale::EnUs);
        assert_eq!(Locale::parse(""), Locale::EnUs);
    }

    #[test]
    fn pick_follows_locale() {
        assert_eq!(Locale::ZhCn.pick("文件", "File"), "文件");
        assert_eq!(Locale::EnUs.pick("文件", "File"), "File");
    }
}
