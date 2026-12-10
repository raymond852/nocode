//! Read 的 PDF 分支。对应原 `handlers/read-pdf.ts`、`contracts/src/tools/read-pdf.ts`
//! 与 `adapters/src/pdf/index.ts`（Poppler 适配）。
//!
//! 只有模型支持 PDF 输入时才走这里：不带 `pages` 时把整份 PDF 交给模型，带 `pages` 时
//! 用 pdftoppm 渲染成图片。模型不支持时 Read 把 PDF 当普通文件读，与原版一致。

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::context::{ToolImage, ToolOutcome};
use crate::read_image;
use crate::text_io::{self, FsError};

const READ_PDF_NATIVE_MAX_INPUT_BYTES: u64 = 20 * 1024 * 1024;
const READ_PDF_EXTRACT_MAX_INPUT_BYTES: u64 = 100 * 1024 * 1024;
const READ_PDF_NATIVE_MAX_PAGES: u64 = 10;
const READ_PDF_MAX_PAGES_PER_REQUEST: u64 = 20;
const READ_PDF_INFO_TIMEOUT_MS: u64 = 10_000;
const READ_PDF_AVAILABILITY_TIMEOUT_MS: u64 = 5_000;
const READ_PDF_RENDER_TIMEOUT_MS: u64 = 120_000;
/// JS 的 `Number.MAX_SAFE_INTEGER`：更大的页码原版按非法处理。
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub const READ_PDF_PAGES_DESCRIPTION: &str =
    "Page range for PDF files (e.g., \"1-5\", \"3\", \"10-20\"). Only applicable to PDF files. Maximum 20 pages per request.";
const READ_PROVIDER_PDF_DESCRIPTION_SENTENCE: &str =
    "Reads PDFs via the `pages` parameter (e.g. \"1-5\", max 20 pages/request; required for PDFs over 10 pages).";

const PDF_MEDIA_TYPE: &str = "application/pdf";
const PDF_MAGIC: &[u8] = b"%PDF-";

pub fn is_pdf_path(path: &str) -> bool {
    path.to_lowercase().ends_with(".pdf")
}

/// 支持 PDF 的模型看到的 Read 说明：这句接在图片行末尾，同一行。
pub fn provider_description(base: &str) -> String {
    let mut lines: Vec<String> = base.split('\n').map(str::to_string).collect();
    match lines
        .iter()
        .position(|line| line.starts_with("- Reads images"))
    {
        Some(index) => {
            lines[index] = format!("{} {READ_PROVIDER_PDF_DESCRIPTION_SENTENCE}", lines[index]);
            lines.join("\n")
        }
        None => format!("{base}\n- {READ_PROVIDER_PDF_DESCRIPTION_SENTENCE}"),
    }
}

/// `last_page` 为 None 表示开放区间 `N-`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdfPageRange {
    pub first_page: u64,
    pub last_page: Option<u64>,
}

fn parse_page_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>()
        .ok()
        .filter(|value| *value <= MAX_SAFE_INTEGER)
}

pub fn parse_page_range(value: &str) -> Option<PdfPageRange> {
    let normalized = value.trim();
    if let Some(first) = normalized.strip_suffix('-') {
        let first_page = parse_page_number(first).filter(|page| *page >= 1)?;
        return Some(PdfPageRange {
            first_page,
            last_page: None,
        });
    }
    let (first, last) = normalized
        .split_once('-')
        .unwrap_or((normalized, normalized));
    let first_page = parse_page_number(first)?;
    let last_page = parse_page_number(last)?;
    (first_page >= 1 && last_page >= first_page).then_some(PdfPageRange {
        first_page,
        last_page: Some(last_page),
    })
}

fn invalid_pages_message(pages: &str) -> String {
    format!("Invalid pages parameter: \"{pages}\". Use formats like \"1-5\", \"3\", or \"10-20\". Pages are 1-indexed.")
}

fn page_range_too_large_message(pages: &str) -> String {
    format!(
        "Page range \"{pages}\" exceeds maximum of {READ_PDF_MAX_PAGES_PER_REQUEST} pages per request. Please use a smaller range."
    )
}

/// 校验 `pages`：范围合法且不超过单次上限时返回首末页。
fn resolve_page_range(pages: &str) -> Result<(u64, u64), String> {
    let range = parse_page_range(pages).ok_or_else(|| invalid_pages_message(pages))?;
    match range.last_page {
        Some(last) if last - range.first_page < READ_PDF_MAX_PAGES_PER_REQUEST => {
            Ok((range.first_page, last))
        }
        _ => Err(page_range_too_large_message(pages)),
    }
}

/// `pages` 的语义校验。只约束 PDF 路径，其它文件上这个字段没有含义。
pub fn pages_validation_failure(file_path: &str, pages: &str) -> Option<String> {
    if !is_pdf_path(file_path) {
        return None;
    }
    resolve_page_range(pages).err()
}

/// 与 Read 其它分支不同，PDF 的体积写法是 `N bytes`，超过 1GB 用 `GB`。
fn format_pdf_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    let one_decimal = |amount: f64| {
        let text = format!("{amount:.1}");
        text.strip_suffix(".0").map(str::to_string).unwrap_or(text)
    };
    if value < KIB {
        format!("{bytes} bytes")
    } else if value < KIB * KIB {
        format!("{}KB", one_decimal(value / KIB))
    } else if value < KIB * KIB * KIB {
        format!("{}MB", one_decimal(value / (KIB * KIB)))
    } else {
        format!("{}GB", one_decimal(value / (KIB * KIB * KIB)))
    }
}

/// Poppler 可执行文件；测试换成假脚本，线上走 PATH。
#[derive(Debug, Clone)]
pub(crate) struct Poppler {
    pub pdfinfo: OsString,
    pub pdftoppm: OsString,
}

impl Default for Poppler {
    fn default() -> Self {
        Self {
            pdfinfo: "pdfinfo".into(),
            pdftoppm: "pdftoppm".into(),
        }
    }
}

#[derive(Debug)]
enum RunResult {
    Finished {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    SpawnFailed(String),
    TimedOut,
    Cancelled,
}

async fn run_process(
    program: &OsStr,
    args: &[OsString],
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> RunResult {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::process::hide_console_window_async(&mut command);
    let child = command.spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => return RunResult::SpawnFailed(error.to_string()),
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => RunResult::Cancelled,
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => RunResult::TimedOut,
        output = child.wait_with_output() => match output {
            Ok(output) => RunResult::Finished {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => RunResult::SpawnFailed(error.to_string()),
        },
    }
}

/// 模型可恢复的失败走 tool_use_error；取消只需结束本次调用。
#[derive(Debug, PartialEq, Eq)]
enum PdfError {
    Failure(String),
    Cancelled(String),
}

impl PdfError {
    fn into_outcome(self) -> ToolOutcome {
        match self {
            Self::Failure(message) => ToolOutcome::failure(message),
            Self::Cancelled(message) => ToolOutcome::err(message),
        }
    }
}

/// pdfinfo 的普通失败与解析失败都按“页数未知”继续，只有取消向上传。
async fn page_count(
    poppler: &Poppler,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<Option<u64>, PdfError> {
    let args = [path.as_os_str().to_os_string()];
    match run_process(&poppler.pdfinfo, &args, READ_PDF_INFO_TIMEOUT_MS, cancel).await {
        RunResult::Cancelled => Err(PdfError::Cancelled(
            "PDF inspection was cancelled.".to_string(),
        )),
        RunResult::Finished {
            code: Some(0),
            stdout,
            ..
        } => Ok(parse_page_count(&stdout)),
        _ => Ok(None),
    }
}

fn parse_page_count(stdout: &str) -> Option<u64> {
    static_pages_regex()
        .captures(stdout)?
        .get(1)?
        .as_str()
        .parse::<u64>()
        .ok()
        .filter(|count| *count <= MAX_SAFE_INTEGER)
}

fn static_pages_regex() -> &'static Regex {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?im)^Pages:\s+(\d+)\s*$").expect("static regex"))
}

/// 探测 pdftoppm。旧版本 `-v` 以非零码退出但会写 stderr，这也算可用。失败不缓存：
/// 用户装好 Poppler 后同一进程应立即恢复，这里干脆每次探测。
async fn ensure_available(poppler: &Poppler, cancel: &CancellationToken) -> Result<(), PdfError> {
    let args = [OsString::from("-v")];
    match run_process(&poppler.pdftoppm, &args, READ_PDF_AVAILABILITY_TIMEOUT_MS, cancel).await {
        RunResult::Cancelled => Err(PdfError::Cancelled("PDF page extraction was cancelled.".to_string())),
        RunResult::TimedOut => Err(PdfError::Failure(format!(
            "PDF page extraction availability check timed out after {READ_PDF_AVAILABILITY_TIMEOUT_MS}ms."
        ))),
        RunResult::Finished { code: Some(0), .. } => Ok(()),
        RunResult::Finished { code: Some(code), stderr, .. } if code != 127 && !stderr.is_empty() => Ok(()),
        _ => Err(PdfError::Failure(
            "pdftoppm is not installed. Install poppler-utils (e.g. `brew install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering.".to_string(),
        )),
    }
}

/// 渲染用的临时目录。提前结束（取消时 future 被丢弃）也要清掉。
struct RenderDir(PathBuf);

impl RenderDir {
    fn create() -> Result<Self, PdfError> {
        let path = std::env::temp_dir().join(format!("nocode-read-pdf-{}", uuid::Uuid::new_v4()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path).map_err(|_| {
            PdfError::Failure(
                "Unable to create a temporary directory for PDF page extraction.".to_string(),
            )
        })?;
        Ok(Self(path))
    }

    /// 只有主流程成功时才把清理失败暴露出来，失败路径保留原始原因。
    fn close(mut self) -> Result<(), PdfError> {
        let path = std::mem::take(&mut self.0);
        std::fs::remove_dir_all(path).map_err(|_| {
            PdfError::Failure("Unable to remove temporary PDF page images.".to_string())
        })
    }
}

impl Drop for RenderDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// 把 pdftoppm 的失败归类。只解析已知的 stderr，宽泛匹配会把文件名误判成错误类别。
fn classify_render_failure(
    stdout: &str,
    stderr: &str,
    path: &Path,
    first_page: u64,
    last_page: u64,
) -> String {
    if stderr.to_lowercase().contains("password") {
        return "PDF is password-protected. Please provide an unprotected version.".to_string();
    }
    if let Some(document_pages) = wrong_page_range_pages(stderr) {
        if document_pages == 0 {
            return "PDF reports 0 pages (empty page tree). The PDF may be invalid.".to_string();
        }
        let requested = if first_page == last_page {
            format!("page {first_page}")
        } else {
            format!("pages {first_page}-{last_page}")
        };
        let example_end = document_pages.min(READ_PDF_MAX_PAGES_PER_REQUEST);
        let plural = if document_pages == 1 { "" } else { "s" };
        return format!(
            "Requested {requested} is outside the document (PDF has {document_pages} page{plural}). Use a range within 1-{document_pages}, maximum {READ_PDF_MAX_PAGES_PER_REQUEST} pages per request (e.g. pages: \"1-{example_end}\")."
        );
    }
    let first_diagnostic = stderr.split('\n').next().unwrap_or_default();
    let has_command_or_internal_error = stderr.split('\n').any(is_command_or_internal_error);
    let quoted_path = format!("'{}'", path.display());
    let is_input_io_error =
        first_diagnostic.starts_with("I/O Error: ") && first_diagnostic.contains(&quoted_path);
    let is_input_permission_error = first_diagnostic.starts_with("Permission Error: ");
    if (is_input_io_error || is_input_permission_error) && !has_command_or_internal_error {
        return format!("Could not render PDF: {first_diagnostic}");
    }
    if is_corruption_diagnostic(stderr) {
        return "PDF file is corrupted or invalid.".to_string();
    }
    let detail = [stderr, stdout]
        .iter()
        .filter(|text| !text.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let detail = detail.trim();
    if detail.is_empty() {
        "pdftoppm failed.".to_string()
    } else {
        format!("pdftoppm failed: {detail}")
    }
}

fn wrong_page_range_pages(stderr: &str) -> Option<u64> {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"(?is)Wrong page range given.*last page \((\d+)\)").expect("static regex")
    });
    let count = pattern
        .captures(stderr)?
        .get(1)?
        .as_str()
        .parse::<u64>()
        .ok()?;
    (count <= MAX_SAFE_INTEGER).then_some(count)
}

fn is_command_or_internal_error(line: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r"^(?:Command Line Error|Internal Error)(?: \(\d+\))?: ")
                .expect("static regex")
        })
        .is_match(line)
}

fn is_corruption_diagnostic(stderr: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r"(?i)damaged|corrupt|invalid|Syntax Error(?: \(\d+\))?: Couldn't (?:find trailer dictionary|read xref table)")
                .expect("static regex")
        })
        .is_match(stderr)
}

/// `page-07.jpg` 的页码。
fn rendered_page_number(name: &str) -> Option<u64> {
    let lower = name.to_lowercase();
    let stem = lower.strip_suffix(".jpg")?;
    let (_, digits) = stem.rsplit_once('-')?;
    parse_page_number(digits).filter(|page| *page >= 1)
}

/// 读回渲染结果并压到模型预算内，按页码排序。
fn load_rendered_pages(directory: &Path) -> Result<Vec<ToolImage>, PdfError> {
    let entries = std::fs::read_dir(directory)
        .map_err(|_| PdfError::Failure("Unable to list rendered PDF page images.".to_string()))?;
    let mut files: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let page = rendered_page_number(&entry.file_name().to_string_lossy())?;
            Some((page, entry.path()))
        })
        .collect();
    if files.is_empty() {
        return Err(PdfError::Failure(
            "pdftoppm produced no output pages. The PDF may be invalid.".to_string(),
        ));
    }
    files.sort();
    files
        .into_iter()
        .map(|(_, file)| {
            let bytes = std::fs::read(file).map_err(|_| {
                PdfError::Failure("Unable to read rendered PDF page images.".to_string())
            })?;
            let (data, media_type) =
                read_image::prepare_read_image(bytes, "image/jpeg").map_err(PdfError::Failure)?;
            Ok(ToolImage {
                media_type,
                data: base64::engine::general_purpose::STANDARD.encode(data),
            })
        })
        .collect()
}

async fn render_pages(
    poppler: &Poppler,
    path: &Path,
    first_page: u64,
    last_page: u64,
    cancel: &CancellationToken,
) -> Result<Vec<ToolImage>, PdfError> {
    ensure_available(poppler, cancel).await?;
    let directory = RenderDir::create()?;
    let args: Vec<OsString> = vec![
        "-jpeg".into(),
        "-r".into(),
        "100".into(),
        "-f".into(),
        first_page.to_string().into(),
        "-l".into(),
        last_page.to_string().into(),
        path.as_os_str().to_os_string(),
        directory.0.join("page").into_os_string(),
    ];
    match run_process(&poppler.pdftoppm, &args, READ_PDF_RENDER_TIMEOUT_MS, cancel).await {
        RunResult::Cancelled => {
            return Err(PdfError::Cancelled(
                "PDF page extraction was cancelled.".to_string(),
            ))
        }
        RunResult::TimedOut => {
            return Err(PdfError::Failure(format!(
                "PDF page extraction timed out after {READ_PDF_RENDER_TIMEOUT_MS}ms."
            )))
        }
        RunResult::SpawnFailed(message) => {
            return Err(PdfError::Failure(format!("pdftoppm failed: {message}")))
        }
        RunResult::Finished { code: Some(0), .. } => {}
        RunResult::Finished { stdout, stderr, .. } => {
            return Err(PdfError::Failure(classify_render_failure(
                &stdout, &stderr, path, first_page, last_page,
            )))
        }
    }
    let task_directory = directory.0.clone();
    let pages = tokio::task::spawn_blocking(move || load_rendered_pages(&task_directory))
        .await
        .map_err(|_| PdfError::Failure("Unable to read rendered PDF page images.".to_string()))??;
    directory.close()?;
    Ok(pages)
}

async fn read_native(
    poppler: &Poppler,
    path: &Path,
    size: u64,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if size > READ_PDF_NATIVE_MAX_INPUT_BYTES {
        return ToolOutcome::failure(format!(
            "PDF file exceeds maximum allowed size of {}.",
            format_pdf_size(READ_PDF_NATIVE_MAX_INPUT_BYTES)
        ));
    }
    match page_count(poppler, path, cancel).await {
        Err(error) => return error.into_outcome(),
        Ok(Some(count)) if count > READ_PDF_NATIVE_MAX_PAGES => {
            return ToolOutcome::failure(format!(
                "This PDF has {count} pages, which is too many to read at once. Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Maximum {READ_PDF_MAX_PAGES_PER_REQUEST} pages per request."
            ))
        }
        Ok(_) => {}
    }
    let task_path = path.to_path_buf();
    let read = tokio::task::spawn_blocking(move || {
        read_image::read_bounded(&task_path, READ_PDF_NATIVE_MAX_INPUT_BYTES)
    })
    .await;
    let bytes = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(message)) => return ToolOutcome::err(message),
        Err(error) => return ToolOutcome::err(format!("pdf read task failed: {error}")),
    };
    if !bytes.starts_with(PDF_MAGIC) {
        return ToolOutcome::failure(format!(
            "File is not a valid PDF (missing %PDF- header): {}",
            path.display()
        ));
    }
    let original_size = bytes.len() as u64;
    ToolOutcome::ok(format!(
        "PDF file read: {} ({})",
        path.display(),
        format_pdf_size(original_size)
    ))
    .with_images(vec![ToolImage {
        media_type: PDF_MEDIA_TYPE.to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    }])
}

async fn read_pages(
    poppler: &Poppler,
    path: &Path,
    pages: &str,
    size: u64,
    cancel: &CancellationToken,
) -> ToolOutcome {
    if size > READ_PDF_EXTRACT_MAX_INPUT_BYTES {
        return ToolOutcome::failure(format!(
            "PDF file exceeds maximum allowed size for text extraction ({}).",
            format_pdf_size(READ_PDF_EXTRACT_MAX_INPUT_BYTES)
        ));
    }
    let (first_page, last_page) = match resolve_page_range(pages) {
        Ok(range) => range,
        Err(message) => return ToolOutcome::failure(message),
    };
    match render_pages(poppler, path, first_page, last_page, cancel).await {
        Ok(images) => ToolOutcome::ok(format!(
            "PDF pages extracted: {} page(s) from {} ({})",
            images.len(),
            path.display(),
            format_pdf_size(size)
        ))
        .with_images(images),
        Err(error) => error.into_outcome(),
    }
}

/// Read 的 PDF 入口。路径本身读不了时交回调用方，由它给出找不到文件的提示。
pub async fn read_pdf_file(
    path: &Path,
    pages: Option<&str>,
    supports_image: bool,
    cancel: &CancellationToken,
) -> Result<ToolOutcome, FsError> {
    read_pdf_with(&Poppler::default(), path, pages, supports_image, cancel).await
}

pub(crate) async fn read_pdf_with(
    poppler: &Poppler,
    path: &Path,
    pages: Option<&str>,
    supports_image: bool,
    cancel: &CancellationToken,
) -> Result<ToolOutcome, FsError> {
    if pages.is_some() && !supports_image {
        return Ok(ToolOutcome::failure(
            "The current model supports PDF input but does not support image input; remove the pages parameter.",
        ));
    }
    let info = std::fs::metadata(path).map_err(|error| text_io::map_io_error(error, path))?;
    if !info.is_file() {
        return Ok(ToolOutcome::failure(format!(
            "Path is not a regular file: {}",
            path.display()
        )));
    }
    if info.len() == 0 {
        return Ok(ToolOutcome::failure(format!(
            "PDF file is empty: {}",
            path.display()
        )));
    }
    Ok(match pages {
        None => read_native(poppler, path, info.len(), cancel).await,
        Some(pages) => read_pages(poppler, path, pages, info.len(), cancel).await,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn script(dir: &Path, name: &str, body: &str) -> OsString {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.into_os_string()
    }

    fn poppler(dir: &Path, pdfinfo: &str, pdftoppm: &str) -> Poppler {
        Poppler {
            pdfinfo: script(dir, "pdfinfo", pdfinfo),
            pdftoppm: script(dir, "pdftoppm", pdftoppm),
        }
    }

    fn missing_binaries(dir: &Path) -> Poppler {
        Poppler {
            pdfinfo: dir.join("no-pdfinfo").into(),
            pdftoppm: dir.join("no-pdftoppm").into(),
        }
    }

    fn pdf(dir: &Path) -> PathBuf {
        let path = dir.join("doc.pdf");
        std::fs::write(&path, b"%PDF-1.7\nbody").unwrap();
        path
    }

    fn jpeg_bytes() -> Vec<u8> {
        let image = image::DynamicImage::new_rgb8(4, 4);
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    async fn read(poppler: &Poppler, path: &Path, pages: Option<&str>) -> ToolOutcome {
        read_pdf_with(poppler, path, pages, true, &CancellationToken::new())
            .await
            .unwrap()
    }

    #[test]
    fn page_ranges_follow_the_contract() {
        assert_eq!(
            parse_page_range(" 3 "),
            Some(PdfPageRange {
                first_page: 3,
                last_page: Some(3)
            })
        );
        assert_eq!(
            parse_page_range("1-5"),
            Some(PdfPageRange {
                first_page: 1,
                last_page: Some(5)
            })
        );
        assert_eq!(
            parse_page_range("7-"),
            Some(PdfPageRange {
                first_page: 7,
                last_page: None
            })
        );
        for bad in ["0", "0-", "5-3", "a", "1-2-3", "", "-3", "9007199254740992"] {
            assert_eq!(parse_page_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn pages_validation_only_constrains_pdf_paths() {
        assert_eq!(pages_validation_failure("a.txt", "bad"), None);
        assert_eq!(pages_validation_failure("a.PDF", "1-20"), None);
        assert_eq!(
            pages_validation_failure("a.pdf", "x").unwrap(),
            "Invalid pages parameter: \"x\". Use formats like \"1-5\", \"3\", or \"10-20\". Pages are 1-indexed."
        );
        assert_eq!(
            pages_validation_failure("a.pdf", "1-21").unwrap(),
            "Page range \"1-21\" exceeds maximum of 20 pages per request. Please use a smaller range."
        );
        // 开放区间一律拒绝
        assert_eq!(
            pages_validation_failure("a.pdf", "3-").unwrap(),
            "Page range \"3-\" exceeds maximum of 20 pages per request. Please use a smaller range."
        );
    }

    #[test]
    fn description_sentence_joins_the_image_line() {
        let out = provider_description("a\n- Reads images (PNG) and presents them visually.\nb");
        assert_eq!(
            out,
            format!("a\n- Reads images (PNG) and presents them visually. {READ_PROVIDER_PDF_DESCRIPTION_SENTENCE}\nb")
        );
        assert_eq!(
            provider_description("a"),
            format!("a\n- {READ_PROVIDER_PDF_DESCRIPTION_SENTENCE}")
        );
    }

    #[test]
    fn sizes_format_like_the_pdf_handler() {
        assert_eq!(format_pdf_size(12), "12 bytes");
        assert_eq!(format_pdf_size(2048), "2KB");
        assert_eq!(format_pdf_size(READ_PDF_NATIVE_MAX_INPUT_BYTES), "20MB");
        assert_eq!(format_pdf_size(1536 * 1024 * 1024), "1.5GB");
    }

    #[test]
    fn render_failures_are_classified_from_known_stderr() {
        let path = Path::new("/x/doc.pdf");
        let classify = |stderr: &str| classify_render_failure("", stderr, path, 2, 4);
        assert_eq!(
            classify("Command Line Error: Incorrect password"),
            "PDF is password-protected. Please provide an unprotected version."
        );
        assert_eq!(
            classify("Wrong page range given: the first page (2) can not be after the last page (1)."),
            "Requested pages 2-4 is outside the document (PDF has 1 page). Use a range within 1-1, maximum 20 pages per request (e.g. pages: \"1-1\")."
        );
        assert_eq!(
            classify(
                "Wrong page range given: the first page (2) can not be after the last page (0)."
            ),
            "PDF reports 0 pages (empty page tree). The PDF may be invalid."
        );
        assert_eq!(
            classify("I/O Error: Couldn't open file '/x/doc.pdf': No such file or directory."),
            "Could not render PDF: I/O Error: Couldn't open file '/x/doc.pdf': No such file or directory."
        );
        assert_eq!(
            classify("Permission Error: copying"),
            "Could not render PDF: Permission Error: copying"
        );
        assert_eq!(
            classify("Syntax Error: Couldn't read xref table"),
            "PDF file is corrupted or invalid."
        );
        assert_eq!(classify("boom"), "pdftoppm failed: boom");
        assert_eq!(classify(""), "pdftoppm failed.");
        // 命令行错误时第一行的 I/O 诊断不算输入文件的问题
        assert_eq!(
            classify("I/O Error: Couldn't open file '/x/doc.pdf'\nInternal Error: x"),
            "pdftoppm failed: I/O Error: Couldn't open file '/x/doc.pdf'\nInternal Error: x"
        );
    }

    #[test]
    fn page_count_and_rendered_names_parse_strictly() {
        assert_eq!(
            parse_page_count("Title: x\nPages:          12\nEncrypted: no\n"),
            Some(12)
        );
        assert_eq!(parse_page_count("Title: x\n"), None);
        assert_eq!(rendered_page_number("page-07.jpg"), Some(7));
        assert_eq!(rendered_page_number("page-0.jpg"), None);
        assert_eq!(rendered_page_number("page.ppm"), None);
    }

    #[tokio::test]
    async fn native_read_returns_the_whole_document() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        let tools = poppler(dir.path(), "echo 'Pages: 3'", "exit 1");
        let out = read(&tools, &path, None).await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            format!("PDF file read: {} (13 bytes)", path.display())
        );
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "application/pdf");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&out.images[0].data)
            .unwrap();
        assert!(decoded.starts_with(b"%PDF-"));
    }

    #[tokio::test]
    async fn native_read_without_poppler_still_works_and_counts_are_capped() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        assert!(read(&missing_binaries(dir.path()), &path, None).await.ok);
        let many = poppler(dir.path(), "echo 'Pages: 11'", "exit 1");
        let out = read(&many, &path, None).await;
        assert_eq!(
            out.output,
            "<tool_use_error>This PDF has 11 pages, which is too many to read at once. Use the pages parameter to read specific page ranges (e.g., pages: \"1-5\"). Maximum 20 pages per request.</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn native_read_rejects_invalid_files() {
        let dir = tempdir().unwrap();
        let tools = missing_binaries(dir.path());
        let fake = dir.path().join("fake.pdf");
        std::fs::write(&fake, b"not a pdf").unwrap();
        let out = read(&tools, &fake, None).await;
        assert_eq!(
            out.output,
            format!("<tool_use_error>File is not a valid PDF (missing %PDF- header): {}</tool_use_error>", fake.display())
        );
        let empty = dir.path().join("empty.pdf");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            read(&tools, &empty, None).await.output,
            format!(
                "<tool_use_error>PDF file is empty: {}</tool_use_error>",
                empty.display()
            )
        );
        assert_eq!(
            read(&tools, dir.path(), None).await.output,
            format!(
                "<tool_use_error>Path is not a regular file: {}</tool_use_error>",
                dir.path().display()
            )
        );
    }

    #[tokio::test]
    async fn pages_render_in_order_and_clean_up() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        let page = dir.path().join("page.jpg");
        std::fs::write(&page, jpeg_bytes()).unwrap();
        // 输出前缀是最后一个参数；把收到的参数记下来
        let log = dir.path().join("args.log");
        let body = format!(
            "if [ \"$1\" = \"-v\" ]; then exit 0; fi\necho \"$@\" > {log}\nfor last; do :; done\necho \"$last\" >> {log}\ncp {page} \"$last-02.jpg\"\ncp {page} \"$last-01.jpg\"",
            log = log.display(),
            page = page.display(),
        );
        let tools = poppler(dir.path(), "exit 0", &body);
        let out = read(&tools, &path, Some("1-2")).await;
        assert!(out.ok, "{}", out.output);
        assert_eq!(
            out.output,
            format!(
                "PDF pages extracted: 2 page(s) from {} (13 bytes)",
                path.display()
            )
        );
        assert_eq!(out.images.len(), 2);
        assert!(out
            .images
            .iter()
            .all(|image| image.media_type == "image/jpeg"));
        let args = std::fs::read_to_string(&log).unwrap();
        let mut lines = args.lines();
        let invocation = lines.next().unwrap();
        assert!(
            invocation.starts_with(&format!("-jpeg -r 100 -f 1 -l 2 {}", path.display())),
            "{invocation}"
        );
        let prefix = PathBuf::from(lines.next().unwrap());
        assert!(
            !prefix.parent().unwrap().exists(),
            "temporary directory must be removed"
        );
    }

    #[tokio::test]
    async fn pages_report_missing_poppler_and_render_failures() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        assert_eq!(
            read(&missing_binaries(dir.path()), &path, Some("1")).await.output,
            "<tool_use_error>pdftoppm is not installed. Install poppler-utils (e.g. `brew install poppler` or `apt-get install poppler-utils`) to enable PDF page rendering.</tool_use_error>"
        );
        let failing = poppler(
            dir.path(),
            "exit 0",
            "if [ \"$1\" = \"-v\" ]; then exit 0; fi\necho 'Syntax Error: Couldn'\"'\"'t find trailer dictionary' >&2\nexit 1",
        );
        assert_eq!(
            read(&failing, &path, Some("1")).await.output,
            "<tool_use_error>PDF file is corrupted or invalid.</tool_use_error>"
        );
        let silent = poppler(dir.path(), "exit 0", "exit 0");
        assert_eq!(
            read(&silent, &path, Some("1")).await.output,
            "<tool_use_error>pdftoppm produced no output pages. The PDF may be invalid.</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn an_old_pdftoppm_that_prints_its_version_to_stderr_counts_as_available() {
        let dir = tempdir().unwrap();
        let tools = Poppler {
            pdfinfo: dir.path().join("none").into(),
            pdftoppm: script(
                dir.path(),
                "pdftoppm",
                "echo 'pdftoppm version 0.26' >&2\nexit 99",
            ),
        };
        assert_eq!(
            ensure_available(&tools, &CancellationToken::new()).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn pages_need_image_support() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        let out = read_pdf_with(
            &missing_binaries(dir.path()),
            &path,
            Some("1"),
            false,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            out.output,
            "<tool_use_error>The current model supports PDF input but does not support image input; remove the pages parameter.</tool_use_error>"
        );
    }

    #[tokio::test]
    async fn cancellation_stops_rendering_and_removes_the_directory() {
        let dir = tempdir().unwrap();
        let path = pdf(dir.path());
        let log = dir.path().join("prefix");
        let body = format!(
            "if [ \"$1\" = \"-v\" ]; then exit 0; fi\nfor last; do :; done\necho \"$last\" > {}\nexec sleep 30",
            log.display()
        );
        let tools = poppler(dir.path(), "exit 0", &body);
        let cancel = CancellationToken::new();
        let task = {
            let (tools, path, cancel) = (tools.clone(), path.clone(), cancel.clone());
            tokio::spawn(async move {
                read_pdf_with(&tools, &path, Some("1"), true, &cancel)
                    .await
                    .unwrap()
            })
        };
        for _ in 0..200 {
            if std::fs::read_to_string(&log).is_ok_and(|text| !text.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        let out = task.await.unwrap();
        assert!(!out.ok);
        assert_eq!(out.output, "PDF page extraction was cancelled.");
        let prefix = PathBuf::from(std::fs::read_to_string(&log).unwrap().trim().to_string());
        assert!(!prefix.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn a_missing_file_is_left_to_the_caller() {
        let dir = tempdir().unwrap();
        let tools = missing_binaries(dir.path());
        let error = read_pdf_with(
            &tools,
            &dir.path().join("none.pdf"),
            None,
            true,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, text_io::FsErrorCode::NotFound);
    }
}
