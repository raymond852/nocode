//! 子进程的控制台窗口行为。
//!
//! 桌面壳在 Windows 上是 GUI 子系统进程（release 不带控制台），起 bash / git / rg
//! 这类控制台程序时，系统会为每个子进程新建一个控制台窗口，任务执行时就会闪一下黑框。
//! 子进程的输出都走管道或文件，不需要可见控制台，统一加 `CREATE_NO_WINDOW`。
//! 其它平台是空操作。

/// Windows 加 `CREATE_NO_WINDOW`，不给子进程分配控制台窗口。
pub fn hide_console_window(command: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// 同 [`hide_console_window`]，给 tokio 的命令用。
pub fn hide_console_window_async(command: &mut tokio::process::Command) {
    hide_console_window(command.as_std_mut());
}
