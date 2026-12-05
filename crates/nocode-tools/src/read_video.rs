//! Read 的视频分支。对应原 `handlers/read-video.ts`：不转码，只校验大小后读成 base64。
//! 模型不支持视频时由请求层换成占位文本。

use std::path::Path;

use base64::Engine;

use crate::context::{ToolImage, ToolOutcome};
use crate::read_image::read_bounded;

const READ_VIDEO_MAX_INPUT_BYTES: u64 = 30 * 1024 * 1024;
const READ_VIDEO_PLACEHOLDER: &str = "Read video";

const VIDEO_MIME_BY_EXTENSION: &[(&str, &str)] = &[
    (".mp4", "video/mp4"),
    (".m4v", "video/x-m4v"),
    (".mov", "video/quicktime"),
    (".webm", "video/webm"),
    (".mkv", "video/x-matroska"),
    (".avi", "video/x-msvideo"),
];

pub fn infer_video_mime(path: &Path) -> Option<&'static str> {
    let lower = path.to_string_lossy().to_lowercase();
    VIDEO_MIME_BY_EXTENSION
        .iter()
        .find(|(extension, _)| lower.ends_with(extension))
        .map(|(_, mime)| *mime)
}

pub async fn read_video_file(path: &Path, mime: &'static str) -> ToolOutcome {
    let task_path = path.to_path_buf();
    let joined =
        tokio::task::spawn_blocking(move || read_bounded(&task_path, READ_VIDEO_MAX_INPUT_BYTES))
            .await;
    match joined {
        // 空视频会生成空 data URL，随后被丢弃，但 Read 已宣告成功
        Ok(Ok(bytes)) if bytes.is_empty() => ToolOutcome::err("Cannot read an empty video file."),
        Ok(Ok(bytes)) => ToolOutcome::ok(READ_VIDEO_PLACEHOLDER).with_images(vec![ToolImage {
            media_type: mime.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }]),
        Ok(Err(message)) => ToolOutcome::err(message),
        Err(error) => ToolOutcome::err(format!("video read task failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extensions_map_to_supported_mime_types() {
        assert_eq!(infer_video_mime(Path::new("a.MP4")), Some("video/mp4"));
        assert_eq!(
            infer_video_mime(Path::new("a.mov")),
            Some("video/quicktime")
        );
        assert_eq!(
            infer_video_mime(Path::new("a.mkv")),
            Some("video/x-matroska")
        );
        assert_eq!(infer_video_mime(Path::new("a.flv")), None);
    }

    #[tokio::test]
    async fn video_is_returned_as_media() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("clip.webm");
        std::fs::write(&path, b"abc").unwrap();
        let out = read_video_file(&path, "video/webm").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, "Read video");
        assert_eq!(
            out.images,
            vec![ToolImage {
                media_type: "video/webm".into(),
                data: "YWJj".into()
            }]
        );
    }

    #[tokio::test]
    async fn empty_and_oversized_videos_fail() {
        let dir = tempdir().unwrap();
        let empty = dir.path().join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            read_video_file(&empty, "video/mp4").await.output,
            "Cannot read an empty video file."
        );

        let large = dir.path().join("large.mp4");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(READ_VIDEO_MAX_INPUT_BYTES + 1).unwrap();
        let out = read_video_file(&large, "video/mp4").await;
        assert!(!out.ok);
        assert!(
            out.output.contains("exceeds maximum allowed size (30MB)"),
            "{}",
            out.output
        );
    }
}
