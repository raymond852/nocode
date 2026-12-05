//! 运行日志：`<数据目录>/logs/YYYY-MM-DD.log`（本地日期）并同时打到 stderr，保留 14 天
//! （对齐原版 desktop logger；日志目录在 `~/.nocode/logs`，不与原版共用；位置规则见 `nocode_core::logs`）。
//! 级别跟 `RUST_LOG`，没设时用配置里的 `logging.level`（再缺省 nocode 自家 crate 记 info，
//! 其余依赖只记 warn）；`logging.format = "json"` 时按 JSON 行输出。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use nocode_core::config::{LogFormat, LogLevel, LoggingConfig};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

const RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const DEFAULT_FILTER: &str =
    "warn,nocode_core=info,nocode_server=info,nocode_tools=info,nocode_providers=info,nocode=info";

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    }
}

/// 配置级别只影响 nocode 自家 crate，依赖仍按 warn，避免第三方库刷屏。
fn filter_string(level: Option<LogLevel>) -> String {
    let Some(level) = level else {
        return DEFAULT_FILTER.to_string();
    };
    let level = level_name(level);
    format!(
        "warn,nocode_core={level},nocode_server={level},nocode_tools={level},nocode_providers={level},nocode={level}"
    )
}

/// 装上全局订阅者。只调一次；日志目录建不出来也照常启动，只剩 stderr。
pub fn init(data_dir: &Path, logging: &LoggingConfig) {
    let dir = nocode_core::logs::dir(data_dir);
    remove_expired(&dir, SystemTime::now());
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(filter_string(logging.level)));
    if logging.format == Some(LogFormat::Json) {
        // 每层在分支内各自构造：json 与非 json 的 Layer 类型不同，不能共用绑定
        let file = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_timer(LocalTime)
            .with_writer(DailyLog::new(dir))
            .json();
        let stderr = tracing_subscriber::fmt::layer()
            .with_timer(LocalTime)
            .with_writer(io::stderr)
            .json();
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(file)
            .with(stderr)
            .try_init();
    } else {
        let file = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_timer(LocalTime)
            .with_writer(DailyLog::new(dir));
        let stderr = tracing_subscriber::fmt::layer()
            .with_timer(LocalTime)
            .with_writer(io::stderr);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(file)
            .with(stderr)
            .try_init();
    }
}

/// 本地时间戳，和按本地日期分的文件名对得上。
struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        )
    }
}

/// 删掉超过保留期的 `.log`（按修改时间）。删不掉的留着，下次启动再试。
fn remove_expired(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("log") {
            continue;
        }
        let modified = entry.metadata().and_then(|meta| meta.modified());
        let expired = modified
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > RETENTION);
        if expired {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 按本地日期换文件的追加写入器。
struct DailyLog {
    dir: PathBuf,
    current: Mutex<Option<(String, File)>>,
}

impl DailyLog {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            current: Mutex::new(None),
        }
    }

    fn append(&self, day: String, buf: &[u8]) -> io::Result<()> {
        let mut current = self.current.lock().unwrap_or_else(|p| p.into_inner());
        let file = match current.take() {
            Some((open_day, file)) if open_day == day => file,
            _ => {
                fs::create_dir_all(&self.dir)?;
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(nocode_core::logs::file_for(&self.dir, &day))?
            }
        };
        let (_, file) = current.insert((day, file));
        file.write_all(buf)
    }
}

struct DailyLogWriter<'a>(&'a DailyLog);

impl Write for DailyLogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let day = nocode_core::logs::today();
        // 日志写不进去不能影响应用本身
        let _ = self.0.append(day, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DailyLog {
    type Writer = DailyLogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        DailyLogWriter(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_land_in_the_file_of_their_day() {
        let dir = tempfile::tempdir().unwrap();
        let log = DailyLog::new(dir.path().join("logs"));
        log.append("2026-11-02".into(), b"one\n").unwrap();
        log.append("2026-11-02".into(), b"two\n").unwrap();
        log.append("2026-11-03".into(), b"three\n").unwrap();

        let logs = dir.path().join("logs");
        assert_eq!(
            fs::read_to_string(logs.join("2026-11-02.log")).unwrap(),
            "one\ntwo\n"
        );
        assert_eq!(
            fs::read_to_string(logs.join("2026-11-03.log")).unwrap(),
            "three\n"
        );
    }

    #[test]
    fn only_log_files_past_retention_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("2026-10-01.log"), "x").unwrap();
        fs::write(dir.path().join("notes.txt"), "x").unwrap();
        // 刚写的文件没过期
        remove_expired(dir.path(), SystemTime::now());
        assert!(dir.path().join("2026-10-01.log").exists());
        // 把“现在”往后拨 15 天：.log 过期删掉，别的文件不动
        remove_expired(
            dir.path(),
            SystemTime::now() + Duration::from_secs(15 * 24 * 60 * 60),
        );
        assert!(!dir.path().join("2026-10-01.log").exists());
        assert!(dir.path().join("notes.txt").exists());
    }
}
