//! 文本文件读写层。对应原 `adapters/src/fs/{index,text-metadata,text-range-reader}.ts`。
//!
//! 读：识别 UTF-8 / UTF-16LE BOM、二进制、合法 UTF-8，再按 GB 家族往返校验。
//! 写：沿用读到的编码与行尾，临时文件 + rename 原子替换，绝不穿过符号链接。
//! BOM 留在解码内容里，写回时自然保留。

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use encoding_rs::{DecoderResult, GB18030, GBK};

const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];
const UTF16LE_BOM: [u8; 2] = [0xff, 0xfe];
const BINARY_CONTROL_BYTE_THRESHOLD: f64 = 0.3;
const MAX_DETECTION_TRAILING_DROP_BYTES: usize = 3;
const FAST_PATH_MAX_BYTES: u64 = 10 * 1024 * 1024;
const ENCODING_SAMPLE_BYTES: usize = 4096;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    /// GBK 编码（含 GB2312 子集）。encoding_rs 的 GBK 解码器即 gb18030 解码器，
    /// 这里按能否无损写回区分两者。
    Gbk,
    Gb18030,
}

impl TextEncoding {
    fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "utf8",
            Self::Utf16Le => "utf16le",
            Self::Gbk => "gbk",
            Self::Gb18030 => "gb18030",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEndings {
    Lf,
    Crlf,
}

/// 文件版本：写前校验用。
#[derive(Debug, Clone, PartialEq)]
pub struct Revision {
    pub id: String,
    pub mtime_ms: f64,
    pub size_bytes: u64,
}

impl Revision {
    pub fn from_metadata(info: &Metadata) -> Self {
        let mtime_ms = mtime_ms(info);
        Self {
            id: revision_id(mtime_ms, info.len()),
            mtime_ms,
            size_bytes: info.len(),
        }
    }

    /// 比较时只看整数毫秒：亚毫秒精度在不同 API 间不稳定，会造成误报。
    pub fn mtime_ms_floor(&self) -> u64 {
        self.mtime_ms.floor() as u64
    }
}

#[cfg(unix)]
fn mtime_ms(info: &Metadata) -> f64 {
    info.mtime() as f64 * 1000.0 + info.mtime_nsec() as f64 / 1_000_000.0
}

#[cfg(windows)]
fn mtime_ms(info: &Metadata) -> f64 {
    info.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |elapsed| {
            elapsed.as_secs_f64() * 1000.0 + f64::from(elapsed.subsec_nanos()) / 1_000_000.0
        })
}

/// 保留原文件权限位；Windows 没有 Unix 权限模型，恒为 None。
#[cfg(unix)]
fn preserve_mode(info: &Metadata) -> Option<u32> {
    Some(info.permissions().mode())
}

#[cfg(windows)]
fn preserve_mode(_info: &Metadata) -> Option<u32> {
    None
}

fn revision_id(mtime_ms: f64, size: u64) -> String {
    format!("mtime:{}:size:{size}", mtime_ms.trunc() as i64)
}

/// 文件系统层错误。`message` 是模型可见文本，已按原版措辞。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsError {
    pub code: FsErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsErrorCode {
    NotFound,
    TooLarge,
    NotFile,
    PermissionDenied,
    Unsupported,
    Conflict,
    Io,
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FsError {}

fn fs_error(code: FsErrorCode, message: impl Into<String>) -> FsError {
    FsError {
        code,
        message: message.into(),
    }
}

fn unsupported_error(path: &Path) -> FsError {
    fs_error(
        FsErrorCode::Unsupported,
        format!("Unsupported or binary text encoding: {}", path.display()),
    )
}

/// 把 IO 错误映射成带路径的模型可见文本。
pub fn map_io_error(error: std::io::Error, path: &Path) -> FsError {
    match error.kind() {
        ErrorKind::NotFound => fs_error(
            FsErrorCode::NotFound,
            format!("File does not exist: {}", path.display()),
        ),
        ErrorKind::PermissionDenied => fs_error(
            FsErrorCode::PermissionDenied,
            format!("Permission denied for path: {}", path.display()),
        ),
        ErrorKind::IsADirectory => fs_error(
            FsErrorCode::NotFile,
            format!("Path is a directory: {}", path.display()),
        ),
        _ => fs_error(FsErrorCode::Io, format!("{error}: {}", path.display())),
    }
}

/// 按内容判定编码；二进制或不可识别时报错。
pub fn detect_text_encoding(bytes: &[u8], path: &Path) -> Result<TextEncoding, FsError> {
    if bytes.starts_with(&UTF8_BOM) {
        return Ok(TextEncoding::Utf8);
    }
    if bytes.starts_with(&UTF16LE_BOM) {
        return Ok(TextEncoding::Utf16Le);
    }
    if looks_like_binary(bytes) {
        return Err(unsupported_error(path));
    }
    if std::str::from_utf8(bytes).is_ok() {
        return Ok(TextEncoding::Utf8);
    }
    legacy_encoding_of(bytes).ok_or_else(|| unsupported_error(path))
}

fn looks_like_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut control = 0usize;
    for &byte in bytes {
        if byte == 0 {
            return true;
        }
        if byte < 0x09 || (byte > 0x0d && byte < 0x20) {
            control += 1;
        }
    }
    control as f64 / bytes.len() as f64 > BINARY_CONTROL_BYTE_THRESHOLD
}

/// GB 家族判定：采样可能切在多字节字符中间，允许丢弃末尾最多 3 字节后再往返。
fn legacy_encoding_of(bytes: &[u8]) -> Option<TextEncoding> {
    for encoding in [TextEncoding::Gbk, TextEncoding::Gb18030] {
        for drop in 0..=MAX_DETECTION_TRAILING_DROP_BYTES.min(bytes.len()) {
            let candidate = &bytes[..bytes.len() - drop];
            if candidate.is_empty() {
                continue;
            }
            if legacy_round_trips(candidate, encoding) {
                return Some(encoding);
            }
        }
    }
    None
}

fn legacy_round_trips(bytes: &[u8], encoding: TextEncoding) -> bool {
    let Some(decoded) = GBK.decode_without_bom_handling_and_without_replacement(bytes) else {
        return false;
    };
    encode_legacy(&decoded, encoding).is_some_and(|encoded| encoded == bytes)
}

fn encode_legacy(content: &str, encoding: TextEncoding) -> Option<Vec<u8>> {
    let table = if encoding == TextEncoding::Gbk {
        GBK
    } else {
        GB18030
    };
    let (encoded, _, unmappable) = table.encode(content);
    (!unmappable).then(|| encoded.into_owned())
}

/// 按指定编码解码。解不开时报错而不是塞替换字符：写回会悄悄毁掉文件。
pub fn decode_text(bytes: &[u8], encoding: TextEncoding, path: &Path) -> Result<String, FsError> {
    match encoding {
        TextEncoding::Utf8 => std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| unsupported_error(path)),
        TextEncoding::Utf16Le => {
            if bytes.len() % 2 != 0 {
                return Err(unsupported_error(path));
            }
            let units = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
            char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| unsupported_error(path))
        }
        TextEncoding::Gbk | TextEncoding::Gb18030 => GBK
            .decode_without_bom_handling_and_without_replacement(bytes)
            .map(|text| text.into_owned())
            .ok_or_else(|| unsupported_error(path)),
    }
}

/// 按指定编码编码；GB 家族放不下的字符报错，不写问号。
pub fn encode_text(content: &str, encoding: TextEncoding, path: &Path) -> Result<Vec<u8>, FsError> {
    match encoding {
        TextEncoding::Utf8 => Ok(content.as_bytes().to_vec()),
        TextEncoding::Utf16Le => Ok(content.encode_utf16().flat_map(u16::to_le_bytes).collect()),
        TextEncoding::Gbk | TextEncoding::Gb18030 => {
            encode_legacy(content, encoding).ok_or_else(|| {
                fs_error(
                    FsErrorCode::Unsupported,
                    format!(
                        "Content cannot be encoded as {}: {}",
                        encoding.label(),
                        path.display()
                    ),
                )
            })
        }
    }
}

/// CRLF 多于 LF 才算 CRLF 文件。
pub fn detect_line_endings(content: &str) -> LineEndings {
    let (mut crlf, mut lf) = (0usize, 0usize);
    let bytes = content.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        if index > 0 && bytes[index - 1] == b'\r' {
            crlf += 1;
        } else {
            lf += 1;
        }
    }
    if crlf > lf {
        LineEndings::Crlf
    } else {
        LineEndings::Lf
    }
}

pub fn normalize_line_endings(content: &str) -> String {
    content.replace("\r\n", "\n")
}

fn apply_line_endings(content: &str, endings: Option<LineEndings>) -> String {
    match endings {
        None => content.to_string(),
        Some(LineEndings::Lf) => normalize_line_endings(content),
        Some(LineEndings::Crlf) => normalize_line_endings(content).replace('\n', "\r\n"),
    }
}

/// 整文件读取结果。
#[derive(Debug, Clone)]
pub struct TextFile {
    /// 解码后的原文（行尾未归一）。
    pub content: String,
    pub encoding: TextEncoding,
    pub line_endings: LineEndings,
    pub revision: Revision,
}

/// 读整个文本文件。
pub fn read_text_file(path: &Path) -> Result<TextFile, FsError> {
    let info = fs::metadata(path).map_err(|e| map_io_error(e, path))?;
    if info.is_dir() {
        return Err(fs_error(
            FsErrorCode::NotFile,
            format!("Cannot read directory as text file: {}", path.display()),
        ));
    }
    if !info.is_file() {
        return Err(fs_error(
            FsErrorCode::NotFile,
            format!("Cannot read non-file path as text: {}", path.display()),
        ));
    }
    let bytes = fs::read(path).map_err(|e| map_io_error(e, path))?;
    let encoding = detect_text_encoding(&bytes, path)?;
    let content = decode_text(&bytes, encoding, path)?;
    Ok(TextFile {
        line_endings: detect_line_endings(&content),
        content,
        encoding,
        revision: Revision::from_metadata(&info),
    })
}

/// 范围读取请求。`max_bytes` 只在没有 limit 时给：文件超过它就报 too_large。
#[derive(Debug, Clone, Copy, Default)]
pub struct RangeRequest {
    pub offset_line: u64,
    pub limit_lines: Option<u64>,
    pub max_bytes: Option<u64>,
}

/// 范围读取结果；`content` 的行尾已归一成 LF。
#[derive(Debug, Clone)]
pub struct TextRange {
    pub content: String,
    pub start_line: u64,
    pub line_count: u64,
    pub total_lines: u64,
}

/// 读文件的一段行。10MiB 以内整读，更大的文件流式解码，避免一次性吃满内存。
pub fn read_text_range(path: &Path, request: RangeRequest) -> Result<TextRange, FsError> {
    let info = fs::metadata(path).map_err(|e| map_io_error(e, path))?;
    if info.is_dir() {
        return Err(fs_error(
            FsErrorCode::NotFile,
            format!("Cannot read directory as text file: {}", path.display()),
        ));
    }
    if !info.is_file() {
        return Err(fs_error(
            FsErrorCode::NotFile,
            format!("Cannot read non-file path as text: {}", path.display()),
        ));
    }
    if let Some(max) = request.max_bytes {
        if info.len() > max {
            return Err(fs_error(
                FsErrorCode::TooLarge,
                format!(
                    "File content ({}) exceeds maximum allowed size ({}). Use offset and limit parameters to read specific portions of the file, or search for specific content instead of reading the whole file.",
                    format_file_size(info.len()),
                    format_file_size(max)
                ),
            ));
        }
    }
    if info.len() <= FAST_PATH_MAX_BYTES {
        read_range_fast(path, request)
    } else {
        read_range_streaming(path, request)
    }
}

fn read_range_fast(path: &Path, request: RangeRequest) -> Result<TextRange, FsError> {
    let bytes = fs::read(path).map_err(|e| map_io_error(e, path))?;
    let encoding = detect_text_encoding(&bytes, path)?;
    let raw = decode_text(&bytes, encoding, path)?;
    let normalized = normalize_line_endings(&raw);
    let lines: Vec<&str> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized.split('\n').collect()
    };
    let start = (request.offset_line as usize).min(lines.len());
    let end = match request.limit_lines {
        Some(limit) => start.saturating_add(limit as usize).min(lines.len()),
        None => lines.len(),
    };
    let selected = &lines[start..end];
    Ok(TextRange {
        content: selected.join("\n"),
        start_line: request.offset_line + 1,
        line_count: selected.len() as u64,
        total_lines: lines.len() as u64,
    })
}

fn read_range_streaming(path: &Path, request: RangeRequest) -> Result<TextRange, FsError> {
    let encoding = detect_encoding_from_head(path)?;
    let mut decoder = match encoding {
        TextEncoding::Utf8 => encoding_rs::UTF_8,
        TextEncoding::Utf16Le => encoding_rs::UTF_16LE,
        TextEncoding::Gbk | TextEncoding::Gb18030 => GBK,
    }
    .new_decoder_without_bom_handling();
    let mut file = File::open(path).map_err(|e| map_io_error(e, path))?;
    let mut selected: Vec<String> = Vec::new();
    let mut carry = String::new();
    let mut line_index = 0u64;
    let mut buffer = vec![0u8; STREAM_CHUNK_BYTES];
    let mut decoded = String::with_capacity(STREAM_CHUNK_BYTES * 2);
    let mut saw_bytes = false;
    let take_line = |line: &str, index: u64, selected: &mut Vec<String>| {
        let wanted = index >= request.offset_line
            && request
                .limit_lines
                .is_none_or(|limit| (selected.len() as u64) < limit);
        if wanted {
            selected.push(line.strip_suffix('\r').unwrap_or(line).to_string());
        }
    };
    loop {
        let read = file.read(&mut buffer).map_err(|e| map_io_error(e, path))?;
        let last = read == 0;
        saw_bytes |= read > 0;
        let mut input = &buffer[..read];
        loop {
            decoded.clear();
            decoded.reserve(
                decoder
                    .max_utf8_buffer_length(input.len())
                    .unwrap_or(input.len() * 3),
            );
            let (result, consumed) =
                decoder.decode_to_string_without_replacement(input, &mut decoded, last);
            input = &input[consumed..];
            carry.push_str(&decoded);
            match result {
                DecoderResult::InputEmpty => break,
                DecoderResult::OutputFull => continue,
                DecoderResult::Malformed(..) => return Err(unsupported_error(path)),
            }
        }
        while let Some(index) = carry.find('\n') {
            take_line(&carry[..index], line_index, &mut selected);
            line_index += 1;
            carry.drain(..=index);
        }
        if last {
            break;
        }
    }
    if saw_bytes {
        take_line(&carry, line_index, &mut selected);
        line_index += 1;
    }
    Ok(TextRange {
        content: selected.join("\n"),
        start_line: request.offset_line + 1,
        line_count: selected.len() as u64,
        total_lines: line_index,
    })
}

fn detect_encoding_from_head(path: &Path) -> Result<TextEncoding, FsError> {
    let mut file = File::open(path).map_err(|e| map_io_error(e, path))?;
    let mut sample = vec![0u8; ENCODING_SAMPLE_BYTES];
    let mut total = 0;
    while total < sample.len() {
        let read = file
            .read(&mut sample[total..])
            .map_err(|e| map_io_error(e, path))?;
        if read == 0 {
            break;
        }
        total += read;
        if total == ENCODING_SAMPLE_BYTES {
            // 样本可能切在 UTF-8 字符中间：只补足当前候选，固定扩样会再次切开后一个字符
            let missing = utf8_completion_bytes(&sample[..total]);
            if missing > 0 {
                sample.resize(ENCODING_SAMPLE_BYTES + missing, 0);
            }
        }
    }
    sample.truncate(total);
    detect_text_encoding(&sample, path)
}

fn utf8_completion_bytes(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let mut start = bytes.len() - 1;
    let earliest = bytes.len().saturating_sub(4);
    while start > earliest && bytes[start] & 0xc0 == 0x80 {
        start -= 1;
    }
    let sequence: usize = match bytes[start] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    };
    sequence.saturating_sub(bytes.len() - start)
}

/// `1.5KB` 式大小（1024 进位，一位小数，`.0` 省略）。
pub fn format_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        return format!("{bytes}B");
    }
    if value < KIB * KIB {
        return format!("{}KB", crate::budget::trim_single_decimal(value / KIB));
    }
    format!(
        "{}MB",
        crate::budget::trim_single_decimal(value / (KIB * KIB))
    )
}

/// 写入请求。`encoding`/`line_endings` 取自读取结果；`expected` 是读取时的版本。
#[derive(Debug, Clone, Default)]
pub struct WriteRequest<'a> {
    pub encoding: Option<TextEncoding>,
    pub line_endings: Option<LineEndings>,
    pub expected: Option<&'a Revision>,
    pub create_parents: bool,
}

/// 写文本文件：校验版本、补父目录、原子替换。返回新版本。
pub fn write_text_file(
    path: &Path,
    content: &str,
    request: WriteRequest<'_>,
) -> Result<Revision, FsError> {
    let text = apply_line_endings(content, request.line_endings);
    let bytes = encode_text(&text, request.encoding.unwrap_or(TextEncoding::Utf8), path)?;
    if let Some(expected) = request.expected {
        assert_expected_revision(path, expected)?;
    }
    if request.create_parents {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| map_io_error(e, parent))?;
        }
    }
    atomic_write(path, &bytes)?;
    let info = fs::metadata(path).map_err(|e| map_io_error(e, path))?;
    Ok(Revision::from_metadata(&info))
}

fn assert_expected_revision(path: &Path, expected: &Revision) -> Result<(), FsError> {
    let info = match fs::metadata(path) {
        Ok(info) => info,
        // 期望版本存在而文件没了，同样是读后被改
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(fs_error(
                FsErrorCode::Conflict,
                format!("File changed since it was read: {}", path.display()),
            ))
        }
        Err(e) => return Err(map_io_error(e, path)),
    };
    let current = Revision::from_metadata(&info);
    if current.id != expected.id {
        return Err(fs_error(
            FsErrorCode::Conflict,
            format!("File changed since it was read: {}", path.display()),
        ));
    }
    Ok(())
}

/// 临时文件写完再 rename；同目录放不下临时文件时退回就地写。两条路都用
/// O_NOFOLLOW：竞争窗口里被换成符号链接也不会写穿到别处。
fn atomic_write(path: &Path, content: &[u8]) -> Result<(), FsError> {
    let existing = match fs::symlink_metadata(path) {
        Ok(info) => Some(info),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(map_io_error(e, path)),
    };
    if existing
        .as_ref()
        .is_some_and(|info| info.file_type().is_symlink())
    {
        return Err(fs_error(
            FsErrorCode::Unsupported,
            format!(
                "Refusing to write through symlink: {}. Resolve the symlink and pass the real target path explicitly.",
                path.display()
            ),
        ));
    }
    let mode = existing.as_ref().and_then(preserve_mode);
    let temp = path.with_file_name(format!(
        "{}.tmp.{}.{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    match write_temp_and_rename(&temp, path, content, mode) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(&temp);
            fallback_write(path, content)
        }
    }
}

#[cfg(unix)]
fn write_temp_and_rename(
    temp: &Path,
    target: &Path,
    content: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(temp)?;
    file.write_all(content)?;
    if let Some(mode) = mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    file.sync_all()?;
    drop(file);
    fs::rename(temp, target)
}

/// Windows 没有 O_NOFOLLOW；目标是否为符号链接在 atomic_write 里已用
/// symlink_metadata 检查过，temp 是 create_new 的唯一新名字，竞争窗口可接受。
#[cfg(windows)]
fn write_temp_and_rename(
    temp: &Path,
    target: &Path,
    content: &[u8],
    _mode: Option<u32>,
) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, target)
}

#[cfg(unix)]
fn fallback_write(path: &Path, content: &[u8]) -> Result<(), FsError> {
    let opened = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(fs_error(
                FsErrorCode::Unsupported,
                format!(
                    "Refusing to write through symlink: {} (O_NOFOLLOW)",
                    path.display()
                ),
            ))
        }
        Err(e) => return Err(map_io_error(e, path)),
    };
    file.write_all(content).map_err(|e| map_io_error(e, path))
}

#[cfg(windows)]
fn fallback_write(path: &Path, content: &[u8]) -> Result<(), FsError> {
    // Windows 没有 O_NOFOLLOW：写前再查一次符号链接，等价拒绝。
    if fs::symlink_metadata(path)
        .map_or(false, |info| info.file_type().is_symlink())
    {
        return Err(fs_error(
            FsErrorCode::Unsupported,
            format!(
                "Refusing to write through symlink: {} (O_NOFOLLOW)",
                path.display()
            ),
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| map_io_error(e, path))?;
    file.write_all(content).map_err(|e| map_io_error(e, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn detection_order_matches_the_original() {
        let p = Path::new("/x");
        assert_eq!(
            detect_text_encoding(b"\xef\xbb\xbfhello", p).unwrap(),
            TextEncoding::Utf8
        );
        assert_eq!(
            detect_text_encoding(b"\xff\xfeh\0i\0", p).unwrap(),
            TextEncoding::Utf16Le
        );
        assert_eq!(
            detect_text_encoding("plain 文本".as_bytes(), p).unwrap(),
            TextEncoding::Utf8
        );
        assert_eq!(detect_text_encoding(b"", p).unwrap(), TextEncoding::Utf8);
        // “中文” 的 GBK 编码
        assert_eq!(
            detect_text_encoding(b"\xd6\xd0\xce\xc4", p).unwrap(),
            TextEncoding::Gbk
        );
        let err = detect_text_encoding(b"a\0b", p).unwrap_err();
        assert_eq!(err.code, FsErrorCode::Unsupported);
        assert_eq!(err.message, "Unsupported or binary text encoding: /x");
        // 控制字节占比超过 0.3
        assert!(detect_text_encoding(b"\x01\x02\x03abc", p).is_err());
    }

    #[test]
    fn gbk_sample_cut_mid_character_still_detects() {
        // 末尾是半个双字节字符，整读会判坏，采样容忍丢尾
        assert_eq!(
            detect_text_encoding(b"\xd6\xd0\xce\xc4\xd6", Path::new("/x")).unwrap(),
            TextEncoding::Gbk
        );
    }

    #[test]
    fn gbk_file_round_trips_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"\xd6\xd0\xce\xc4\r\nabc\r\n";
        let path = temp_file(&dir, "gbk.txt", bytes);
        let file = read_text_file(&path).unwrap();
        assert_eq!(file.encoding, TextEncoding::Gbk);
        assert_eq!(file.line_endings, LineEndings::Crlf);
        assert_eq!(file.content, "中文\r\nabc\r\n");
        write_text_file(
            &path,
            &normalize_line_endings(&file.content),
            WriteRequest {
                encoding: Some(file.encoding),
                line_endings: Some(file.line_endings),
                expected: Some(&file.revision),
                create_parents: false,
            },
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn unencodable_content_is_refused_instead_of_written_as_question_marks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let err = write_text_file(
            &path,
            "🦀",
            WriteRequest {
                encoding: Some(TextEncoding::Gbk),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            format!("Content cannot be encoded as gbk: {}", path.display())
        );
        assert!(!path.exists());
    }

    #[test]
    fn bom_survives_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "bom.txt", b"\xef\xbb\xbfhello\n");
        let file = read_text_file(&path).unwrap();
        assert!(file.content.starts_with('\u{feff}'));
        write_text_file(
            &path,
            &file.content.replace("hello", "world"),
            WriteRequest::default(),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"\xef\xbb\xbfworld\n");
    }

    #[test]
    fn utf16_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "u16.txt", b"\xff\xfeh\0i\0");
        let file = read_text_file(&path).unwrap();
        assert_eq!(file.encoding, TextEncoding::Utf16Le);
        assert_eq!(file.content, "\u{feff}hi");
        write_text_file(
            &path,
            "\u{feff}ho",
            WriteRequest {
                encoding: Some(file.encoding),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"\xff\xfeh\0o\0");
    }

    #[test]
    fn line_endings_follow_the_majority() {
        assert_eq!(detect_line_endings("a\r\nb\r\nc\n"), LineEndings::Crlf);
        assert_eq!(detect_line_endings("a\r\nb\n"), LineEndings::Lf);
        assert_eq!(detect_line_endings("no newline"), LineEndings::Lf);
    }

    #[test]
    fn range_counts_the_trailing_empty_line_like_split() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "a.txt", b"one\r\ntwo\nthree\n");
        let all = read_text_range(&path, RangeRequest::default()).unwrap();
        assert_eq!(all.total_lines, 4);
        assert_eq!(all.content, "one\ntwo\nthree\n");
        let slice = read_text_range(
            &path,
            RangeRequest {
                offset_line: 1,
                limit_lines: Some(1),
                max_bytes: None,
            },
        )
        .unwrap();
        assert_eq!(slice.content, "two");
        assert_eq!(slice.start_line, 2);
        assert_eq!(slice.line_count, 1);
    }

    #[test]
    fn empty_file_has_zero_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "e.txt", b"");
        let range = read_text_range(&path, RangeRequest::default()).unwrap();
        assert_eq!(
            (range.total_lines, range.line_count, range.start_line),
            (0, 0, 1)
        );
    }

    #[test]
    fn max_bytes_rejects_with_the_original_wording() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "big.txt", &vec![b'a'; 2_048]);
        let err = read_text_range(
            &path,
            RangeRequest {
                max_bytes: Some(1_024),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code, FsErrorCode::TooLarge);
        assert!(
            err.message.starts_with(
                "File content (2KB) exceeds maximum allowed size (1KB). Use offset and limit"
            ),
            "{}",
            err.message
        );
    }

    #[test]
    fn streaming_path_agrees_with_the_fast_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::new();
        let mut line = 0;
        while body.len() as u64 <= FAST_PATH_MAX_BYTES {
            line += 1;
            body.push_str(&format!("第{line}行 line {line}\r\n"));
        }
        let path = temp_file(&dir, "large.txt", body.as_bytes());
        let request = RangeRequest {
            offset_line: 10,
            limit_lines: Some(3),
            max_bytes: None,
        };
        let streamed = read_range_streaming(&path, request).unwrap();
        assert_eq!(
            streamed.content,
            "第11行 line 11\n第12行 line 12\n第13行 line 13"
        );
        assert_eq!(streamed.total_lines, line as u64 + 1);
    }

    #[test]
    fn expected_revision_mismatch_blocks_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "a.txt", b"old");
        let mut stale = read_text_file(&path).unwrap().revision;
        stale.id = "mtime:0:size:0".to_string();
        let err = write_text_file(
            &path,
            "new",
            WriteRequest {
                expected: Some(&stale),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code, FsErrorCode::Conflict);
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_never_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let real = temp_file(&dir, "real.txt", b"keep");
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = write_text_file(&link, "evil", WriteRequest::default()).unwrap_err();
        assert!(
            err.message
                .starts_with("Refusing to write through symlink: "),
            "{}",
            err.message
        );
        assert_eq!(fs::read(&real).unwrap(), b"keep");
    }

    #[test]
    #[cfg(unix)]
    fn atomic_write_keeps_the_file_mode_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "script.sh", b"#!/bin/sh\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        write_text_file(&path, "#!/bin/sh\necho hi\n", WriteRequest::default()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn parents_are_created_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        write_text_file(
            &path,
            "x",
            WriteRequest {
                create_parents: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"x");
    }

    #[test]
    fn directories_and_missing_files_report_distinct_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_text_file(dir.path()).unwrap_err();
        assert_eq!(
            err.message,
            format!(
                "Cannot read directory as text file: {}",
                dir.path().display()
            )
        );
        let missing = dir.path().join("nope");
        assert_eq!(
            read_text_file(&missing).unwrap_err().code,
            FsErrorCode::NotFound
        );
    }

    #[test]
    fn revision_id_uses_truncated_milliseconds() {
        assert_eq!(
            revision_id(1700000000123.9, 42),
            "mtime:1700000000123:size:42"
        );
    }

    #[test]
    fn file_sizes_format_like_the_original() {
        assert_eq!(format_file_size(1023), "1023B");
        assert_eq!(format_file_size(1536), "1.5KB");
        assert_eq!(format_file_size(256 * 1024), "256KB");
        assert_eq!(format_file_size(3 * 1024 * 1024), "3MB");
    }
}
