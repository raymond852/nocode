//! 杀进程树。对应原 `process-tree.ts`。
//!
//! Bash 的 job control、管道、xargs 和 PTY 会把 worker 放进别的进程组，只杀进程组不够：
//! 这里同时沿 PPID 枚举后代。两轮信号各自重新枚举，不跨轮记忆进程身份（pid 可能被复用）。
//! Windows 没有 kill/ps：用 `taskkill /T /F` 整树强杀（无 SIGTERM 等价物），查表留作回退。

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::io::Read;
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::time::Duration;

pub const BASH_SIGTERM_TO_SIGKILL_MS: u64 = 1_500;
#[cfg(unix)]
const POSIX_PROCESS_LOOKUP_TIMEOUT_MS: u64 = 500;

#[cfg(unix)]
fn send_signal(pid: i32, signal: i32) -> bool {
    // SAFETY: kill 只读参数；pid 由调用方保证 > 1 或是合法的负进程组号。
    unsafe { libc::kill(pid, signal) == 0 }
}

/// taskkill 结束码为 0 表示已发终止请求；/F 是强杀，Windows 没有 TERM 阶段。
#[cfg(windows)]
fn send_signal(pid: i32, _signal: i32) -> bool {
    taskkill_process(pid, false)
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn taskkill_process(pid: i32, tree: bool) -> bool {
    let mut command = Command::new("taskkill");
    if tree {
        command.args(["/PID", &pid.to_string(), "/T", "/F"]);
    } else {
        command.args(["/PID", &pid.to_string(), "/F"]);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.status().map_or(false, |status| status.success())
}

/// 给根进程组和全部后代发信号。枚举失败时退化为只发进程组。
#[cfg(unix)]
pub fn signal_process_tree(root_pid: i32, signal: i32) {
    if root_pid <= 1 {
        return;
    }
    let descendants = collect_descendant_pids(root_pid);
    if !send_signal(-root_pid, signal) {
        send_signal(root_pid, signal);
    }
    for pid in descendants {
        // 后代可能已自然退出或已被同组信号回收
        send_signal(pid, signal);
    }
}

/// Windows：/T 直接整树强杀，失败时才按 PPID 表逐个回退。
#[cfg(windows)]
pub fn signal_process_tree(root_pid: i32, signal: i32) {
    if root_pid <= 1 {
        return;
    }
    if !taskkill_process(root_pid, true) {
        for pid in collect_descendant_pids(root_pid) {
            taskkill_process(pid, false);
        }
    }
}

/// 两阶段终止：先 SIGTERM，宽限后 SIGKILL。工具的 future 可能已被丢弃，所以放到独立
/// 线程里，不依赖调用方还活着。
#[cfg(unix)]
pub fn terminate_process_tree(root_pid: i32) {
    if root_pid <= 1 {
        return;
    }
    // 先发进程组信号：线程还没跑起来进程就退出时，至少主干收到了 SIGTERM
    send_signal(-root_pid, libc::SIGTERM);
    std::thread::spawn(move || {
        signal_process_tree(root_pid, libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(BASH_SIGTERM_TO_SIGKILL_MS));
        send_signal(-root_pid, libc::SIGKILL);
        signal_process_tree(root_pid, libc::SIGKILL);
    });
}

/// Windows：taskkill 是强杀，没有宽限阶段，直接整树终止。
#[cfg(windows)]
pub fn terminate_process_tree(root_pid: i32) {
    signal_process_tree(root_pid, 0);
}

#[cfg(unix)]
fn collect_descendant_pids(root_pid: i32) -> HashSet<i32> {
    descendants_from_table(&read_process_table(), root_pid)
}

/// Windows：taskkill /T 自带树枚举，正常不走查表；只有 taskkill 缺席时表才为空。
#[cfg(windows)]
fn collect_descendant_pids(root_pid: i32) -> HashSet<i32> {
    descendants_from_table(&read_process_table(), root_pid)
}

fn descendants_from_table(table: &str, root_pid: i32) -> HashSet<i32> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(parent), None) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let (Ok(pid), Ok(parent)) = (pid.parse::<i32>(), parent.parse::<i32>()) else {
            continue;
        };
        children.entry(parent).or_default().push(pid);
    }

    let mut descendants = HashSet::new();
    let mut queue = VecDeque::from([root_pid]);
    while let Some(parent) = queue.pop_front() {
        for &pid in children.get(&parent).map_or(&[][..], Vec::as_slice) {
            if pid <= 1 || pid == root_pid || !descendants.insert(pid) {
                continue;
            }
            queue.push_back(pid);
        }
    }
    descendants
}

/// `ps` 卡住时按空表处理；杀进程不能被查表拖住。
#[cfg(unix)]
fn read_process_table() -> String {
    let child = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return String::new();
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return String::new();
    };
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = sender.send(text);
    });
    let table = receiver.recv_timeout(Duration::from_millis(POSIX_PROCESS_LOOKUP_TIMEOUT_MS));
    if table.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    table.unwrap_or_default()
}

/// Windows：正常路径靠 taskkill /T，不需要进程表；返回空表让回退路径自然退化。
#[cfg(windows)]
fn read_process_table() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descendants_walk_the_ppid_table() {
        let table = "  10   1\n 20  10\n 30  20\n 40  10\n 50  99\nnoise\n 60  30 extra\n  1   0\n";
        let found = descendants_from_table(table, 10);
        assert_eq!(found, HashSet::from([20, 30, 40]));
    }

    #[test]
    fn cycles_and_init_do_not_loop() {
        let found = descendants_from_table("20 10\n10 20\n1 20\n", 10);
        assert_eq!(found, HashSet::from([20]));
    }

    #[test]
    fn invalid_roots_are_ignored() {
        signal_process_tree(1, 0);
        signal_process_tree(0, 0);
        terminate_process_tree(-5);
    }

    #[test]
    #[cfg(unix)]
    fn the_process_table_is_readable() {
        let table = read_process_table();
        let pid = std::process::id() as i32;
        assert!(
            table
                .lines()
                .any(|line| line.split_whitespace().next() == Some(&pid.to_string())),
            "{table}"
        );
    }
}
