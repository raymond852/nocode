//! 请求级媒体策略：先按模型能力把不支持的媒体换成文本，再按聚合预算裁剪历史媒体。
//!
//! 对应原 `core/src/runtime/helpers/{media-budget,media-capability,compact-media}.ts`
//! 与 `contracts/src/model/media-policy.ts`。两步必须串在同一个请求边界上。

use std::collections::HashSet;

use nocode_providers::catalog::InputFormat;
use nocode_providers::{attachment_placeholder, ContentBlock, ImageData, Message, Role};

use crate::reminders;

/// 所有媒体统一按编码后的体积计入，为正文等非媒体内容预留空间。
pub const DEFAULT_MODEL_REQUEST_MEDIA_BUDGET_BYTES: usize = 40 * 1024 * 1024;
pub const MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR_CODE: &str =
    "MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE";
pub const MEDIA_BUDGET_CURRENT_ATTACHMENT_TOO_LARGE_ERROR: &str =
    "Current attachments are too large to send. Remove or compress attachments and try again.";

const MEDIA_OMITTED_NOTE: &str =
    "[Media omitted from provider request to keep the request body under the configured media budget.]";

/// 媒体在消息里的位置；工具图片多一层下标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MediaKey {
    message: usize,
    block: usize,
    tool_image: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct MediaRef {
    key: MediaKey,
    request_bytes: usize,
    protected: bool,
}

/// 当前输入本身放不下。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentMediaTooLarge;

fn data_url_bytes(media_type: &str, data: &str) -> usize {
    "data:;base64,".len() + media_type.len() + data.len()
}

fn is_real_user(message: &Message) -> bool {
    message.role == Role::User
        && message.meta.source.is_none()
        && !reminders::is_tool_result_message(message)
        && !message.text().trim_start().starts_with("<system-reminder>")
}

/// 最近一条真实用户消息的媒体受保护：公告和摘要都不算。
fn latest_real_user_index(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(is_real_user)
}

fn collect_media(messages: &[Message], latest_user: Option<usize>) -> Vec<MediaRef> {
    let mut media = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        let protected = latest_user == Some(message_index);
        for (block_index, block) in message.content.iter().enumerate() {
            let mut push = |tool_image: Option<usize>, request_bytes: usize| {
                media.push(MediaRef {
                    key: MediaKey {
                        message: message_index,
                        block: block_index,
                        tool_image,
                    },
                    request_bytes,
                    protected,
                });
            };
            match block {
                ContentBlock::Image {
                    media_type, data, ..
                }
                | ContentBlock::File {
                    media_type, data, ..
                } => {
                    push(None, data_url_bytes(media_type, data));
                }
                ContentBlock::ToolResult { images, .. } => {
                    for (index, image) in images.iter().enumerate() {
                        push(Some(index), data_url_bytes(&image.media_type, &image.data));
                    }
                }
                _ => {}
            }
        }
    }
    media
}

fn block_placeholder(block: &ContentBlock) -> Option<String> {
    match block {
        ContentBlock::Image {
            media_type, name, ..
        }
        | ContentBlock::File {
            media_type, name, ..
        } => Some(attachment_placeholder(media_type, name.as_deref())),
        _ => None,
    }
}

fn append_tool_text(content: &mut String, text: &str) {
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(text);
}

/// 工具图片按判定拆开：留下的还是媒体，换掉的文本追加到结果正文。
fn replace_tool_images(
    content: &mut String,
    images: &mut Vec<ImageData>,
    mut replacement: impl FnMut(usize, &ImageData) -> Option<String>,
) {
    let mut kept = Vec::with_capacity(images.len());
    for (index, image) in std::mem::take(images).into_iter().enumerate() {
        match replacement(index, &image) {
            Some(text) => append_tool_text(content, &text),
            None => kept.push(image),
        }
    }
    *images = kept;
}

fn unsupported_kind(
    media_type: &str,
    is_image_block: bool,
    format: &InputFormat,
) -> Option<&'static str> {
    let lower = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if is_image_block {
        return (!format.supports_image).then_some("image input");
    }
    if lower.starts_with("video/") {
        return (!format.supports_video).then_some("video input");
    }
    (lower == "application/pdf" && !format.supports_pdf).then_some("PDF input")
}

fn unsupported_text(placeholder: &str, kind: &str) -> String {
    format!("{placeholder}\n[Media omitted from provider request because the selected model does not support {kind}.]")
}

/// 模型不支持的媒体换成文本。
pub fn project_for_input_format(messages: &mut [Message], format: &InputFormat) {
    if format.supports_image && format.supports_pdf && format.supports_video {
        return;
    }
    for message in messages {
        for block in &mut message.content {
            if let ContentBlock::ToolResult {
                content, images, ..
            } = block
            {
                replace_tool_images(content, images, |_, image| {
                    let kind = unsupported_kind(&image.media_type, !image.is_video(), format)?;
                    Some(unsupported_text(
                        &attachment_placeholder(&image.media_type, None),
                        kind,
                    ))
                });
                continue;
            }
            let kind = match &*block {
                ContentBlock::Image { media_type, .. } => {
                    unsupported_kind(media_type, true, format)
                }
                ContentBlock::File { media_type, .. } => {
                    unsupported_kind(media_type, false, format)
                }
                _ => None,
            };
            if let (Some(kind), Some(placeholder)) = (kind, block_placeholder(block)) {
                *block = ContentBlock::Text {
                    text: unsupported_text(&placeholder, kind),
                };
            }
        }
    }
}

fn omitted_text(placeholder: &str) -> String {
    let placeholder = if placeholder.is_empty() {
        "[Attached media]"
    } else {
        placeholder
    };
    format!("{placeholder}\n{MEDIA_OMITTED_NOTE}")
}

/// 总量超预算时保留当前输入，历史媒体从新到旧放入，放不下的换成提示。
pub fn project_for_media_budget(
    messages: &mut [Message],
    max_bytes: usize,
) -> Result<(), CurrentMediaTooLarge> {
    let media = collect_media(messages, latest_real_user_index(messages));
    let total: usize = media.iter().map(|item| item.request_bytes).sum();
    if total <= max_bytes {
        return Ok(());
    }
    let protected_bytes: usize = media
        .iter()
        .filter(|item| item.protected)
        .map(|item| item.request_bytes)
        .sum();
    if protected_bytes > max_bytes {
        return Err(CurrentMediaTooLarge);
    }

    let mut retained: HashSet<MediaKey> = media
        .iter()
        .filter(|item| item.protected)
        .map(|item| item.key)
        .collect();
    let mut remaining = max_bytes - protected_bytes;
    // collect_media 按出现顺序，反向就是从新到旧
    for item in media.iter().rev().filter(|item| !item.protected) {
        if item.request_bytes <= remaining {
            retained.insert(item.key);
            remaining -= item.request_bytes;
        }
    }

    for item in media.iter().filter(|item| !retained.contains(&item.key)) {
        let block = &mut messages[item.key.message].content[item.key.block];
        if item.key.tool_image.is_none() {
            if let Some(placeholder) = block_placeholder(block) {
                *block = ContentBlock::Text {
                    text: omitted_text(&placeholder),
                };
            }
        }
    }
    for (message_index, message) in messages.iter_mut().enumerate() {
        for (block_index, block) in message.content.iter_mut().enumerate() {
            let ContentBlock::ToolResult {
                content, images, ..
            } = block
            else {
                continue;
            };
            replace_tool_images(content, images, |index, image| {
                let key = MediaKey {
                    message: message_index,
                    block: block_index,
                    tool_image: Some(index),
                };
                (!retained.contains(&key))
                    .then(|| omitted_text(&attachment_placeholder(&image.media_type, None)))
            });
        }
    }
    Ok(())
}

/// 请求前的媒体策略；`input_format` 缺失时不做能力降级。
pub fn project_for_model(
    messages: &mut [Message],
    input_format: Option<&InputFormat>,
) -> Result<(), CurrentMediaTooLarge> {
    if let Some(format) = input_format {
        project_for_input_format(messages, format);
    }
    project_for_media_budget(messages, DEFAULT_MODEL_REQUEST_MEDIA_BUDGET_BYTES)
}

/// 压缩请求遇到媒体过大时的重试投影：通用预算文案会污染摘要，这里只留类型占位。
pub fn replace_media_for_compact_retry(messages: &mut [Message]) {
    for message in messages {
        for block in &mut message.content {
            match block {
                ContentBlock::Image { .. } => {
                    *block = ContentBlock::Text {
                        text: "[image]".into(),
                    }
                }
                ContentBlock::File { media_type, .. } => {
                    let placeholder = if media_type.to_ascii_lowercase().starts_with("video/") {
                        "[video]"
                    } else {
                        "[document]"
                    };
                    *block = ContentBlock::Text {
                        text: placeholder.into(),
                    };
                }
                ContentBlock::ToolResult {
                    content, images, ..
                } => {
                    replace_tool_images(content, images, |_, image| {
                        Some(if image.is_video() {
                            "[video]".into()
                        } else {
                            "[image]".into()
                        })
                    });
                }
                _ => {}
            }
        }
    }
}

/// provider 返回的错误是否表示媒体过大。
pub fn is_media_too_large_error(error: &nocode_providers::ProviderError) -> bool {
    const MARKERS: [&str; 4] = [
        "media_too_large",
        "media_payload_too_large",
        "image_too_large",
        "document_too_large",
    ];
    if let nocode_providers::ProviderError::Provider {
        code: Some(code), ..
    } = error
    {
        if MARKERS.contains(&code.trim().to_lowercase().as_str()) {
            return true;
        }
    }
    let message = error.to_string().to_lowercase();
    MARKERS.iter().any(|marker| message.contains(marker))
        || ((message.contains("media")
            || message.contains("image")
            || message.contains("document"))
            && (message.contains("too large") || message.contains("exceed")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nocode_providers::message_source;

    fn image(name: Option<&str>, size: usize) -> ContentBlock {
        ContentBlock::Image {
            media_type: "image/png".into(),
            data: "a".repeat(size),
            name: name.map(str::to_string),
        }
    }

    fn user(content: Vec<ContentBlock>) -> Message {
        Message::new(Role::User, content)
    }

    fn tool_image(size: usize) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: "t".into(),
            content: "shot".into(),
            is_error: false,
            images: vec![ImageData {
                media_type: "image/png".into(),
                data: "b".repeat(size),
            }],
        }
    }

    fn format(image: bool, pdf: bool, video: bool) -> InputFormat {
        InputFormat {
            supports_text: true,
            supports_image: image,
            supports_pdf: pdf,
            supports_video: video,
            supports_audio: false,
        }
    }

    #[test]
    fn unsupported_media_degrades_per_input_format() {
        let mut messages = vec![
            user(vec![
                image(Some("shot.png"), 4),
                ContentBlock::File {
                    media_type: "application/pdf".into(),
                    data: "p".into(),
                    name: Some("doc.pdf".into()),
                },
                ContentBlock::File {
                    media_type: "video/mp4".into(),
                    data: "v".into(),
                    name: None,
                },
            ]),
            user(vec![tool_image(4)]),
        ];
        project_for_input_format(&mut messages, &format(false, false, true));
        assert_eq!(
            messages[0].content[0],
            ContentBlock::Text {
                text: "[Attached image/png: shot.png]\n[Media omitted from provider request because the selected model does not support image input.]".into()
            }
        );
        assert_eq!(
            messages[0].content[1],
            ContentBlock::Text {
                text: "[Attached application/pdf: doc.pdf]\n[Media omitted from provider request because the selected model does not support PDF input.]".into()
            }
        );
        assert!(matches!(messages[0].content[2], ContentBlock::File { .. }));
        let ContentBlock::ToolResult {
            content, images, ..
        } = &messages[1].content[0]
        else {
            panic!()
        };
        assert!(images.is_empty());
        assert_eq!(
            content,
            "shot\n\n[Attached image/png]\n[Media omitted from provider request because the selected model does not support image input.]"
        );
    }

    #[test]
    fn budget_keeps_the_current_input_and_newest_history() {
        let mut messages = vec![
            user(vec![image(Some("old"), 60)]),
            user(vec![image(Some("new"), 40)]),
            user(vec![tool_image(1_000)]),
            user(vec![
                ContentBlock::Text {
                    text: "look".into(),
                },
                image(Some("now"), 40),
            ]),
        ];
        project_for_media_budget(&mut messages, 130).unwrap();
        assert_eq!(
            messages[0].content[0],
            ContentBlock::Text {
                text: format!("[Attached image/png: old]\n{MEDIA_OMITTED_NOTE}")
            }
        );
        assert!(matches!(messages[1].content[0], ContentBlock::Image { .. }));
        assert!(matches!(messages[3].content[1], ContentBlock::Image { .. }));
        let ContentBlock::ToolResult {
            content, images, ..
        } = &messages[2].content[0]
        else {
            panic!()
        };
        assert!(images.is_empty());
        assert!(content.ends_with(MEDIA_OMITTED_NOTE), "{content}");
    }

    #[test]
    fn current_input_over_budget_is_an_error() {
        let mut messages = vec![user(vec![image(None, 500)])];
        assert_eq!(
            project_for_media_budget(&mut messages, 100),
            Err(CurrentMediaTooLarge)
        );
    }

    #[test]
    fn reminders_and_summaries_are_not_the_current_input() {
        let reminder = crate::reminders::wrap_reminder("x");
        let messages = vec![
            user(vec![image(None, 10)]),
            Message::user_text("summary").with_source(message_source::COMPACT_SUMMARY),
            Message::user_text(reminder),
        ];
        assert_eq!(latest_real_user_index(&messages), Some(0));
    }

    #[test]
    fn under_budget_nothing_changes() {
        let mut messages = vec![user(vec![image(None, 10)]), user(vec![tool_image(10)])];
        let before: Vec<Vec<ContentBlock>> = messages.iter().map(|m| m.content.clone()).collect();
        project_for_media_budget(&mut messages, 1_000).unwrap();
        let after: Vec<Vec<ContentBlock>> = messages.iter().map(|m| m.content.clone()).collect();
        assert_eq!(after, before);
    }

    #[test]
    fn compact_retry_uses_bare_placeholders() {
        let mut messages = vec![user(vec![
            image(None, 1),
            ContentBlock::File {
                media_type: "video/mp4".into(),
                data: "v".into(),
                name: None,
            },
            ContentBlock::File {
                media_type: "application/pdf".into(),
                data: "p".into(),
                name: None,
            },
            tool_image(1),
        ])];
        replace_media_for_compact_retry(&mut messages);
        assert_eq!(
            messages[0].content[0],
            ContentBlock::Text {
                text: "[image]".into()
            }
        );
        assert_eq!(
            messages[0].content[1],
            ContentBlock::Text {
                text: "[video]".into()
            }
        );
        assert_eq!(
            messages[0].content[2],
            ContentBlock::Text {
                text: "[document]".into()
            }
        );
        let ContentBlock::ToolResult {
            content, images, ..
        } = &messages[0].content[3]
        else {
            panic!()
        };
        assert!(images.is_empty());
        assert_eq!(content, "shot\n\n[image]");
    }

    #[test]
    fn media_too_large_errors_are_recognized() {
        let error = nocode_providers::ProviderError::Http {
            status: 400,
            body: "image exceeds 5 MB maximum".into(),
        };
        assert!(is_media_too_large_error(&error));
        let error = nocode_providers::ProviderError::Provider {
            code: Some("media_payload_too_large".into()),
            message: "x".into(),
        };
        assert!(is_media_too_large_error(&error));
        let error = nocode_providers::ProviderError::Http {
            status: 400,
            body: "bad tool".into(),
        };
        assert!(!is_media_too_large_error(&error));
    }
}
