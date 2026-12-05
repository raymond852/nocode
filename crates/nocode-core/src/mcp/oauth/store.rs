//! 共享凭据文件：`<数据根>/v2/credentials.json`（默认 `~/.nocode/v2/credentials.json`）。
//!
//! 格式与原版一致：值是 `enc:v1:` 开头的 AES-256-GCM 密文，
//! 写入走目录锁 + 原子 rename。这里只碰 `mcp:oauth:*` 和 `provider:*` 键；其余键（账号登录等）
//! 按原始密文保留，既不解密也不改动。
//!
//! 加密密钥：首次使用时随机生成的 `<数据根>/v2/.credential-secret`（0600），
//! 不读环境变量。拿不到时读写密文直接报错，不退回任何可推导或没落盘的密钥。

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::McpError;

const ENCRYPTED_VALUE_PREFIX: &str = "enc:v1:";
const IV_BYTES: usize = 12;
const AUTH_TAG_BYTES: usize = 16;

pub const LOCK_RETRY_DELAYS_MS: [u64; 5] = [25, 50, 100, 200, 400];
pub const LOCK_OWNERLESS_GRACE_MS: u64 = 100;
const LOCK_MAX_WAIT_MS: u64 = 8_000;
const LOCK_CLOCK_SKEW_MS: f64 = 300_000.0;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("系统随机源不可用");
    bytes
}

pub fn base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_hex(text: &str) -> String {
    to_hex(&Sha256::digest(text.as_bytes()))
}

/// 凭据文件：`<数据根>/v2/credentials.json`。
/// 数据根就是 `~/.nocode`，不再由基目录再拼一层。
pub fn credentials_path() -> PathBuf {
    if cfg!(test) {
        // 测试绝不碰用户的真实凭据
        return std::env::temp_dir().join("nocode-core-tests/v2/credentials.json");
    }
    nocode_providers::config::data_dir()
        .join("v2")
        .join("credentials.json")
}

/// 主密钥：只来自 `.credential-secret` 文件。`None` = 既读不到也没能落盘：这时
/// 凭据读写报错，绝不能拿一个没持久化的密钥去加密，否则下次启动就解不开了。
fn credential_secret() -> Option<String> {
    cached_random_secret(&secret_file_path())
}

/// 进程内按文件路径缓存（测试与多实例会改数据目录，不能只缓存值）。
/// 失败不缓存：别的进程正在创建时下一次调用就能读到。
fn cached_random_secret(path: &Path) -> Option<String> {
    static CACHE: std::sync::Mutex<Option<(PathBuf, String)>> = std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_path, secret)) = cache.as_ref() {
        if cached_path == path {
            return Some(secret.clone());
        }
    }
    let secret = load_or_create_random_secret(path)?;
    *cache = Some((path.to_path_buf(), secret.clone()));
    Some(secret)
}

/// 随机凭据密钥文件：与凭据文件同目录的 `.credential-secret`。
fn secret_file_path() -> PathBuf {
    credentials_path().with_file_name(".credential-secret")
}

/// 读现有密钥文件：`Ok(None)` 表示文件在但内容为空。
fn read_secret_file(path: &Path) -> std::io::Result<Option<String>> {
    let text = fs::read_to_string(path)?;
    let secret = text.trim();
    Ok((!secret.is_empty()).then(|| secret.to_string()))
}

/// 写一个内容完整、已刷盘的 0600 文件（`create_new`，不覆盖）。
fn write_new_synced(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// 原子发布新密钥：先写满并刷盘一个临时文件，再 `hard_link` 到正式路径。
/// link 不覆盖已有文件，并发时只有一个进程赢（其余拿到 `AlreadyExists`），
/// 别的进程也不会读到写了一半的文件。不支持硬链接的文件系统退回 `create_new`
/// 直写，失败就删掉自己建的残文件。
fn publish_secret_file(path: &Path, secret: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let content = format!("{secret}\n");
    let temp = directory.join(format!(
        ".credential-secret.{}.{}.tmp",
        std::process::id(),
        to_hex(&random_bytes::<8>())
    ));
    write_new_synced(&temp, content.as_bytes())?;
    let linked = fs::hard_link(&temp, path);
    let _ = fs::remove_file(&temp);
    match linked {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            write_new_synced(path, content.as_bytes()).inspect_err(|error| {
                if error.kind() != ErrorKind::AlreadyExists {
                    let _ = fs::remove_file(path);
                }
            })
        }
        result => result,
    }
}

/// 首次使用时生成 32 字节随机数并 0600 落盘，之后一直复用。返回值永远是
/// 盘上那一份（并发创建时输家读回赢家的）；读不到、写不进或文件为空都返回
/// `None`——空文件不自动修复：没法确认别的进程没在用它，交给用户删掉重来。
fn load_or_create_random_secret(path: &Path) -> Option<String> {
    let unusable = |reason: &dyn std::fmt::Display| {
        tracing::warn!(
            "credential secret file {} unusable ({reason}); encrypted credentials are unavailable",
            path.display()
        );
        None
    };
    match read_secret_file(path) {
        Ok(Some(secret)) => return Some(secret),
        Ok(None) => return unusable(&"empty file; delete it to regenerate"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return unusable(&error),
    }
    match publish_secret_file(path, &base64url(&random_bytes::<32>())) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return unusable(&error),
    }
    match read_secret_file(path) {
        Ok(Some(secret)) => Some(secret),
        Ok(None) => unusable(&"empty file"),
        Err(error) => unusable(&error),
    }
}

#[derive(Debug)]
pub enum LockError {
    Timeout(String),
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout(message) => f.write_str(message),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

/// 目录锁：`<path>.lock/owner-<token>.json`，和原版 `acquireFileLock` 互斥。
/// 释放放在 `Drop` 里：授权事务被取消时也不能把锁留下。
pub struct FileLock {
    directory: PathBuf,
    owner: PathBuf,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.owner);
        let _ = fs::remove_dir(&self.directory);
    }
}

fn is_owner_entry(name: &str) -> bool {
    name.starts_with("owner-") && name.ends_with(".json")
}

fn directory_entries(directory: &Path) -> std::io::Result<Vec<String>> {
    fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect()
}

fn create_lock(directory: &Path, owner: &Path, payload: &str) -> std::io::Result<()> {
    fs::create_dir(directory)?;
    let written = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(owner)?;
        file.write_all(payload.as_bytes())?;
        let owners: Vec<String> = directory_entries(directory)?
            .into_iter()
            .filter(|name| is_owner_entry(name))
            .collect();
        let mine = owner
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        if owners.len() != 1 || Some(&owners[0]) != mine.as_ref() {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                "lock ownership changed",
            ));
        }
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(owner);
        let _ = fs::remove_dir(directory);
        // 刚建的目录被别人回收了：按竞争失败重试
        return Err(match error.kind() {
            ErrorKind::NotFound => std::io::Error::new(ErrorKind::AlreadyExists, error),
            _ => error,
        });
    }
    Ok(())
}

fn modified_ms(path: &Path) -> Option<f64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(elapsed.as_secs_f64() * 1000.0)
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: 信号 0 不投递，只查询进程是否存在。
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn process_alive(_pid: i32) -> bool {
    true
}

/// owner 已退出，或者 owner 信息损坏且超过 grace。
fn owner_reclaimable(owner: &Path, grace_ms: u64) -> bool {
    let Ok(raw) = fs::read_to_string(owner) else {
        return false;
    };
    let observed_at = now_ms() as f64;
    let metadata: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let valid_time = |value: f64| (0.0..=observed_at + LOCK_CLOCK_SKEW_MS).contains(&value);
    let created_at = metadata
        .get("createdAt")
        .and_then(Value::as_f64)
        .filter(|value| valid_time(*value))
        .or_else(|| modified_ms(owner).filter(|value| valid_time(*value)))
        .unwrap_or(observed_at);
    let pid = metadata
        .get("pid")
        .and_then(Value::as_i64)
        .filter(|pid| *pid > 0)
        .and_then(|pid| i32::try_from(pid).ok());
    match pid {
        Some(pid) => !process_alive(pid),
        None => observed_at - created_at >= grace_ms as f64,
    }
}

/// 只回收 owner 已退出或损坏超过 grace 的锁；等待者自己等了多久不能证明锁已失效。
fn remove_abandoned_lock(directory: &Path, grace_ms: u64) -> bool {
    let Ok(metadata) = fs::metadata(directory) else {
        return false;
    };
    if !metadata.is_dir() {
        // 升级前遗留的单文件锁
        return owner_reclaimable(directory, grace_ms) && fs::remove_file(directory).is_ok();
    }
    let Ok(entries) = directory_entries(directory) else {
        return false;
    };
    let owners: Vec<&String> = entries.iter().filter(|name| is_owner_entry(name)).collect();
    if let [owner] = owners.as_slice() {
        let owner = directory.join(owner);
        if !owner_reclaimable(&owner, grace_ms) {
            return false;
        }
        // 按唯一 owner 文件删除相当于所有权校验：目录被换过时 rmdir 会因非空失败
        let _ = fs::remove_file(owner);
        return fs::remove_dir(directory).is_ok();
    }
    let observed_at = now_ms() as f64;
    let age = modified_ms(directory).map_or(0.0, |modified| observed_at - modified);
    if age < grace_ms as f64 {
        return false;
    }
    if owners
        .iter()
        .any(|owner| !owner_reclaimable(&directory.join(owner), grace_ms))
    {
        return false;
    }
    for entry in &entries {
        let _ = fs::remove_file(directory.join(entry));
    }
    fs::remove_dir(directory).is_ok()
}

/// 对齐原版 `acquireFileLock`：达到 `max_wait_ms` 后不再做回收，避免越过上限误删新锁。
pub async fn acquire_file_lock(
    path: &Path,
    retry_delays_ms: &[u64],
    ownerless_grace_ms: u64,
    max_wait_ms: u64,
) -> Result<FileLock, LockError> {
    let directory = PathBuf::from(format!("{}.lock", path.display()));
    if let Some(parent) = directory.parent() {
        fs::create_dir_all(parent).map_err(LockError::Io)?;
    }
    let pid = std::process::id();
    let token = format!("{pid}-{}-{}", now_ms(), to_hex(&random_bytes::<8>()));
    let owner = directory.join(format!("owner-{token}.json"));
    let payload = format!(
        "{}\n",
        json!({"pid": pid, "createdAt": now_ms(), "token": token})
    );
    let grace_ms = ownerless_grace_ms.min(max_wait_ms / 2);
    let started_at = Instant::now();
    let timed_out = |waited_ms: u128| {
        LockError::Timeout(format!(
            "Timed out after {waited_ms}ms waiting for the NoCode file lock: {}",
            directory.display()
        ))
    };
    for attempt in 0.. {
        match create_lock(&directory, &owner, &payload) {
            Ok(()) => return Ok(FileLock { directory, owner }),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(LockError::Io(error)),
        }
        let elapsed_ms = started_at.elapsed().as_millis();
        if elapsed_ms >= u128::from(max_wait_ms) {
            return Err(timed_out(elapsed_ms));
        }
        if remove_abandoned_lock(&directory, grace_ms) {
            continue;
        }
        let remaining_ms = max_wait_ms.saturating_sub(elapsed_ms as u64);
        let Some(last) = retry_delays_ms.last() else {
            return Err(timed_out(elapsed_ms));
        };
        let delay_ms = retry_delays_ms.get(attempt).unwrap_or(last);
        tokio::time::sleep(Duration::from_millis((*delay_ms).min(remaining_ms))).await;
    }
    unreachable!("上面的循环只从内部返回")
}

fn store_error(message: String) -> McpError {
    McpError::Authorization(message)
}

fn decrypt_error(detail: &str) -> McpError {
    store_error(format!("Credential decrypt failed: {detail}"))
}

fn write_private_file(
    path: &Path,
    flags: &mut fs::OpenOptions,
    content: &[u8],
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        flags.mode(0o600);
    }
    flags
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(content)
}

fn atomic_write_private(path: &Path, content: &str) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = directory.join(format!(
        ".{name}.{}.{}.{}.tmp",
        std::process::id(),
        now_ms(),
        to_hex(&random_bytes::<8>())
    ));
    fs::create_dir_all(directory)?;
    let written = write_private_file(&temp, &mut fs::OpenOptions::new(), content.as_bytes())
        .and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// 按内容命名备份：同一份损坏文件被反复读到时只留一份证据。
fn backup_corrupt_file(path: &Path) -> std::io::Result<PathBuf> {
    let content = fs::read(path)?;
    let content_id = &to_hex(&Sha256::digest(&content))[..24];
    let backup = PathBuf::from(format!("{}.corrupt-{content_id}.bak", path.display()));
    match write_private_file(&backup, &mut fs::OpenOptions::new(), &content) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
        _ => Ok(backup),
    }
}

pub struct CredentialStore {
    path: PathBuf,
    /// `None`：主密钥不可用（见 [`credential_secret`]），密文一律读写报错。
    key: Option<LessSafeKey>,
    /// 同进程先排队，只让队首去竞争目录锁。
    queue: tokio::sync::Mutex<()>,
}

impl CredentialStore {
    /// 用户级凭据文件，主密钥见 [`credential_secret`]。
    pub fn for_user() -> Self {
        let key = credential_secret().map(|secret| Self::key_from(&secret));
        Self::with_key(credentials_path(), key)
    }

    fn key_from(secret: &str) -> LessSafeKey {
        let digest = Sha256::digest(secret.as_bytes());
        let key = UnboundKey::new(&aead::AES_256_GCM, digest.as_slice())
            .expect("SHA-256 输出正好是 AES-256 的密钥长度");
        LessSafeKey::new(key)
    }

    pub fn new(path: PathBuf, secret: &str) -> Self {
        Self::with_key(path, Some(Self::key_from(secret)))
    }

    fn with_key(path: PathBuf, key: Option<LessSafeKey>) -> Self {
        Self {
            path,
            key,
            queue: tokio::sync::Mutex::new(()),
        }
    }

    fn key(&self) -> Result<&LessSafeKey, McpError> {
        self.key.as_ref().ok_or_else(|| {
            store_error(format!(
                "NoCode credential secret is unavailable: {}",
                secret_file_path().display()
            ))
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn encrypt(&self, value: &str) -> Result<String, McpError> {
        let iv = random_bytes::<IV_BYTES>();
        let mut buffer = value.as_bytes().to_vec();
        let tag = self
            .key()?
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut buffer)
            .map_err(|_| store_error("Credential encrypt failed".to_string()))?;
        Ok(format!(
            "{ENCRYPTED_VALUE_PREFIX}{}.{}.{}",
            base64url(&iv),
            base64url(tag.as_ref()),
            base64url(&buffer)
        ))
    }

    fn decrypt(&self, value: &str) -> Result<String, McpError> {
        let Some(payload) = value.strip_prefix(ENCRYPTED_VALUE_PREFIX) else {
            return Ok(value.to_string());
        };
        let key = self.key()?;
        let parts: Vec<&str> = payload.split('.').collect();
        let [iv, tag, cipher] = parts.as_slice() else {
            return Err(decrypt_error("invalid ciphertext format"));
        };
        if iv.is_empty() || tag.is_empty() || cipher.is_empty() {
            return Err(decrypt_error("invalid ciphertext format"));
        }
        let decode = |text: &str| {
            URL_SAFE_NO_PAD
                .decode(text)
                .map_err(|_| decrypt_error("invalid ciphertext format"))
        };
        let iv: [u8; IV_BYTES] = decode(iv)?
            .try_into()
            .map_err(|_| decrypt_error("invalid IV length"))?;
        let tag = decode(tag)?;
        if tag.len() != AUTH_TAG_BYTES {
            return Err(decrypt_error("invalid auth tag length"));
        }
        let mut buffer = decode(cipher)?;
        buffer.extend_from_slice(&tag);
        let plain = key
            .open_in_place(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut buffer)
            .map_err(|_| decrypt_error("key mismatch or corrupted ciphertext"))?;
        String::from_utf8(plain.to_vec())
            .map_err(|_| decrypt_error("key mismatch or corrupted ciphertext"))
    }

    fn read_raw(&self) -> Result<BTreeMap<String, String>, McpError> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(_) => {
                return Err(store_error(format!(
                    "Unable to read shared NoCode credentials: {}",
                    self.path.display()
                )))
            }
        };
        serde_json::from_str(&raw).map_err(|_| {
            // 损坏文件若被当成空对象保存，会一次抹掉其他进程的全部凭据：保留现场后失败
            let evidence = backup_corrupt_file(&self.path)
                .map(|backup| format!(" Backup: {}", backup.display()))
                .unwrap_or_default();
            store_error(format!(
                "Shared NoCode credentials are corrupt: {}.{evidence}",
                self.path.display()
            ))
        })
    }

    /// 锁覆盖完整的读改写：原子 rename 只防半写，防不了旧快照覆盖新键。
    async fn mutate<T>(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, String>) -> Result<T, McpError>,
    ) -> Result<T, McpError> {
        let _queue = self.queue.lock().await;
        let _lock = acquire_file_lock(
            &self.path,
            &LOCK_RETRY_DELAYS_MS,
            LOCK_OWNERLESS_GRACE_MS,
            LOCK_MAX_WAIT_MS,
        )
        .await
        .map_err(|error| store_error(error.to_string()))?;
        let mut record = self.read_raw()?;
        let result = change(&mut record)?;
        let text = serde_json::to_string_pretty(&record)
            .map_err(|error| store_error(error.to_string()))?;
        atomic_write_private(&self.path, &format!("{text}\n")).map_err(|error| {
            store_error(format!(
                "Unable to write shared NoCode credentials: {error}"
            ))
        })?;
        Ok(result)
    }

    pub fn load(&self, key: &str) -> Result<Option<String>, McpError> {
        self.read_raw()?
            .get(key)
            .map(|value| self.decrypt(value))
            .transpose()
    }

    pub fn load_many(&self, keys: &[&str]) -> Result<Vec<Option<String>>, McpError> {
        let record = self.read_raw()?;
        keys.iter()
            .map(|key| {
                record
                    .get(*key)
                    .map(|value| self.decrypt(value))
                    .transpose()
            })
            .collect()
    }

    pub async fn save_many(&self, entries: &[(String, String)]) -> Result<(), McpError> {
        let encrypted = entries
            .iter()
            .map(|(key, value)| Ok((key.clone(), self.encrypt(value)?)))
            .collect::<Result<Vec<_>, McpError>>()?;
        self.mutate(|record| {
            record.extend(encrypted);
            Ok(())
        })
        .await
    }

    pub async fn save(&self, key: &str, value: &str) -> Result<(), McpError> {
        self.save_many(&[(key.to_string(), value.to_string())])
            .await
    }

    /// 当前值等于 `expected` 才删除。
    pub async fn delete_if_value(&self, key: &str, expected: &str) -> Result<bool, McpError> {
        self.delete_many_if_value(key, expected, &[key.to_string()])
            .await
    }

    /// 条件事务：`guard_key` 的值匹配才删除全部 `keys`，否则一个都不删。凭据失效必须是
    /// 整对的：过期事务不能删掉 winner 的 canonical，也不能只删掉它的一半镜像。
    pub async fn delete_many_if_value(
        &self,
        guard_key: &str,
        expected: &str,
        keys: &[String],
    ) -> Result<bool, McpError> {
        self.mutate(|record| {
            let matches = match record.get(guard_key) {
                Some(value) => self.decrypt(value)? == expected,
                None => false,
            };
            if matches {
                for key in keys {
                    record.remove(key);
                }
            }
            Ok(matches)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(dir: &Path) -> CredentialStore {
        CredentialStore::new(dir.join("v2/credentials.json"), "fixture-secret")
    }

    /// 原版 `createZCodeCredentialCipher` 用同一密钥在 Node 里产生的密文。
    const NODE_CIPHERTEXT: &str =
        "enc:v1:AAECAwQFBgcICQoL.0EqyAuapF-rm3sGvreIBOQ.0Ce0Hx6SE4rMJP2o4eFhLmmBc_I";

    #[test]
    fn decrypts_a_value_the_original_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        assert_eq!(
            store.decrypt(NODE_CIPHERTEXT).unwrap(),
            "{\"access_token\":\"t\"}"
        );
    }

    #[test]
    fn encrypt_round_trips_with_a_fresh_iv_each_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        let one = store.encrypt("secret").unwrap();
        let two = store.encrypt("secret").unwrap();
        assert!(one.starts_with("enc:v1:"));
        assert!(!one.contains("secret"));
        assert_ne!(one, two);
        assert_eq!(store.decrypt(&one).unwrap(), "secret");
    }

    /// 随机密钥文件只创建一次、跨调用复用、权限 0600，目录里不留临时文件。
    #[test]
    fn random_secret_file_is_created_once_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2/.credential-secret");
        let first = load_or_create_random_secret(&path).unwrap();
        let second = load_or_create_random_secret(&path).unwrap();
        assert_eq!(first, second, "复用同一份随机密钥");
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{first}\n"));
        let names = directory_entries(path.parent().unwrap()).unwrap();
        assert_eq!(names, vec![".credential-secret".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// 并发首次创建：所有调用方拿到的都是盘上那同一份。
    #[test]
    fn concurrent_creation_converges_on_one_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2/.credential-secret");
        let secrets: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| load_or_create_random_secret(&path).unwrap()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let on_disk = fs::read_to_string(&path).unwrap().trim().to_string();
        assert!(secrets.iter().all(|secret| *secret == on_disk), "{secrets:?}");
    }

    /// 空的密钥文件：不现场生成一次性密钥（用它加密的凭据下次就解不开），
    /// 也不动那个文件。
    #[test]
    fn an_empty_secret_file_yields_none_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credential-secret");
        fs::write(&path, "\n").unwrap();
        assert_eq!(load_or_create_random_secret(&path), None);
        assert_eq!(load_or_create_random_secret(&path), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "\n");
    }

    /// 主密钥不可用：拒绝读写密文、不碰文件，手写的明文值照常读。
    #[tokio::test]
    async fn without_a_secret_ciphertext_is_neither_written_nor_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let cipher = CredentialStore::new(path.clone(), "fixture-secret")
            .encrypt("v")
            .unwrap();
        let original = serde_json::json!({"provider/x": cipher, "provider/plain": "p"}).to_string();
        fs::write(&path, &original).unwrap();
        let store = CredentialStore::with_key(path.clone(), None);
        assert!(store.save("provider/y", "new").await.is_err());
        assert!(store.load("provider/x").is_err());
        assert_eq!(store.load("provider/plain").unwrap().as_deref(), Some("p"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn decrypt_rejects_a_wrong_key_and_malformed_values_but_passes_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let other = CredentialStore::new(dir.path().join("x"), "other-secret");
        let error = other.decrypt(NODE_CIPHERTEXT).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Credential decrypt failed: key mismatch or corrupted ciphertext"
        );
        assert_eq!(
            other.decrypt("enc:v1:only.two").unwrap_err().to_string(),
            "Credential decrypt failed: invalid ciphertext format"
        );
        assert_eq!(
            other
                .decrypt("enc:v1:AAEC.AAEC.AAEC")
                .unwrap_err()
                .to_string(),
            "Credential decrypt failed: invalid IV length"
        );
        assert_eq!(other.decrypt("plain").unwrap(), "plain");
    }

    #[tokio::test]
    async fn saving_keeps_other_keys_as_opaque_ciphertext() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        // 别的密钥写的账号凭据：解不开也必须原样留下
        fs::write(store.path(), r#"{"oauth:zai:access_token":"enc:v1:a.b.c"}"#).unwrap();
        store.save("mcp:oauth:x:tokens", "value").await.unwrap();

        let raw: BTreeMap<String, String> =
            serde_json::from_str(&fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(raw["oauth:zai:access_token"], "enc:v1:a.b.c");
        assert!(raw["mcp:oauth:x:tokens"].starts_with("enc:v1:"));
        assert_eq!(
            store.load("mcp:oauth:x:tokens").unwrap().as_deref(),
            Some("value")
        );
        assert_eq!(store.load("missing").unwrap(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_corrupt_file_is_backed_up_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "{not json").unwrap();

        let error = store.save("k", "v").await.unwrap_err().to_string();
        assert!(
            error.starts_with("Shared NoCode credentials are corrupt:"),
            "{error}"
        );
        assert!(error.contains("Backup: "), "{error}");
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "{not json");
        let backups: Vec<_> = directory_entries(store.path().parent().unwrap())
            .unwrap()
            .into_iter()
            .filter(|name| name.contains(".corrupt-") && name.ends_with(".bak"))
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[tokio::test]
    async fn conditional_delete_only_fires_on_the_expected_value() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        store
            .save_many(&[
                ("guard".to_string(), "v1".to_string()),
                ("extra".to_string(), "x".to_string()),
            ])
            .await
            .unwrap();
        let keys = ["guard".to_string(), "extra".to_string()];
        assert!(!store
            .delete_many_if_value("guard", "stale", &keys)
            .await
            .unwrap());
        assert_eq!(store.load("extra").unwrap().as_deref(), Some("x"));
        assert!(store
            .delete_many_if_value("guard", "v1", &keys)
            .await
            .unwrap());
        assert_eq!(store.load("guard").unwrap(), None);
        assert_eq!(store.load("extra").unwrap(), None);
        assert!(!store.delete_if_value("guard", "v1").await.unwrap());
    }

    #[tokio::test]
    async fn lock_excludes_a_second_owner_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let first = acquire_file_lock(&path, &[5], 100, 200).await.unwrap();
        let blocked = acquire_file_lock(&path, &[5], 100, 40).await;
        assert!(matches!(blocked, Err(LockError::Timeout(_))));
        drop(first);
        assert!(!dir.path().join("file.lock").exists());
        drop(acquire_file_lock(&path, &[5], 100, 200).await.unwrap());
    }

    #[tokio::test]
    async fn lock_reclaims_a_dead_owner_but_not_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let directory = dir.path().join("file.lock");
        fs::create_dir(&directory).unwrap();
        // 原版格式的 owner：进程已退出
        let dead = u32::MAX / 2;
        fs::write(
            directory.join("owner-dead.json"),
            json!({"pid": dead, "createdAt": now_ms(), "token": "dead"}).to_string(),
        )
        .unwrap();
        drop(acquire_file_lock(&path, &[5], 100, 200).await.unwrap());

        fs::create_dir(&directory).unwrap();
        fs::write(
            directory.join("owner-live.json"),
            json!({"pid": std::process::id(), "createdAt": 0, "token": "live"}).to_string(),
        )
        .unwrap();
        let blocked = acquire_file_lock(&path, &[5], 100, 40).await;
        assert!(matches!(blocked, Err(LockError::Timeout(_))));
    }

    #[tokio::test]
    async fn lock_reclaims_an_ownerless_directory_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let directory = dir.path().join("file.lock");
        fs::create_dir(&directory).unwrap();
        let owner = fs::File::create(directory.join("owner-broken.json")).unwrap();
        owner
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        drop(owner);
        drop(acquire_file_lock(&path, &[5], 10, 200).await.unwrap());
    }

    #[test]
    fn credentials_path_never_points_at_the_real_home_in_tests() {
        let path = credentials_path();
        assert!(path.starts_with(std::env::temp_dir()), "{}", path.display());
    }
}
