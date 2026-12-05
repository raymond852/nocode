//! Gen UI：对话里内联渲染的交互视图（内置 visualize skill 的宿主一侧）。
//!
//! 对齐原版 `packages/shared/src/node/genUiPaths.ts`、`services/src/gen-ui/` 与
//! `desktop/src/main/pluginSandbox/` 中 Gen UI 的部分：
//! - 模型把 HTML 片段写进 `<数据目录>/visualizations/<会话>/<slug>.html`，回复里写
//!   `::visualize{"path":"…"}`；
//! - 页面经 `/api/sessions/{id}/gen-ui/*` 读文件（[`files`]）、取拼好的沙箱文档（[`frame`]）、
//!   读写 widget 状态（[`state`]）；
//! - 下一轮输入时 widget 的 modelContent 作为不可信数据随 `gen_ui_state` 提醒交给模型。

use std::path::{Path, PathBuf};

pub mod files;
pub mod frame;
pub mod state;

/// `<数据目录>/visualizations`：所有会话的视图片段。
pub const OUTPUT_DIRECTORY: &str = "visualizations";
/// `<数据目录>/gen-ui-state`：widget 状态，按会话分目录。
pub const STATE_DIRECTORY: &str = "gen-ui-state";
/// 内置 visualize skill 的名字；它被关掉时不公告目录。
pub const SKILL_NAME: &str = "visualize";

/// Gen UI 的错误：`NotFound` 对应 404，其余是请求本身不合法（400）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GenUiError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Io(String),
}

impl GenUiError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

/// 所有会话视图片段的根。
pub fn output_root(data_dir: &Path) -> PathBuf {
    data_dir.join(OUTPUT_DIRECTORY)
}

/// 会话 id 能不能直接当路径段：只认字母、数字、`-`、`_`，排除 `..` 之类。
pub fn valid_session_segment(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 200
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 本会话的视图目录；会话 id 不能当路径段时为 None。
pub fn session_output_dir(data_dir: &Path, session_id: &str) -> Option<PathBuf> {
    valid_session_segment(session_id).then(|| output_root(data_dir).join(session_id))
}

/// 本会话的 widget 状态目录。
pub fn session_state_dir(data_dir: &Path, session_id: &str) -> Option<PathBuf> {
    valid_session_segment(session_id).then(|| data_dir.join(STATE_DIRECTORY).join(session_id))
}

/// 建好本会话的视图目录并返回它（公告给模型之前调用，建不了就不公告）。
pub fn ensure_session_output_dir(data_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let dir = session_output_dir(data_dir, session_id)?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// 下一轮输入带上的 widget 状态提醒（原版 `attachGenUiContext`）；没有可带的状态时为 None。
pub fn state_reminder(data_dir: &Path, session_id: &str) -> Option<nocode_providers::Message> {
    let body = state::model_context(data_dir, session_id)?;
    Some(crate::reminders::reminder_message(
        crate::reminders::SOURCE_GEN_UI_STATE,
        &body,
    ))
}

/// 删除会话时一并清掉它的视图片段和 widget 状态。
pub fn remove_session(data_dir: &Path, session_id: &str) {
    for dir in [
        session_output_dir(data_dir, session_id),
        session_state_dir(data_dir, session_id),
    ]
    .into_iter()
    .flatten()
    {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("[gen-ui] failed to remove {}: {e}", dir.display()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_directories_reject_unsafe_ids() {
        let data = Path::new("/data");
        assert_eq!(
            session_output_dir(data, "20260101-000000-abc").unwrap(),
            Path::new("/data/visualizations/20260101-000000-abc")
        );
        assert_eq!(
            session_state_dir(data, "sess_1").unwrap(),
            Path::new("/data/gen-ui-state/sess_1")
        );
        for bad in ["", "..", "a/b", "a\\b", "a.b", "a b"] {
            assert!(session_output_dir(data, bad).is_none(), "{bad}");
            assert!(session_state_dir(data, bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn state_reminder_is_a_user_side_current_turn_reminder() {
        let data = tempfile::tempdir().unwrap();
        assert!(state_reminder(data.path(), "s1").is_none());
        state::set_state(
            data.path(),
            "s1",
            "/v/s1/a.html",
            &state::WidgetState {
                model_content: serde_json::json!({ "n": 1 }),
                private_content: serde_json::Value::Null,
            },
        )
        .unwrap();
        let message = state_reminder(data.path(), "s1").unwrap();
        assert_eq!(
            message.meta.source.as_deref(),
            Some(crate::reminders::SOURCE_GEN_UI_STATE)
        );
        assert!(crate::reminders::is_attachment(&message));
        assert!(!crate::reminders::is_mid_conversation_system_source(
            crate::reminders::SOURCE_GEN_UI_STATE
        ));
        let body = crate::reminders::reminder_body(&message).unwrap();
        assert!(body.contains("<untrusted_gen_ui_state>\n[{\"path\":\"/v/s1/a.html\",\"state\":{\"n\":1}}]\n</untrusted_gen_ui_state>"), "{body}");
    }

    #[test]
    fn removing_a_session_clears_both_directories() {
        let data = tempfile::tempdir().unwrap();
        let out = ensure_session_output_dir(data.path(), "s1").unwrap();
        std::fs::write(out.join("a.html"), "<div></div>").unwrap();
        let state = session_state_dir(data.path(), "s1").unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let other = ensure_session_output_dir(data.path(), "s2").unwrap();
        remove_session(data.path(), "s1");
        assert!(!out.exists() && !state.exists());
        assert!(other.exists());
        // 不存在也不报错
        remove_session(data.path(), "s1");
    }
}
