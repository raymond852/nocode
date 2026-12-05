//! `.env` 加载（对齐原版 `cli/src/env.ts`）：从工作目录向上找最近的一个普通文件，
//! 已有环境变量优先。桌面端走 [`load_for_protocol_server`]，打包形态不读。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

const DOTENV_FILE: &str = ".env";
const RUNTIME_ENV_KEY: &str = "NOCODE_RUNTIME_ENV";

/// 向上找最近的 `.env`。用户可能把 `.env` 当目录用，这种要跳过继续找。
pub fn find_dotenv(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .map(|directory| directory.join(DOTENV_FILE))
        .find(|candidate| candidate.is_file())
}

fn line_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r#"(?m)^\s*(?:export\s+)?([\w.-]+)(?:\s*=\s*?|:\s+?)(\s*'(?:\\'|[^'])*'|\s*"(?:\\"|[^"])*"|\s*`(?:\\`|[^`])*`|[^#\r\n]+)?\s*(?:#.*)?$"#,
        )
        .expect("valid dotenv pattern")
    })
}

/// 语法和 npm `dotenv` 相同：支持 `export`、三种引号、行尾注释，
/// 双引号里的 `\n`、`\r` 会转义。同名键后者覆盖前者。
pub fn parse_dotenv(source: &str) -> BTreeMap<String, String> {
    let lines = source.replace("\r\n", "\n").replace('\r', "\n");
    line_pattern()
        .captures_iter(&lines)
        .map(|captures| {
            let key = captures[1].to_string();
            let raw = captures.get(2).map_or("", |value| value.as_str()).trim();
            (key, unquote(raw))
        })
        .collect()
}

fn unquote(raw: &str) -> String {
    let Some(quote) = raw.chars().next().filter(|ch| "'\"`".contains(*ch)) else {
        return raw.to_string();
    };
    let inner = raw
        .strip_prefix(quote)
        .and_then(|rest| rest.strip_suffix(quote))
        .unwrap_or(raw);
    if quote == '"' {
        inner.replace("\\n", "\n").replace("\\r", "\r")
    } else {
        inner.to_string()
    }
}

/// 从 `cwd` 向上加载，只补进程里没有的变量。必须在起线程之前调用。
pub fn load_dotenv(cwd: &Path) -> Result<(), String> {
    let Some(path) = find_dotenv(cwd) else {
        return Ok(());
    };
    let text = std::fs::read(&path)
        .map_err(|_| format!("Failed to load environment file: {}", path.display()))?;
    for (key, value) in parse_dotenv(&String::from_utf8_lossy(&text)) {
        if std::env::var_os(&key).is_none() {
            std::env::set_var(key, value);
        }
    }
    Ok(())
}

/// 运行形态：`NOCODE_RUNTIME_ENV` 优先，无效值等于没设；否则调试构建算开发形态
/// （原版看入口是不是源码，这边对应 `cargo run`）。
fn is_development(explicit: Option<&str>, debug_build: bool) -> bool {
    match explicit.map(|value| value.trim().to_lowercase()).as_deref() {
        Some("development") => true,
        Some("production" | "test") => false,
        _ => debug_build,
    }
}

/// 桌面端入口。打包形态是桌面端的内部服务：从工作区向上读用户的 `.env`，
/// 读失败或环境污染都会挡住启动，所以只有开发形态才读。必须在起线程之前调用。
pub fn load_for_protocol_server(cwd: &Path) -> Result<(), String> {
    let explicit = std::env::var(RUNTIME_ENV_KEY).ok();
    if is_development(explicit.as_deref(), cfg!(debug_assertions)) {
        load_dotenv(cwd)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_regular_file_wins_and_directories_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("a/b");
        std::fs::create_dir_all(inner.join(".env")).unwrap();
        assert!(find_dotenv(&inner).is_none_or(|found| !found.starts_with(dir.path())));

        std::fs::write(dir.path().join(".env"), "A=root").unwrap();
        assert_eq!(find_dotenv(&inner), Some(dir.path().join(".env")));

        std::fs::write(dir.path().join("a/.env"), "A=near").unwrap();
        assert_eq!(find_dotenv(&inner), Some(dir.path().join("a/.env")));
    }

    #[test]
    fn values_follow_dotenv_syntax() {
        let parsed = parse_dotenv(
            "# comment\n\
             PLAIN=value\n\
             export EXPORTED=yes\n\
             SPACED = padded  \n\
             COMMENTED=kept # dropped\n\
             SINGLE='a # b'\n\
             DOUBLE=\"line1\\nline2\"\n\
             RAW='line1\\nline2'\n\
             TICK=`x`\n\
             EMPTY=\n\
             COLON: yaml\n\
             DUP=1\n\
             DUP=2\n",
        );
        let get = |key: &str| parsed.get(key).map(String::as_str);
        assert_eq!(get("PLAIN"), Some("value"));
        assert_eq!(get("EXPORTED"), Some("yes"));
        assert_eq!(get("SPACED"), Some("padded"));
        assert_eq!(get("COMMENTED"), Some("kept"));
        assert_eq!(get("SINGLE"), Some("a # b"));
        assert_eq!(get("DOUBLE"), Some("line1\nline2"));
        assert_eq!(get("RAW"), Some("line1\\nline2"));
        assert_eq!(get("TICK"), Some("x"));
        assert_eq!(get("EMPTY"), Some(""));
        assert_eq!(get("COLON"), Some("yaml"));
        assert_eq!(get("DUP"), Some("2"));
    }

    #[test]
    fn multiline_double_quotes_and_crlf_are_understood() {
        let parsed = parse_dotenv("KEY=\"a\nb\"\r\nNEXT=c\r\n");
        assert_eq!(parsed.get("KEY").map(String::as_str), Some("a\nb"));
        assert_eq!(parsed.get("NEXT").map(String::as_str), Some("c"));
    }

    #[test]
    fn only_the_development_form_reads_dotenv_for_the_protocol_server() {
        assert!(is_development(Some("development"), false));
        assert!(
            is_development(Some(" Development\n"), false),
            "大小写和空白不算数"
        );
        assert!(
            !is_development(Some("production"), true),
            "显式值压过构建形态"
        );
        assert!(!is_development(Some("test"), true));
        assert!(is_development(None, true), "调试构建相当于原版的源码入口");
        assert!(!is_development(None, false), "打包形态不读");
        assert!(is_development(Some("staging"), true), "无效值等于没设");
        assert!(!is_development(Some("staging"), false));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_names_its_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "A=1").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // root 不受权限位限制，这种环境没有失败路径可测
        if std::fs::read(&path).is_err() {
            assert_eq!(
                load_dotenv(dir.path()).unwrap_err(),
                format!("Failed to load environment file: {}", path.display())
            );
        }
    }

    #[test]
    fn existing_variables_are_not_overridden() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "NOCODE_DOTENV_TEST_NEW=fresh\nNOCODE_DOTENV_TEST_OLD=fresh\n",
        )
        .unwrap();
        std::env::set_var("NOCODE_DOTENV_TEST_OLD", "kept");
        load_dotenv(dir.path()).unwrap();
        assert_eq!(std::env::var("NOCODE_DOTENV_TEST_NEW").unwrap(), "fresh");
        assert_eq!(std::env::var("NOCODE_DOTENV_TEST_OLD").unwrap(), "kept");
    }
}
