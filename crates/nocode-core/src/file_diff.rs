//! Write / Edit 改动前后的行级 diff：工具卡的 +/- 计数和补丁正文
//! （对齐原版 `createStructuredPatch`：整文件对比，上下文 3 行）。

use std::path::{Path, PathBuf};

use nocode_protocol::FileDiff;
use serde_json::{json, Map, Value};

use crate::checkpoints::{mutated_file, resolve_path};

/// 工具结果消息 `meta.data` 里按调用 id 存的 diff，重新打开会话时前端从这里取。
pub const FILE_DIFFS_KEY: &str = "fileDiffs";

/// 任一侧超过这个大小就不算，前端退回按入参估算。
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// 去掉首尾相同行后，中段行数和编辑距离的上限；超过时中段整体算替换。
const MAX_MIDDLE_LINES: usize = 20_000;
const MAX_EDIT_DISTANCE: usize = 1_000;
const MAX_PATCH_LINES: usize = 2_000;
const MAX_PATCH_BYTES: usize = 200 * 1024;
const CONTEXT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// 改文件的调用执行前的内容。
pub(crate) struct Before {
    path: PathBuf,
    content: Option<String>,
}

/// 执行前调用。不是改文件的工具、读不出文本或文件过大时是 None。
pub(crate) fn before(tool: &str, input: &Value, cwd: &Path) -> Option<Before> {
    let path = resolve_path(cwd, mutated_file(tool, input)?);
    let content = read_bounded(&path).ok()?;
    Some(Before { path, content })
}

impl Before {
    /// 执行成功后调用，和现在的内容对比；文件被删掉时整段算删除。
    pub(crate) fn diff(self) -> Option<FileDiff> {
        let after = read_bounded(&self.path).ok()?;
        if self.content.is_none() && after.is_none() {
            return None;
        }
        Some(diff_text(
            self.content.as_deref().unwrap_or(""),
            after.as_deref().unwrap_or(""),
        ))
    }
}

/// 不存在是 `Ok(None)`；过大或不是 UTF-8 是错误。
fn read_bounded(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_FILE_BYTES => {
            Err(std::io::Error::other("file too large to diff"))
        }
        Ok(_) => std::fs::read_to_string(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 一批工具结果的 diff，写进结果消息的 `meta.data`。
pub(crate) fn message_data(diffs: Vec<(String, FileDiff)>) -> Value {
    let map: Map<String, Value> = diffs
        .into_iter()
        .filter_map(|(id, diff)| Some((id, serde_json::to_value(diff).ok()?)))
        .collect();
    json!({ FILE_DIFFS_KEY: map })
}

/// 结尾换行不算一行（与前端 `textLines` 一致）。
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

pub(crate) fn diff_text(before: &str, after: &str) -> FileDiff {
    let a = lines(before);
    let b = lines(after);
    let ops = edit_script(&a, &b);
    let count = |want: Op| ops.iter().filter(|op| **op == want).count() as u32;
    let (patch, truncated) = unified(&a, &b, &ops);
    FileDiff {
        additions: count(Op::Insert),
        deletions: count(Op::Delete),
        patch,
        truncated,
    }
}

/// 首尾相同行直接算相等，中段走 Myers；中段太长或差得太远时整体替换。
fn edit_script(a: &[&str], b: &[&str]) -> Vec<Op> {
    let head = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mid_a = &a[head..a.len() - tail];
    let mid_b = &b[head..b.len() - tail];
    let middle = if mid_a.len() + mid_b.len() <= MAX_MIDDLE_LINES {
        myers(mid_a, mid_b, MAX_EDIT_DISTANCE)
    } else {
        None
    };
    let middle = middle.unwrap_or_else(|| {
        let mut ops = vec![Op::Delete; mid_a.len()];
        ops.resize(mid_a.len() + mid_b.len(), Op::Insert);
        ops
    });
    let mut ops = vec![Op::Equal; head];
    ops.extend(middle);
    ops.resize(ops.len() + tail, Op::Equal);
    ops
}

/// Myers O(ND) 最短编辑脚本；编辑距离超过 `max_d` 时返回 None。
fn myers(a: &[&str], b: &[&str], max_d: usize) -> Option<Vec<Op>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max = (a.len() + b.len()).min(max_d) as isize;
    let offset = max + 1;
    let mut v = vec![0isize; 2 * offset as usize + 1];
    // trace[d]：第 d 步开始前 v 在对角线 [-d-1, d+1] 上的值，回溯只用到这一段
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max {
        trace.push(v[(offset - d - 1) as usize..=(offset + d + 1) as usize].to_vec());
        for k in (-d..=d).step_by(2) {
            let at = (offset + k) as usize;
            let mut x = if k == -d || (k != d && v[at - 1] < v[at + 1]) {
                v[at + 1]
            } else {
                v[at - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[at] = x;
            if x >= n && y >= m {
                return Some(backtrack(&trace, n, m, d));
            }
        }
    }
    None
}

fn backtrack(trace: &[Vec<isize>], n: isize, m: isize, last: isize) -> Vec<Op> {
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=last).rev() {
        let window = &trace[d as usize];
        let at = |k: isize| window[(k + d + 1) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && at(k - 1) < at(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = at(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Equal);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            ops.push(if x == prev_x { Op::Insert } else { Op::Delete });
        }
        x = prev_x;
        y = prev_y;
    }
    ops.reverse();
    ops
}

/// 按上下文 3 行切 hunk；相隔不超过 6 行的改动并进同一个 hunk。
fn unified(a: &[&str], b: &[&str], ops: &[Op]) -> (String, bool) {
    // 每个 op 之前已走过的旧/新行数
    let mut old_at = Vec::with_capacity(ops.len() + 1);
    let mut new_at = Vec::with_capacity(ops.len() + 1);
    let (mut old, mut new) = (0usize, 0usize);
    for op in ops {
        old_at.push(old);
        new_at.push(new);
        match op {
            Op::Equal => {
                old += 1;
                new += 1;
            }
            Op::Delete => old += 1,
            Op::Insert => new += 1,
        }
    }
    old_at.push(old);
    new_at.push(new);

    let changes: Vec<usize> = (0..ops.len()).filter(|&i| ops[i] != Op::Equal).collect();
    let mut out = String::new();
    let mut written = 0usize;
    let mut i = 0;
    while i < changes.len() {
        let start = changes[i].saturating_sub(CONTEXT);
        let mut last = changes[i];
        let mut j = i + 1;
        while j < changes.len() && changes[j] - last <= 2 * CONTEXT + 1 {
            last = changes[j];
            j += 1;
        }
        let end = (last + CONTEXT + 1).min(ops.len());
        let old_len = old_at[end] - old_at[start];
        let new_len = new_at[end] - new_at[start];
        // 空的一侧按惯例写它前面那一行的行号
        let old_start = old_at[start] + usize::from(old_len > 0);
        let new_start = new_at[start] + usize::from(new_len > 0);
        out.push_str(&format!(
            "@@ -{old_start},{old_len} +{new_start},{new_len} @@\n"
        ));
        for k in start..end {
            if written >= MAX_PATCH_LINES || out.len() >= MAX_PATCH_BYTES {
                return (out, true);
            }
            let (sign, text) = match ops[k] {
                Op::Equal => (' ', a[old_at[k]]),
                Op::Delete => ('-', a[old_at[k]]),
                Op::Insert => ('+', b[new_at[k]]),
            };
            out.push(sign);
            out.push_str(text);
            out.push('\n');
            written += 1;
        }
        i = j;
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn new_file_is_all_additions() {
        let diff = diff_text("", "a\nb\n");
        assert_eq!((diff.additions, diff.deletions), (2, 0));
        assert_eq!(diff.patch, "@@ -0,0 +1,2 @@\n+a\n+b\n");
        assert!(!diff.truncated);
    }

    #[test]
    fn one_changed_line_counts_once_with_context() {
        let before = numbered(10);
        let after = before.replace("line 5\n", "line five\n");
        let diff = diff_text(&before, &after);
        assert_eq!((diff.additions, diff.deletions), (1, 1));
        assert_eq!(
            diff.patch,
            "@@ -2,7 +2,7 @@\n line 2\n line 3\n line 4\n-line 5\n+line five\n line 6\n line 7\n line 8\n"
        );
    }

    #[test]
    fn far_apart_changes_get_their_own_hunks() {
        let before = numbered(30);
        let after = before
            .replace("line 3\n", "")
            .replace("line 25\n", "line 25\nextra\n");
        let diff = diff_text(&before, &after);
        assert_eq!((diff.additions, diff.deletions), (1, 1));
        let headers: Vec<&str> = diff.patch.lines().filter(|l| l.starts_with("@@")).collect();
        assert_eq!(headers, ["@@ -1,6 +1,5 @@", "@@ -23,6 +22,7 @@"]);
    }

    #[test]
    fn close_changes_share_a_hunk() {
        let before = numbered(20);
        let after = before
            .replace("line 5\n", "five\n")
            .replace("line 11\n", "eleven\n");
        let diff = diff_text(&before, &after);
        assert_eq!(
            diff.patch.lines().filter(|l| l.starts_with("@@")).count(),
            1
        );
        assert_eq!((diff.additions, diff.deletions), (2, 2));
    }

    #[test]
    fn rewrite_counts_real_changes_not_whole_file() {
        let before = numbered(200);
        let after: String = (1..=200)
            .map(|i| {
                if i % 50 == 0 {
                    format!("changed {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect();
        let diff = diff_text(&before, &after);
        assert_eq!((diff.additions, diff.deletions), (4, 4));
    }

    #[test]
    fn deleting_everything_and_edge_newlines() {
        let diff = diff_text("a\nb\n", "");
        assert_eq!((diff.additions, diff.deletions), (0, 2));
        assert_eq!(diff.patch, "@@ -1,2 +0,0 @@\n-a\n-b\n");
        let same = diff_text("a\nb", "a\nb\n");
        assert_eq!((same.additions, same.deletions), (0, 0));
        assert!(same.patch.is_empty());
    }

    #[test]
    fn edit_script_is_minimal_and_reconstructs_both_sides() {
        let a = lines("a\nb\nc\na\nb\nb\na\n");
        let b = lines("c\nb\na\nb\na\nc\n");
        let ops = edit_script(&a, &b);
        let changes = ops.iter().filter(|op| **op != Op::Equal).count();
        assert_eq!(changes, 5);
        let (mut i, mut j) = (0, 0);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for op in ops {
            match op {
                Op::Equal => {
                    assert_eq!(a[i], b[j]);
                    old.push(a[i]);
                    new.push(b[j]);
                    i += 1;
                    j += 1;
                }
                Op::Delete => {
                    old.push(a[i]);
                    i += 1;
                }
                Op::Insert => {
                    new.push(b[j]);
                    j += 1;
                }
            }
        }
        assert_eq!((old, new), (a, b));
    }

    #[test]
    fn too_different_falls_back_to_replacing_the_middle() {
        let before: String = (0..1500).map(|i| format!("a{i}\n")).collect();
        let after: String = (0..1500).map(|i| format!("b{i}\n")).collect();
        let diff = diff_text(&before, &after);
        assert_eq!((diff.additions, diff.deletions), (1500, 1500));
        assert!(diff.truncated);
        assert!(diff.patch.lines().count() <= MAX_PATCH_LINES + 1);
    }

    #[test]
    fn capture_reads_before_and_after_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let input = json!({ "file_path": "a.txt", "old_string": "two", "new_string": "2" });
        let captured = before("Edit", &input, dir.path()).unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\n2\n").unwrap();
        let diff = captured.diff().unwrap();
        assert_eq!((diff.additions, diff.deletions), (1, 1));
        assert!(before("Read", &input, dir.path()).is_none());
        let created = before("Write", &json!({ "file_path": "new.txt" }), dir.path()).unwrap();
        std::fs::write(dir.path().join("new.txt"), "x\n").unwrap();
        assert_eq!(created.diff().unwrap().additions, 1);
    }

    #[test]
    fn message_data_is_keyed_by_call_id() {
        let data = message_data(vec![("toolu_1".into(), diff_text("", "a\n"))]);
        assert_eq!(data[FILE_DIFFS_KEY]["toolu_1"]["additions"], 1);
        assert_eq!(data[FILE_DIFFS_KEY]["toolu_1"].get("truncated"), None);
    }
}
