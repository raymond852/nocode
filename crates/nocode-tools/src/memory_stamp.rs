//! 记忆文件的来源会话标记。对应原 `memory/origin-session.ts`。
//!
//! Write/Edit 落到记忆根目录下的 `.md` 时，在 frontmatter 的 `metadata` 里补
//! `originSessionId`。原版用 YAML 库改写；这里没有 YAML 依赖，只处理实际出现的两种
//! 形状（缺 `metadata`、块状 `metadata:` 或 `metadata: {}`），其它写法保持原样。

use std::path::Path;

use crate::context::ToolContext;

/// 需要时返回补了标记的内容，否则原样返回。
pub fn stamp_memory_origin(content: &str, path: &Path, ctx: &ToolContext) -> String {
    let (Some(root), Some(session)) = (&ctx.memory_root, &ctx.session_id) else {
        return content.to_string();
    };
    if path.extension().is_none_or(|e| e != "md") || !path.starts_with(root) {
        return content.to_string();
    }
    stamp_frontmatter(content, session).unwrap_or_else(|| content.to_string())
}

fn stamp_frontmatter(content: &str, session: &str) -> Option<String> {
    let (bom, rest) = match content.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", content),
    };
    let (line_ending, body) = if let Some(body) = rest.strip_prefix("---\r\n") {
        ("\r\n", body)
    } else {
        ("\n", rest.strip_prefix("---\n")?)
    };
    let close = find_closing_fence(body)?;
    let frontmatter = &body[..close];
    let after = &body[close..];
    let lines: Vec<&str> = frontmatter
        .split(line_ending)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.iter().any(|line| {
        let t = line.trim_start();
        t.starts_with("originSessionId:")
            && line.starts_with(' ')
            && !t["originSessionId:".len()..]
                .trim()
                .trim_matches(['"', '\''])
                .is_empty()
    }) {
        return None;
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 3);
    let stamp = [
        "  node_type: memory".to_string(),
        format!("  originSessionId: {session}"),
    ];
    let mut stamped = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if !line.starts_with("metadata:") {
            out.push(line.to_string());
            index += 1;
            continue;
        }
        let value = line["metadata:".len()..].trim();
        if !value.is_empty() && value != "{}" {
            return None;
        }
        out.push("metadata:".to_string());
        index += 1;
        out.push(stamp[0].clone());
        while index < lines.len() && lines[index].starts_with(' ') {
            if !lines[index].trim_start().starts_with("node_type:") {
                out.push(lines[index].to_string());
            }
            index += 1;
        }
        out.push(stamp[1].clone());
        stamped = true;
    }
    if !stamped {
        out.push("metadata:".to_string());
        out.extend(stamp);
    }
    Some(format!(
        "{bom}---{line_ending}{}{after}",
        out.join(line_ending)
    ))
}

/// 找到闭合 `---` 之前的换行位置（返回值指向这个换行，保留原有的行尾）。
fn find_closing_fence(body: &str) -> Option<usize> {
    let mut position = 0usize;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            return position.checked_sub(line_break_len(body, position));
        }
        position += line.len();
    }
    None
}

fn line_break_len(body: &str, position: usize) -> usize {
    if body[..position].ends_with("\r\n") {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx(root: &str) -> ToolContext {
        let mut ctx = ToolContext::new("/w");
        ctx.memory_root = Some(PathBuf::from(root));
        ctx.session_id = Some("sess_1".to_string());
        ctx
    }

    #[test]
    fn adds_metadata_when_missing() {
        let out = stamp_memory_origin(
            "---\nname: x\n---\nbody\n",
            Path::new("/m/a.md"),
            &ctx("/m"),
        );
        assert_eq!(
            out,
            "---\nname: x\nmetadata:\n  node_type: memory\n  originSessionId: sess_1\n---\nbody\n"
        );
    }

    #[test]
    fn fills_an_existing_block_and_moves_node_type_first() {
        let out = stamp_memory_origin(
            "---\nmetadata:\n  tag: a\n  node_type: old\ntitle: t\n---\n",
            Path::new("/m/a.md"),
            &ctx("/m"),
        );
        assert_eq!(
            out,
            "---\nmetadata:\n  node_type: memory\n  tag: a\n  originSessionId: sess_1\ntitle: t\n---\n"
        );
    }

    #[test]
    fn an_existing_origin_is_left_alone() {
        let text = "---\nmetadata:\n  originSessionId: old\n---\n";
        assert_eq!(
            stamp_memory_origin(text, Path::new("/m/a.md"), &ctx("/m")),
            text
        );
    }

    #[test]
    fn only_markdown_under_the_memory_root_is_stamped() {
        let text = "---\nname: x\n---\n";
        assert_eq!(
            stamp_memory_origin(text, Path::new("/other/a.md"), &ctx("/m")),
            text
        );
        assert_eq!(
            stamp_memory_origin(text, Path::new("/m/a.txt"), &ctx("/m")),
            text
        );
    }

    #[test]
    fn text_without_frontmatter_is_unchanged() {
        assert_eq!(
            stamp_memory_origin("plain\n", Path::new("/m/a.md"), &ctx("/m")),
            "plain\n"
        );
    }

    #[test]
    fn crlf_frontmatter_keeps_its_line_endings() {
        let out = stamp_memory_origin(
            "---\r\nname: x\r\n---\r\n",
            Path::new("/m/a.md"),
            &ctx("/m"),
        );
        assert_eq!(
            out,
            "---\r\nname: x\r\nmetadata:\r\n  node_type: memory\r\n  originSessionId: sess_1\r\n---\r\n"
        );
    }

    #[test]
    fn inline_metadata_values_are_not_rewritten() {
        let text = "---\nmetadata: {a: 1}\n---\n";
        assert_eq!(
            stamp_memory_origin(text, Path::new("/m/a.md"), &ctx("/m")),
            text
        );
    }
}
