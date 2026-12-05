//! 运行日志放哪：`<数据目录>/logs/YYYY-MM-DD.log`，按本地日期一天一个文件。
//! 桌面壳往里写（`nocode-desktop` 的 logging），任务菜单的「复制日志路径」给当天那个。

use std::path::{Path, PathBuf};

/// 日志目录。
pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// 本地日期 `YYYY-MM-DD`，也是当天日志的文件名。
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// 某一天（`YYYY-MM-DD`）的日志文件。
pub fn file_for(dir: &Path, day: &str) -> PathBuf {
    dir.join(format!("{day}.log"))
}

/// 当天的日志文件。今天还没写过日志时文件不存在，路径照样给（原版也是）。
pub fn today_file() -> PathBuf {
    file_for(&dir(&nocode_providers::config::data_dir()), &today())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_named_by_day_under_logs() {
        let data = Path::new("/data");
        assert_eq!(
            file_for(&dir(data), "2026-11-16"),
            Path::new("/data/logs/2026-11-16.log")
        );
        let day = today();
        assert_eq!(day.len(), 10);
        assert!(today_file().ends_with(format!("logs/{day}.log")));
    }
}
