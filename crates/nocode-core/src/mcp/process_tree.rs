//! 回收 stdio MCP 的整棵进程树（对齐原版 `adapters/src/mcp/process-tree.ts`）。
//!
//! launcher / watchdog 派生的后代在父进程退出后会变成孤儿，只杀直接子进程不够。
//! POSIX 上按 SIGINT → SIGTERM → SIGKILL 逐级升级，Windows 用 `taskkill /T /F`。

use std::time::Duration;

#[cfg(unix)]
const PROCESS_LOOKUP_TIMEOUT: Duration = Duration::from_millis(1_000);
#[cfg(unix)]
const POSIX_PROCESS_TREE_GRACE: Duration = Duration::from_millis(250);
#[cfg(unix)]
const POSIX_PROCESS_TREE_FORCE: Duration = Duration::from_millis(750);
#[cfg(unix)]
const POSIX_PROCESS_TREE_VERIFY: Duration = Duration::from_millis(250);
#[cfg(unix)]
const POSIX_PROCESS_TREE_POLL: Duration = Duration::from_millis(25);
#[cfg(windows)]
const WINDOWS_TASKKILL_TIMEOUT: Duration = Duration::from_millis(2_000);

/// 终止 `pid` 及其全部后代。进程已退出时立即返回。
pub async fn terminate_process_tree(pid: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        terminate_posix(pid as i32).await
    }
    #[cfg(windows)]
    {
        terminate_windows(pid).await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        Ok(())
    }
}

#[cfg(unix)]
async fn run_lookup(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PROCESS_LOOKUP_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    (!stdout.is_empty()).then_some(stdout)
}

#[cfg(unix)]
fn parse_pid_list(stdout: &str) -> Vec<i32> {
    stdout
        .split_whitespace()
        .filter_map(|value| value.parse::<i32>().ok())
        .filter(|pid| *pid > 0)
        .collect()
}

#[cfg(unix)]
fn parse_child_pids(stdout: &str, parent: i32) -> Vec<i32> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<i32>().ok()?;
            let ppid = fields.next()?.parse::<i32>().ok()?;
            (pid > 0 && ppid == parent).then_some(pid)
        })
        .collect()
}

#[cfg(unix)]
async fn collect_child_pids(pid: i32) -> Vec<i32> {
    if let Some(stdout) = run_lookup("pgrep", &["-P", &pid.to_string()]).await {
        return parse_pid_list(&stdout);
    }
    let args: &[&str] = if cfg!(target_os = "macos") {
        &["-axo", "pid=,ppid="]
    } else {
        &["-eo", "pid=,ppid="]
    };
    match run_lookup("ps", args).await {
        Some(stdout) => parse_child_pids(&stdout, pid),
        None => Vec::new(),
    }
}

/// 广度优先收集后代，子在父之后。
#[cfg(unix)]
async fn collect_descendant_pids(root: i32) -> Vec<i32> {
    let mut seen = std::collections::HashSet::from([root]);
    let mut queue = vec![root];
    let mut descendants = Vec::new();
    while let Some(pid) = queue.pop() {
        for child in collect_child_pids(pid).await {
            if seen.insert(child) {
                descendants.push(child);
                queue.push(child);
            }
        }
    }
    descendants
}

#[cfg(unix)]
fn is_alive(pid: i32) -> bool {
    // SAFETY: 信号 0 不投递，只查询进程是否存在。
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn signal_pid(pid: i32, signal: i32) {
    // SAFETY: 向已知 pid 发信号；进程已退出时返回错误，回收路径要求幂等。
    unsafe {
        libc::kill(pid, signal);
    }
}

/// 子进程不是组长时这里是空操作，保留以兼容自建进程组的 launcher。
#[cfg(unix)]
fn signal_group(pid: i32, signal: i32) {
    // SAFETY: 同上，负 pid 表示进程组。
    unsafe {
        libc::kill(-pid, signal);
    }
}

#[cfg(unix)]
async fn wait_until_all_exited(pids: &[i32], timeout: Duration) {
    let started = tokio::time::Instant::now();
    while started.elapsed() < timeout {
        if !pids.iter().any(|pid| is_alive(*pid)) {
            return;
        }
        tokio::time::sleep(POSIX_PROCESS_TREE_POLL).await;
    }
}

#[cfg(unix)]
fn unique(pids: impl IntoIterator<Item = i32>) -> Vec<i32> {
    let mut seen = std::collections::HashSet::new();
    pids.into_iter()
        .filter(|pid| *pid > 0 && seen.insert(*pid))
        .collect()
}

#[cfg(unix)]
async fn terminate_posix(pid: i32) -> Result<(), String> {
    if !is_alive(pid) {
        return Ok(());
    }
    let descendants = collect_descendant_pids(pid).await;
    let tree: Vec<i32> = unique(descendants.into_iter().rev().chain([pid]));

    for (signal, wait) in [
        (libc::SIGINT, POSIX_PROCESS_TREE_GRACE),
        (libc::SIGTERM, POSIX_PROCESS_TREE_FORCE),
    ] {
        signal_group(pid, signal);
        for member in &tree {
            signal_pid(*member, signal);
        }
        wait_until_all_exited(&tree, wait).await;
        if !tree.iter().any(|member| is_alive(*member)) {
            return Ok(());
        }
    }

    // 升级期间可能又派生了新后代
    let latest = collect_descendant_pids(pid).await;
    let all: Vec<i32> = unique(latest.into_iter().rev().chain(tree));
    for member in &all {
        if is_alive(*member) {
            signal_pid(*member, libc::SIGKILL);
        }
    }
    signal_group(pid, libc::SIGKILL);
    wait_until_all_exited(&all, POSIX_PROCESS_TREE_VERIFY).await;
    let remaining: Vec<String> = all
        .iter()
        .filter(|member| is_alive(**member))
        .map(ToString::to_string)
        .collect();
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "SIGKILL failed for MCP stdio process tree pid={pid} remaining={}",
            remaining.join(",")
        ))
    }
}

#[cfg(windows)]
async fn terminate_windows(pid: u32) -> Result<(), String> {
    let mut command = tokio::process::Command::new("taskkill");
    command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    nocode_tools::process::hide_console_window_async(&mut command);
    match tokio::time::timeout(WINDOWS_TASKKILL_TIMEOUT, command.status()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!(
            "taskkill failed for MCP stdio process tree pid={pid} status={}",
            status
                .code()
                .map_or("unknown".to_string(), |code| code.to_string())
        )),
        _ => Err(format!(
            "taskkill failed for MCP stdio process tree pid={pid} status=unknown"
        )),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn parses_process_listings() {
        assert_eq!(parse_pid_list("12\n 34\nx\n-1\n"), vec![12, 34]);
        assert_eq!(
            parse_child_pids("  10 1\n 11 10\n 12 10\n bad line\n", 10),
            vec![11, 12]
        );
    }

    #[tokio::test]
    async fn kills_children_and_grandchildren() {
        // sh 派生一个后台 sleep，再前台 sleep：两个后代都要被回收
        let mut child = tokio::process::Command::new("sh")
            .args(["-c", "sleep 60 & echo $!; exec sleep 60"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(stdout));
        let background: i32 = lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let pid = child.id().unwrap();
        assert!(is_alive(background));

        // 把直接子进程回收交给 wait，否则僵尸会一直被 kill(0) 看见
        let reaper = tokio::spawn(async move { child.wait().await });
        terminate_process_tree(pid).await.unwrap();
        reaper.await.unwrap().unwrap();
        wait_until_all_exited(&[background], Duration::from_secs(2)).await;
        assert!(!is_alive(background) || is_zombie(background));
    }

    /// 孤儿后代可能尚未被 init 收养回收，僵尸也算已终止。
    fn is_zombie(pid: i32) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().starts_with('Z'))
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn exited_process_is_a_no_op() {
        let mut child = tokio::process::Command::new("true").spawn().unwrap();
        let pid = child.id().unwrap();
        child.wait().await.unwrap();
        terminate_process_tree(pid).await.unwrap();
    }
}
