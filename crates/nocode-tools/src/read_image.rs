//! Read 的图片分支。对应原 `handlers/read-image.ts` 与 `adapters/image/*`。
//!
//! 把图片压到模型预算内：先保留原格式，放不下就缩放，再不行转 JPEG 逐档降质。
//! WebP 没有解码依赖，符合预算原样透传，超出直接报错（与原版一致）。

use std::io::Cursor;
use std::path::Path;

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ImageEncoder, ImageFormat};

use crate::context::{ToolImage, ToolOutcome};
use crate::read::READ_MAX_OUTPUT_TOKENS;
use crate::text_io::format_file_size;

const READ_IMAGE_MAX_BASE64_BYTES: u64 = 5 * 1024 * 1024;
const READ_IMAGE_TARGET_BYTES: u64 = READ_IMAGE_MAX_BASE64_BYTES * 3 / 4;
const READ_IMAGE_MAX_DIMENSION: u32 = 2000;
const READ_IMAGE_MAX_INPUT_BYTES: u64 = 20 * 1024 * 1024;
const READ_IMAGE_TOKEN_TO_BASE64_CHAR_RATIO: f64 = 0.125;

const JPEG_QUALITY_STEPS: [u8; 4] = [80, 60, 40, 20];
const PROGRESSIVE_SCALE_FACTORS: [f64; 3] = [0.75, 0.5, 0.25];
const AGGRESSIVE_JPEG_MAX_EDGES: [u32; 6] = [1000, 800, 600, 400, 300, 200];

/// 图片结果的文本部分。提示词缓存要求内容不随缩放变化，所以不写尺寸；Anthropic
/// 又不接受空文本块，这里给原版图片来源的占位名。
const READ_IMAGE_PLACEHOLDER: &str = "Read image";

pub fn infer_image_mime(path: &Path) -> Option<&'static str> {
    let lower = path.to_string_lossy().to_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else {
        None
    }
}

/// 读取图片并压到模型预算内。
pub async fn read_image_file(path: &Path, mime: &'static str) -> ToolOutcome {
    let path = path.to_path_buf();
    let joined = tokio::task::spawn_blocking(move || load_image(&path, mime)).await;
    match joined {
        Ok(Ok(prepared)) => {
            let data = base64::engine::general_purpose::STANDARD.encode(&prepared.data);
            ToolOutcome::ok(READ_IMAGE_PLACEHOLDER).with_images(vec![ToolImage {
                media_type: prepared.media_type.to_string(),
                data,
            }])
        }
        Ok(Err(message)) => ToolOutcome::err(message),
        Err(e) => ToolOutcome::err(format!("image read task failed: {e}")),
    }
}

fn load_image(path: &Path, mime: &'static str) -> Result<PreparedImage, String> {
    let bytes = read_bounded(path, READ_IMAGE_MAX_INPUT_BYTES)?;
    prepare_for_model(bytes, mime, &ImageBudget::for_read())
}

pub(crate) fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let shown = path.display();
    let info =
        std::fs::metadata(path).map_err(|e| crate::text_io::map_io_error(e, path).message)?;
    if info.is_dir() {
        return Err(format!("Cannot read directory as binary file: {shown}"));
    }
    if !info.is_file() {
        return Err(format!("Cannot read non-file path as binary: {shown}"));
    }
    if info.len() > max_bytes {
        return Err(format!(
            "File content ({}) exceeds maximum allowed size ({}). Use a smaller file.",
            format_file_size(info.len()),
            format_file_size(max_bytes)
        ));
    }
    let file =
        std::fs::File::open(path).map_err(|e| crate::text_io::map_io_error(e, path).message)?;
    let mut buffer = Vec::with_capacity(info.len() as usize);
    // stat 之后文件可能还在增长，读取本身也要有界
    file.take(max_bytes + 1)
        .read_to_end(&mut buffer)
        .map_err(|e| crate::text_io::map_io_error(e, path).message)?;
    if buffer.len() as u64 > max_bytes {
        return Err(format!(
            "File content exceeds maximum allowed size ({}). Use a smaller file.",
            format_file_size(max_bytes)
        ));
    }
    Ok(buffer)
}

#[derive(Debug, Clone, Copy)]
struct ImageBudget {
    max_base64_bytes: u64,
    max_raw_bytes: u64,
    max_tokens: u64,
    max_dimension: u32,
}

impl ImageBudget {
    fn for_read() -> Self {
        Self {
            max_base64_bytes: READ_IMAGE_MAX_BASE64_BYTES,
            max_raw_bytes: READ_IMAGE_TARGET_BYTES,
            max_tokens: READ_MAX_OUTPUT_TOKENS,
            max_dimension: READ_IMAGE_MAX_DIMENSION,
        }
    }

    fn fits(&self, data: &[u8]) -> bool {
        let raw = data.len() as u64;
        let base64_bytes = raw.div_ceil(3) * 4;
        raw <= self.max_raw_bytes
            && base64_bytes <= self.max_base64_bytes
            && (base64_bytes as f64 * READ_IMAGE_TOKEN_TO_BASE64_CHAR_RATIO).ceil() as u64
                <= self.max_tokens
    }
}

struct PreparedImage {
    data: Vec<u8>,
    media_type: &'static str,
}

/// 按 Read 的图片预算压缩（PDF 页面渲染结果用）。
pub(crate) fn prepare_read_image(
    bytes: Vec<u8>,
    mime: &'static str,
) -> Result<(Vec<u8>, String), String> {
    let prepared = prepare_for_model(bytes, mime, &ImageBudget::for_read())?;
    Ok((prepared.data, prepared.media_type.to_string()))
}

/// 按魔数判定真实类型，扩展名只在认不出时兜底。
pub(crate) fn detect_media_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        return Some("image/png");
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if data.starts_with(&[0x47, 0x49, 0x46]) {
        return Some("image/gif");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn prepare_for_model(
    input: Vec<u8>,
    mime: &'static str,
    budget: &ImageBudget,
) -> Result<PreparedImage, String> {
    if input.is_empty() {
        return Err("Image file is empty (0 bytes)".to_string());
    }
    let source = detect_media_type(&input).unwrap_or(mime);
    if source == "image/webp" {
        if !budget.fits(&input) {
            return Err(
                "WebP image exceeds the model image budget and the current image adapter cannot transcode WebP"
                    .to_string(),
            );
        }
        return Ok(PreparedImage {
            data: input,
            media_type: "image/webp",
        });
    }
    let image =
        image::load_from_memory(&input).map_err(|_| "Unable to decode image data".to_string())?;
    if longest_edge(&image) <= budget.max_dimension && budget.fits(&input) {
        return Ok(PreparedImage {
            data: input,
            media_type: source,
        });
    }
    find_first_fitting_candidate(&image, source, budget).ok_or_else(|| {
        format!(
            "Unable to compress image ({} bytes) within the requested model image budget",
            input.len()
        )
    })
}

/// 只收敛尺寸，不做预算压缩（Bash 图片 stdout 用，对应原 `resizeToFit`）。解码失败返回 None，
/// 由调用方决定退回原图还是文本。
pub(crate) fn resize_to_fit(input: &[u8], media_type: &str) -> Option<(Vec<u8>, String)> {
    if media_type == "image/webp" {
        return Some((input.to_vec(), media_type.to_string()));
    }
    let image = image::load_from_memory(input).ok()?;
    if longest_edge(&image) <= READ_IMAGE_MAX_DIMENSION {
        return Some((input.to_vec(), media_type.to_string()));
    }
    let resized = resize_to_max_edge(&image, READ_IMAGE_MAX_DIMENSION);
    let encoded = encode_source_format(&resized, media_type)?;
    Some((encoded.data, encoded.media_type.to_string()))
}

fn longest_edge(image: &DynamicImage) -> u32 {
    image.width().max(image.height())
}

fn resize_to_max_edge(image: &DynamicImage, max_edge: u32) -> DynamicImage {
    if longest_edge(image) <= max_edge {
        return image.clone();
    }
    // Jimp 的 BICUBIC 对应 Catmull-Rom 三次插值
    image.resize(max_edge, max_edge, FilterType::CatmullRom)
}

fn encode_png(image: &DynamicImage) -> Option<PreparedImage> {
    let mut data = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut data, CompressionType::Best, PngFilter::Adaptive);
    let rgba = image.to_rgba8();
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(PreparedImage {
        data,
        media_type: "image/png",
    })
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Option<PreparedImage> {
    let mut data = Vec::new();
    // JPEG 没有 alpha 通道
    JpegEncoder::new_with_quality(&mut data, quality)
        .encode_image(&image.to_rgb8())
        .ok()?;
    Some(PreparedImage {
        data,
        media_type: "image/jpeg",
    })
}

fn encode_gif(image: &DynamicImage) -> Option<PreparedImage> {
    let mut cursor = Cursor::new(Vec::new());
    image
        .to_rgba8()
        .write_to(&mut cursor, ImageFormat::Gif)
        .ok()?;
    Some(PreparedImage {
        data: cursor.into_inner(),
        media_type: "image/gif",
    })
}

fn encode_source_format(image: &DynamicImage, media_type: &str) -> Option<PreparedImage> {
    match media_type {
        "image/gif" => encode_gif(image),
        "image/jpeg" => encode_jpeg(image, JPEG_QUALITY_STEPS[0]),
        _ => encode_png(image),
    }
}

fn fit(candidate: Option<PreparedImage>, budget: &ImageBudget) -> Option<PreparedImage> {
    candidate.filter(|c| budget.fits(&c.data))
}

fn find_jpeg_quality(image: &DynamicImage, budget: &ImageBudget) -> Option<PreparedImage> {
    JPEG_QUALITY_STEPS
        .iter()
        .find_map(|quality| fit(encode_jpeg(image, *quality), budget))
}

fn find_format_preserving(
    image: &DynamicImage,
    media_type: &str,
    budget: &ImageBudget,
) -> Option<PreparedImage> {
    match media_type {
        "image/png" => fit(encode_png(image), budget),
        "image/jpeg" => find_jpeg_quality(image, budget),
        "image/gif" => fit(encode_gif(image), budget),
        _ => None,
    }
}

fn find_first_fitting_candidate(
    image: &DynamicImage,
    source: &str,
    budget: &ImageBudget,
) -> Option<PreparedImage> {
    let within_dimensions = longest_edge(image) <= budget.max_dimension;
    // PNG 只保留一次原尺寸无损优化机会；失败后单向转 JPEG，否则较大尺寸的 JPEG 还放得下时
    // 会先命中低分辨率 PNG
    let preserve_source = source != "image/png";

    if within_dimensions {
        if let Some(candidate) = find_format_preserving(image, source, budget) {
            return Some(candidate);
        }
    }

    let bounded = resize_to_max_edge(image, budget.max_dimension);
    if preserve_source && longest_edge(&bounded) != longest_edge(image) {
        if let Some(candidate) = fit(encode_source_format(&bounded, source), budget) {
            return Some(candidate);
        }
    }
    if !within_dimensions && preserve_source {
        if let Some(candidate) = find_format_preserving(&bounded, source, budget) {
            return Some(candidate);
        }
    }
    if let Some(candidate) = find_jpeg_quality(&bounded, budget) {
        return Some(candidate);
    }

    for scale in PROGRESSIVE_SCALE_FACTORS {
        let edge = ((longest_edge(&bounded) as f64 * scale).round() as u32).max(1);
        let scaled = resize_to_max_edge(&bounded, edge);
        if preserve_source {
            if let Some(candidate) = find_format_preserving(&scaled, source, budget) {
                return Some(candidate);
            }
        }
        if let Some(candidate) = find_jpeg_quality(&scaled, budget) {
            return Some(candidate);
        }
    }

    AGGRESSIVE_JPEG_MAX_EDGES.iter().find_map(|max_edge| {
        let scaled = resize_to_max_edge(image, (*max_edge).min(budget.max_dimension));
        fit(encode_jpeg(&scaled, 20), budget)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    /// 噪声图难压缩，用来逼出降级路径。
    fn noisy(width: u32, height: u32) -> DynamicImage {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let image = RgbImage::from_fn(width, height, |_, _| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let bytes = state.to_le_bytes();
            Rgb([bytes[0], bytes[1], bytes[2]])
        });
        DynamicImage::ImageRgb8(image)
    }

    fn png_bytes(image: &DynamicImage) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        image.write_to(&mut cursor, ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    fn generous() -> ImageBudget {
        ImageBudget::for_read()
    }

    fn decoded(prepared: &PreparedImage) -> DynamicImage {
        image::load_from_memory(&prepared.data).unwrap()
    }

    #[test]
    fn mime_follows_the_extension_case_insensitively() {
        assert_eq!(infer_image_mime(Path::new("/a/B.JPG")), Some("image/jpeg"));
        assert_eq!(infer_image_mime(Path::new("/a/b.jpeg")), Some("image/jpeg"));
        assert_eq!(infer_image_mime(Path::new("/a/b.png")), Some("image/png"));
        assert_eq!(infer_image_mime(Path::new("/a/b.gif")), Some("image/gif"));
        assert_eq!(infer_image_mime(Path::new("/a/b.webp")), Some("image/webp"));
        assert_eq!(infer_image_mime(Path::new("/a/b.txt")), None);
    }

    #[test]
    fn a_small_image_passes_through_unchanged() {
        let bytes = png_bytes(&noisy(16, 16));
        let prepared = prepare_for_model(bytes.clone(), "image/png", &generous()).unwrap();
        assert_eq!(prepared.data, bytes);
        assert_eq!(prepared.media_type, "image/png");
    }

    #[test]
    fn magic_bytes_override_the_extension() {
        let bytes = png_bytes(&noisy(16, 16));
        let prepared = prepare_for_model(bytes, "image/jpeg", &generous()).unwrap();
        assert_eq!(prepared.media_type, "image/png");
    }

    #[test]
    fn empty_and_undecodable_files_fail_clearly() {
        assert_eq!(
            prepare_for_model(Vec::new(), "image/png", &generous())
                .err()
                .unwrap(),
            "Image file is empty (0 bytes)"
        );
        assert_eq!(
            prepare_for_model(b"not an image".to_vec(), "image/png", &generous())
                .err()
                .unwrap(),
            "Unable to decode image data"
        );
    }

    #[test]
    fn webp_is_passed_through_or_refused() {
        let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
        webp.extend_from_slice(&[0; 32]);
        let prepared = prepare_for_model(webp.clone(), "image/png", &generous()).unwrap();
        assert_eq!(prepared.media_type, "image/webp");
        assert_eq!(prepared.data, webp);

        webp.resize(400_000, 0);
        assert_eq!(
            prepare_for_model(webp, "image/webp", &generous()).err().unwrap(),
            "WebP image exceeds the model image budget and the current image adapter cannot transcode WebP"
        );
    }

    #[test]
    fn oversized_dimensions_are_scaled_down() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(3000, 1500, Rgb([10, 20, 30])));
        let prepared = prepare_for_model(png_bytes(&image), "image/png", &generous()).unwrap();
        let out = decoded(&prepared);
        assert_eq!(longest_edge(&out), 2000);
        assert_eq!((out.width(), out.height()), (2000, 1000));
    }

    #[test]
    fn a_png_over_budget_turns_into_a_jpeg_that_fits() {
        let budget = generous();
        let bytes = png_bytes(&noisy(1200, 1200));
        assert!(!budget.fits(&bytes));
        let prepared = prepare_for_model(bytes, "image/png", &budget).unwrap();
        assert_eq!(prepared.media_type, "image/jpeg");
        assert!(budget.fits(&prepared.data));
    }

    #[test]
    fn budget_failure_names_the_size() {
        let tiny = ImageBudget {
            max_base64_bytes: 4,
            max_raw_bytes: 3,
            max_tokens: 1,
            max_dimension: 2000,
        };
        let bytes = png_bytes(&noisy(64, 64));
        let size = bytes.len();
        assert_eq!(
            prepare_for_model(bytes, "image/png", &tiny).err().unwrap(),
            format!(
                "Unable to compress image ({size} bytes) within the requested model image budget"
            )
        );
    }

    #[test]
    fn budget_counts_raw_base64_and_tokens() {
        let budget = ImageBudget {
            max_base64_bytes: 400,
            max_raw_bytes: 200,
            max_tokens: 25,
            max_dimension: 10,
        };
        assert!(budget.fits(&[0; 150]));
        // 151 字节编码成 204 字节 base64，折合 26 token，超出
        assert!(!budget.fits(&[0; 151]));
        let loose = ImageBudget {
            max_tokens: 100,
            ..budget
        };
        assert!(loose.fits(&[0; 200]));
        assert!(!loose.fits(&[0; 201]));
    }

    #[tokio::test]
    async fn reading_a_file_returns_an_image_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        std::fs::write(&path, png_bytes(&noisy(8, 8))).unwrap();
        let out = read_image_file(&path, "image/png").await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(out.output, READ_IMAGE_PLACEHOLDER);
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
    }

    #[tokio::test]
    async fn oversized_input_files_are_refused_before_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(READ_IMAGE_MAX_INPUT_BYTES + 1).unwrap();
        let out = read_image_file(&path, "image/png").await;
        assert!(!out.ok);
        assert!(
            out.output.ends_with("Use a smaller file."),
            "{}",
            out.output
        );
    }
}
