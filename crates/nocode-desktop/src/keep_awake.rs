//! 保持电脑运行：阻止系统因空闲休眠（原版 powerSaveBlocker("prevent-app-suspension")）。
//!
//! 防不了合盖和手动睡眠。macOS/Linux 挂一个跟随本进程退出的子进程，崩溃也不留断言；
//! Windows 的状态绑定线程，由一条专门的线程持有。

use std::sync::Mutex;

/// 全局开关的持有者，幂等：已持有时再开不会多起一个。
#[derive(Default)]
pub struct KeepAwake(Mutex<Option<platform::Blocker>>);

impl KeepAwake {
    pub fn set(&self, enabled: bool) {
        let mut blocker = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !enabled {
            *blocker = None;
        } else if blocker.is_none() {
            *blocker = platform::start();
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::process::{Child, Command, Stdio};

    pub struct Blocker(pub(super) Child);

    impl Drop for Blocker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(target_os = "macos")]
    fn command(pid: u32) -> Command {
        let mut command = Command::new("/usr/bin/caffeinate");
        command.args(["-i", "-w", &pid.to_string()]);
        command
    }

    #[cfg(not(target_os = "macos"))]
    fn command(pid: u32) -> Command {
        let mut command = Command::new("systemd-inhibit");
        command.args([
            "--what=idle",
            "--who=NoCode",
            "--why=Keep computer running",
            "tail",
            &format!("--pid={pid}"),
            "-f",
            "/dev/null",
        ]);
        command
    }

    pub fn start() -> Option<Blocker> {
        let spawned = command(std::process::id())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(child) => Some(Blocker(child)),
            Err(error) => {
                tracing::warn!("[keep-awake] failed to start: {error}");
                None
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::sync::mpsc::{channel, Sender};

    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    /// 丢弃即放开：发送端一断，持有线程就恢复状态并退出。
    pub struct Blocker(#[allow(dead_code)] Sender<()>);

    pub fn start() -> Option<Blocker> {
        let (stop, stopped) = channel::<()>();
        std::thread::spawn(move || {
            // SAFETY: 这个系统调用只改当前线程的执行状态，没有指针参数
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            let _ = stopped.recv();
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        });
        Some(Blocker(stop))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn holder_pid(keep_awake: &KeepAwake) -> Option<u32> {
        keep_awake
            .0
            .lock()
            .unwrap()
            .as_ref()
            .map(|blocker| blocker.0.id())
    }

    fn is_running(pid: u32) -> bool {
        // SAFETY: 信号 0 只检查进程是否存在
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[test]
    fn holds_one_real_assertion_and_releases_it() {
        let keep_awake = KeepAwake::default();
        keep_awake.set(false);
        assert_eq!(holder_pid(&keep_awake), None);

        keep_awake.set(true);
        let pid = holder_pid(&keep_awake).expect("caffeinate started");
        assert!(is_running(pid));

        keep_awake.set(true);
        assert_eq!(holder_pid(&keep_awake), Some(pid), "不多起一个");

        keep_awake.set(false);
        assert_eq!(holder_pid(&keep_awake), None);
        assert!(!is_running(pid), "关闭后子进程已回收");

        keep_awake.set(true);
        let again = holder_pid(&keep_awake).expect("可以重新打开");
        drop(keep_awake);
        assert!(!is_running(again), "状态销毁时一并释放");
    }
}
