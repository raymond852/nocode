//! 读取视图片段：对齐原版 `services/src/gen-ui/adapters/files.ts` 与
//! `shared/src/gen-ui/contract.ts` 的引用路径校验。
//!
//! 路径必须落在整个 visualizations 根下（不只是当前会话的目录：fork 出来的会话要能读父会话
//! 写的文件），根以下任何一段是符号链接都拒绝，文件必须是普通文件、严格 UTF-8 的 HTML 片段。

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::{output_root, GenUiError};

/// 片段读取上限（原版 5,000,000 字节；skill 要求片段 1 MB 以内）。
pub const MAX_DOCUMENT_BYTES: u64 = 5_000_000;
const MAX_PATH_CHARS: usize = 4096;

/// 读出来的片段：`path` 是规范化后的绝对路径，状态和去重都按它算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub path: String,
    pub html: String,
}

fn file_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*\.html$").expect("valid regex"))
}

/// 视图文件名：小写连字符 slug + `.html`。
pub fn valid_file_name(name: &str) -> bool {
    file_name_re().is_match(name)
}

fn document_markup_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)<(?:!doctype\b|/?(?:html|head|body)(?:\s|>))").expect("valid regex")
    })
}

/// 引用里 `path` 的形状：绝对路径、无控制字符、无 `..`、文件名是小写连字符 slug + `.html`。
pub fn validate_reference_path(path: &str) -> Result<(), GenUiError> {
    if path.is_empty() || path.chars().count() > MAX_PATH_CHARS {
        return Err(GenUiError::invalid(
            "Visualization path is empty or too long",
        ));
    }
    if path.contains(['\0', '\r', '\n']) {
        return Err(GenUiError::invalid(
            "Visualization path contains control characters",
        ));
    }
    if !Path::new(path).is_absolute() {
        return Err(GenUiError::invalid("Visualization path must be absolute"));
    }
    let mut segments = path.split(['/', '\\']);
    if segments.any(|segment| segment == "..") {
        return Err(GenUiError::invalid(
            "Visualization path must not contain `..`",
        ));
    }
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    if !file_name_re().is_match(name) {
        return Err(GenUiError::invalid(
            "Visualization file name must be a lowercase hyphenated `.html` name",
        ));
    }
    Ok(())
}

/// 片段不能是完整文档：宿主负责 `<!doctype>`、`<html>`、`<head>`、`<body>`。
pub fn assert_fragment(html: &str) -> Result<(), GenUiError> {
    if document_markup_re().is_match(html) {
        return Err(GenUiError::invalid(
            "Visualization source must be an HTML fragment, not a complete document",
        ));
    }
    Ok(())
}

fn not_found(path: &str) -> GenUiError {
    GenUiError::NotFound(format!("Visualization file not found: {path}"))
}

/// `path` 相对 visualizations 根的部分；根本身和它的规范路径两种写法都认。
fn relative_to_root<'a>(path: &'a Path, root: &Path, real_root: &Path) -> Option<&'a Path> {
    let relative = path
        .strip_prefix(real_root)
        .or_else(|_| path.strip_prefix(root))
        .ok()?;
    let normal = relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    (normal && relative.components().next().is_some()).then_some(relative)
}

/// 校验并读取一个视图片段。
pub fn read_document(data_dir: &Path, path: &str) -> Result<Document, GenUiError> {
    validate_reference_path(path)?;
    let root = output_root(data_dir);
    let real_root = std::fs::canonicalize(&root).map_err(|_| not_found(path))?;
    let relative = relative_to_root(Path::new(path), &root, &real_root).ok_or_else(|| {
        GenUiError::invalid("Visualization path is outside the visualization directory")
    })?;
    // 根以下逐段 lstat：中间段必须是目录，最后一段必须是普通文件，任何一段是链接都拒绝
    let mut current = real_root.clone();
    let mut components = relative.components().peekable();
    let mut file_meta = None;
    while let Some(component) = components.next() {
        current.push(component.as_os_str());
        let meta = std::fs::symlink_metadata(&current).map_err(|_| not_found(path))?;
        if meta.file_type().is_symlink() {
            return Err(GenUiError::invalid(
                "Visualization path must not contain symbolic links",
            ));
        }
        if components.peek().is_some() {
            if !meta.is_dir() {
                return Err(not_found(path));
            }
        } else {
            if !meta.is_file() {
                return Err(GenUiError::invalid(
                    "Visualization path is not a regular file",
                ));
            }
            if meta.len() > MAX_DOCUMENT_BYTES {
                return Err(GenUiError::invalid("Visualization file is too large"));
            }
            file_meta = Some(meta);
        }
    }
    let file_meta = file_meta.ok_or_else(|| not_found(path))?;
    let canonical = std::fs::canonicalize(&current).map_err(|_| not_found(path))?;
    if !canonical.starts_with(&real_root) {
        return Err(GenUiError::invalid(
            "Visualization path is outside the visualization directory",
        ));
    }
    let bytes = read_no_follow(&canonical, &file_meta)?;
    let html = String::from_utf8(bytes)
        .map_err(|_| GenUiError::invalid("Visualization file is not valid UTF-8"))?;
    assert_fragment(&html)?;
    Ok(Document {
        path: canonical.to_string_lossy().into_owned(),
        html,
    })
}

/// 不跟随链接打开，并确认打开的就是刚才 lstat 看到的那个文件（防检查与读取之间被换掉）。
fn read_no_follow(path: &PathBuf, expected: &std::fs::Metadata) -> Result<Vec<u8>, GenUiError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|e| GenUiError::Io(format!("Failed to open visualization file: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file
            .metadata()
            .map_err(|e| GenUiError::Io(format!("Failed to read visualization file: {e}")))?;
        if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
            return Err(GenUiError::invalid(
                "Visualization file changed while it was being read",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = expected;
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| GenUiError::Io(format!("Failed to read visualization file: {e}")))?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(GenUiError::invalid("Visualization file is too large"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _guard: tempfile::TempDir,
        data: PathBuf,
        dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let guard = tempfile::tempdir().unwrap();
        let data = guard.path().canonicalize().unwrap();
        let dir = data.join("visualizations").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        Fixture {
            _guard: guard,
            data,
            dir,
        }
    }

    fn write(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn reference_paths_follow_the_wire_schema() {
        for ok in ["/a/b/demo.html", "/a/chart-2.html"] {
            assert!(validate_reference_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "demo.html",
            "./demo.html",
            "/a/../demo.html",
            "/a/Demo.html",
            "/a/demo_chart.html",
            "/a/demo.htm",
            "/a/-demo.html",
            "/a/demo-.html",
            "/a/de\nmo.html",
            "/a/demo.html\0",
        ] {
            assert!(validate_reference_path(bad).is_err(), "{bad:?}");
        }
        assert!(validate_reference_path(&format!("/{}.html", "a".repeat(4100))).is_err());
    }

    #[test]
    fn reads_fragments_inside_any_session_directory() {
        let f = fixture();
        let path = write(&f.dir, "demo.html", "<div id=\"x\">hi</div>");
        let doc = read_document(&f.data, &path).unwrap();
        assert_eq!(doc.html, "<div id=\"x\">hi</div>");
        assert_eq!(doc.path, path);
        // 另一个会话（父会话）的目录也能读
        let other = f.data.join("visualizations").join("parent");
        std::fs::create_dir_all(&other).unwrap();
        let path = write(&other, "chart.html", "<svg></svg>");
        assert!(read_document(&f.data, &path).is_ok());
    }

    #[test]
    fn rejects_paths_outside_the_root_and_missing_files() {
        let f = fixture();
        let outside = write(&f.data, "demo.html", "<div></div>");
        assert!(matches!(
            read_document(&f.data, &outside),
            Err(GenUiError::Invalid(_))
        ));
        let missing = f.dir.join("missing.html");
        assert!(matches!(
            read_document(&f.data, &missing.to_string_lossy()),
            Err(GenUiError::NotFound(_))
        ));
        // 直接放在根下的文件也算在根内
        let top = write(&f.data.join("visualizations"), "top.html", "<p></p>");
        assert!(read_document(&f.data, &top).is_ok());
    }

    #[test]
    fn rejects_complete_documents_bad_utf8_and_oversized_files() {
        let f = fixture();
        for body in [
            "<!DOCTYPE html><p></p>",
            "<html><p></p></html>",
            "<p></p></body>",
            "<HEAD>",
        ] {
            let path = write(&f.dir, "doc.html", body);
            assert!(read_document(&f.data, &path).is_err(), "{body}");
        }
        // <header> 不是 <head>
        let path = write(&f.dir, "header.html", "<header>x</header>");
        assert!(read_document(&f.data, &path).is_ok());
        let path = f.dir.join("bytes.html");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_document(&f.data, &path.to_string_lossy()).is_err());
        let path = f.dir.join("big.html");
        std::fs::write(&path, vec![b'a'; MAX_DOCUMENT_BYTES as usize + 1]).unwrap();
        assert!(read_document(&f.data, &path.to_string_lossy()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symbolic_links_anywhere_below_the_root() {
        let f = fixture();
        let target = write(&f.data, "secret.html", "<p>secret</p>");
        let link = f.dir.join("link.html");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_document(&f.data, &link.to_string_lossy()).is_err());
        // 目录段是链接
        let real = f.data.join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        write(&real, "demo.html", "<p></p>");
        let linked_dir = f.data.join("visualizations").join("linked");
        std::os::unix::fs::symlink(&real, &linked_dir).unwrap();
        assert!(read_document(&f.data, &linked_dir.join("demo.html").to_string_lossy()).is_err());
        // 目录不是 html 文件
        let dir_named = f.dir.join("folder.html");
        std::fs::create_dir_all(&dir_named).unwrap();
        assert!(read_document(&f.data, &dir_named.to_string_lossy()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_data_directory_still_resolves() {
        let f = fixture();
        let path = write(&f.dir, "demo.html", "<p></p>");
        let alias = f.data.parent().unwrap().join(format!(
            "alias-{}",
            f.data.file_name().unwrap().to_string_lossy()
        ));
        std::os::unix::fs::symlink(&f.data, &alias).unwrap();
        // 数据目录经链接访问时，引用里的路径仍是规范路径
        let doc = read_document(&alias, &path).unwrap();
        assert_eq!(doc.path, path);
        std::fs::remove_file(&alias).unwrap();
    }
}
