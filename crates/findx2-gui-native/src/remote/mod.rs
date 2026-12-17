//! 远程位置（SFTP / FTP / FTPS / S3）与虚拟文件夹的只读提供者。
//!
//! 位置用 `scheme://[user@]host[:port]/path` 形式表示；S3 用
//! `s3://bucket/prefix`，连接配置保存 endpoint/region/路径风格。本地路径、
//! 归档路径与 `findx-home` 仍走原有快路径，不经过本模块。远程提供者首期
//! 只读：列目录与下载到本地临时缓存供预览/打开，不提供写回。
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

pub mod ftp_backend;
pub mod s3_backend;
pub mod sftp_backend;
pub mod virtual_folders;

pub use virtual_folders::{
    VIRTUAL_PREFIX, VirtualFolder, VirtualFolderSource, builtin_recent_folder, is_virtual_path,
    parse_virtual_location, resolve_paths, virtual_location,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteProtocol {
    Ftp,
    Ftps,
    Sftp,
    S3,
}

impl RemoteProtocol {
    pub fn scheme(self) -> &'static str {
        match self {
            Self::Ftp => "ftp",
            Self::Ftps => "ftps",
            Self::Sftp => "sftp",
            Self::S3 => "s3",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ftp => "FTP",
            Self::Ftps => "FTPS",
            Self::Sftp => "SFTP",
            Self::S3 => "S3",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Ftp | Self::Ftps => 21,
            Self::Sftp => 22,
            Self::S3 => 443,
        }
    }

    pub fn from_scheme(scheme: &str) -> Option<Self> {
        match scheme.to_ascii_lowercase().as_str() {
            "ftp" => Some(Self::Ftp),
            "ftps" => Some(Self::Ftps),
            "sftp" | "ssh" => Some(Self::Sftp),
            "s3" => Some(Self::S3),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteAuthMethod {
    #[default]
    Password,
    PrivateKey,
}

fn default_root() -> String {
    "/".to_string()
}

/// 连接管理器里保存的元数据。密码/私钥口令绝不写入 prefs，只进系统凭据库。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConnection {
    pub id: String,
    pub name: String,
    pub protocol: RemoteProtocol,
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub username: String,
    #[serde(default = "default_root")]
    pub root: String,
    #[serde(default)]
    pub auth: RemoteAuthMethod,
    #[serde(default)]
    pub key_path: Option<String>,
    /// S3 兼容 endpoint（如 `https://s3.amazonaws.com`、`http://127.0.0.1:9000`）；
    /// 留空走 AWS 官方 endpoint。
    #[serde(default)]
    pub s3_endpoint: Option<String>,
    /// S3 region，留空使用 `us-east-1`。
    #[serde(default)]
    pub s3_region: Option<String>,
    /// S3 强制 path-style 寻址（MinIO/R2/本地兼容服务常用）。
    #[serde(default)]
    pub s3_path_style: bool,
}

impl RemoteConnection {
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or_else(|| self.protocol.default_port())
    }

    pub fn root_path(&self) -> String {
        normalize_path(&self.root)
    }

    pub fn s3_region_or_default(&self) -> String {
        self.s3_region
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("us-east-1")
            .to_string()
    }

    /// 侧栏点击该连接时打开的 URL。
    pub fn home_url(&self) -> RemoteUrl {
        RemoteUrl {
            protocol: self.protocol,
            username: if self.protocol == RemoteProtocol::S3 {
                // S3 连接把 Access Key ID 保存在 username 元数据里，但不出现在 URL 中。
                None
            } else {
                (!self.username.is_empty()).then(|| self.username.clone())
            },
            host: self.host.clone(),
            port: self.port,
            path: self.root_path(),
        }
    }

    pub fn credential_key(&self) -> String {
        credential_key(&self.id)
    }

    /// S3 临时凭据的 Session Token 单独存一条凭据，不写入 prefs。
    pub fn session_token_key(&self) -> String {
        format!("{}:session-token", credential_key(&self.id))
    }
}

pub fn credential_key(connection_id: &str) -> String {
    format!("connection:{connection_id}")
}

pub fn new_connection_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{nanos:016x}-{:04x}", SEQ.fetch_add(1, Ordering::Relaxed))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteUrl {
    pub protocol: RemoteProtocol,
    pub username: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    /// 规范化后的 POSIX 绝对路径，始终以 `/` 开头。
    pub path: String,
}

impl RemoteUrl {
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or_else(|| self.protocol.default_port())
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let Some((scheme, rest)) = text.split_once("://") else {
            return Err("不是远程地址（缺少 scheme://）".into());
        };
        let protocol = RemoteProtocol::from_scheme(scheme)
            .ok_or_else(|| format!("不支持的远程协议：{scheme}"))?;
        let (authority, raw_path) = match rest.find('/') {
            Some(ix) => (&rest[..ix], &rest[ix..]),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return Err("远程地址缺少主机名".into());
        }
        let (user_raw, host_port) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let username = user_raw
            .map(|u| u.split_once(':').map(|(name, _)| name).unwrap_or(u))
            .map(percent_decode)
            .filter(|u| !u.is_empty());
        let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
            let end = rest
                .find(']')
                .ok_or_else(|| "IPv6 主机缺少 ]".to_string())?;
            let host = rest[..end].to_string();
            let tail = &rest[end + 1..];
            let port = if let Some(p) = tail.strip_prefix(':') {
                Some(parse_port(p)?)
            } else if tail.is_empty() {
                None
            } else {
                return Err("IPv6 主机后的端口格式无效".into());
            };
            (host, port)
        } else if let Some((h, p)) = host_port.rsplit_once(':') {
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                (h.to_string(), Some(parse_port(p)?))
            } else {
                (host_port.to_string(), None)
            }
        } else {
            (host_port.to_string(), None)
        };
        if host.is_empty() {
            return Err("远程地址缺少主机名".into());
        }
        Ok(Self {
            protocol,
            username,
            host: host.to_ascii_lowercase(),
            port,
            path: normalize_path(&percent_decode(raw_path)),
        })
    }

    pub fn to_url_string(&self) -> String {
        let mut out = String::new();
        out.push_str(self.protocol.scheme());
        out.push_str("://");
        if let Some(user) = &self.username {
            out.push_str(&encode_segment(user));
            out.push('@');
        }
        if self.host.contains(':') {
            out.push('[');
            out.push_str(&self.host);
            out.push(']');
        } else {
            out.push_str(&self.host);
        }
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        out.push_str(&encode_path(&self.path));
        out
    }

    pub fn with_path(&self, path: &str) -> Self {
        let mut next = self.clone();
        next.path = normalize_path(path);
        next
    }

    /// 远程父目录；已在主机根返回 None。
    pub fn parent(&self) -> Option<Self> {
        let path = parent_path(&self.path)?;
        Some(self.with_path(&path))
    }

    /// 面包屑段：`/a/b` -> `[("a", "/a"), ("b", "/a/b")]`。
    pub fn breadcrumbs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut acc = String::new();
        for seg in self.path.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            out.push((seg.to_string(), acc.clone()));
        }
        out
    }

    pub fn child_path(&self, name: &str) -> String {
        if self.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", self.path.trim_end_matches('/'))
        }
    }

    /// 浏览器地址栏显示用：不带密码（本来就不带），保留 scheme/host/user。
    pub fn display(&self) -> String {
        self.to_url_string()
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    let port: u16 = text.parse().map_err(|_| format!("端口无效：{text}"))?;
    if port == 0 {
        return Err("端口不能为 0".into());
    }
    Ok(port)
}

pub fn is_remote_path(text: &str) -> bool {
    let trimmed = text.trim();
    let Some((scheme, _)) = trimmed.split_once("://") else {
        return false;
    };
    RemoteProtocol::from_scheme(scheme).is_some()
}

/// 规范化远程 POSIX 路径：折叠 `.`/`..`/重复斜杠，越界回退到 `/`。
pub fn normalize_path(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn parent_path(path: &str) -> Option<String> {
    let norm = normalize_path(path);
    if norm == "/" {
        return None;
    }
    match norm.rfind('/') {
        Some(0) | None => Some("/".to_string()),
        Some(ix) => Some(norm[..ix].to_string()),
    }
}

fn encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 后端返回的目录项（路径为远端 POSIX 绝对路径）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Clone, Debug)]
pub struct ResolvedAuth {
    pub username: String,
    pub secret: Option<String>,
    pub method: RemoteAuthMethod,
    pub key_path: Option<String>,
    pub session_token: Option<String>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub path_style: bool,
}

impl ResolvedAuth {
    fn plain(username: String, secret: Option<String>, method: RemoteAuthMethod, key_path: Option<String>) -> Self {
        Self {
            username,
            secret,
            method,
            key_path,
            session_token: None,
            endpoint: None,
            region: None,
            path_style: false,
        }
    }
}

/// 系统凭据库抽象。生产环境 Windows 走凭据管理器，其他平台与测试用内存/文件实现。
pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
}

#[derive(Default)]
pub struct MemorySecretStore {
    inner: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| "凭据锁失效".to_string())?
            .get(key)
            .cloned())
    }
    fn set(&self, key: &str, secret: &str) -> Result<(), String> {
        self.inner
            .lock()
            .map_err(|_| "凭据锁失效".to_string())?
            .insert(key.to_string(), secret.to_string());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        self.inner
            .lock()
            .map_err(|_| "凭据锁失效".to_string())?
            .remove(key);
        Ok(())
    }
}

/// Windows 凭据管理器（keyring windows-native）。服务名固定 findx2-remote。
pub struct SystemSecretStore;

const KEYRING_SERVICE: &str = "findx2-remote";

impl SecretStore for SystemSecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        #[cfg(windows)]
        {
            let entry = keyring::Entry::new(KEYRING_SERVICE, key).map_err(|e| e.to_string())?;
            match entry.get_password() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = key;
            Ok(None)
        }
    }

    fn set(&self, key: &str, secret: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let entry = keyring::Entry::new(KEYRING_SERVICE, key).map_err(|e| e.to_string())?;
            entry.set_password(secret).map_err(|e| e.to_string())
        }
        #[cfg(not(windows))]
        {
            let _ = (key, secret);
            Err("当前平台未接入系统凭据库".into())
        }
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let entry = keyring::Entry::new(KEYRING_SERVICE, key).map_err(|e| e.to_string())?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = key;
            Ok(())
        }
    }
}

pub fn system_secret_store() -> Arc<dyn SecretStore> {
    Arc::new(SystemSecretStore)
}

fn connection_matches(conn: &RemoteConnection, url: &RemoteUrl) -> bool {
    if conn.protocol != url.protocol {
        return false;
    }
    if url.protocol == RemoteProtocol::S3 {
        return conn.host.eq_ignore_ascii_case(&url.host);
    }
    if !conn.host.eq_ignore_ascii_case(&url.host)
        || conn.effective_port() != url.effective_port()
    {
        return false;
    }
    match &url.username {
        Some(user) => conn.username.eq_ignore_ascii_case(user),
        None => true,
    }
}

fn resolve_connection<'a>(
    url: &RemoteUrl,
    connections: &'a [RemoteConnection],
) -> Option<&'a RemoteConnection> {
    if url.protocol == RemoteProtocol::S3 {
        // 优先精确匹配 bucket；否则允许一个未绑定 bucket 的 S3 连接（或唯一 S3 连接）。
        if let Some(exact) = connections
            .iter()
            .find(|conn| conn.protocol == RemoteProtocol::S3 && conn.host.eq_ignore_ascii_case(&url.host))
        {
            return Some(exact);
        }
        if let Some(generic) = connections
            .iter()
            .find(|conn| conn.protocol == RemoteProtocol::S3 && conn.host.trim().is_empty())
        {
            return Some(generic);
        }
        let mut s3_conns = connections
            .iter()
            .filter(|conn| conn.protocol == RemoteProtocol::S3);
        let first = s3_conns.next()?;
        return s3_conns.next().is_none().then_some(first);
    }
    connections
        .iter()
        .find(|conn| connection_matches(conn, url))
}

fn resolve_auth(
    url: &RemoteUrl,
    connections: &[RemoteConnection],
    secrets: &dyn SecretStore,
) -> Result<ResolvedAuth, String> {
    if let Some(conn) = resolve_connection(url, connections) {
        if conn.protocol == RemoteProtocol::S3 {
            let secret = secrets.get(&conn.credential_key())?;
            let session_token = secrets.get(&conn.session_token_key())?;
            if conn.username.trim().is_empty() {
                return Err("S3 连接缺少 Access Key ID：请编辑该连接补充".into());
            }
            if secret.as_deref().unwrap_or("").is_empty() {
                return Err("缺少 S3 凭据：请编辑该连接并填写 Secret Access Key".into());
            }
            return Ok(ResolvedAuth {
                username: conn.username.clone(),
                secret,
                method: RemoteAuthMethod::Password,
                key_path: None,
                session_token,
                endpoint: conn
                    .s3_endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                region: Some(conn.s3_region_or_default()),
                path_style: conn.s3_path_style,
            });
        }
        let secret = secrets.get(&conn.credential_key())?;
        let username = if conn.username.is_empty() {
            url.username.clone().unwrap_or_default()
        } else {
            conn.username.clone()
        };
        return match conn.auth {
            RemoteAuthMethod::Password => {
                if secret.is_none() && url.protocol == RemoteProtocol::Sftp {
                    return Err("缺少凭据：请在侧栏网络位置中编辑该连接并填写密码".into());
                }
                Ok(ResolvedAuth::plain(
                    username,
                    secret,
                    RemoteAuthMethod::Password,
                    None,
                ))
            }
            RemoteAuthMethod::PrivateKey => {
                let Some(path) = conn.key_path.clone().filter(|p| !p.trim().is_empty()) else {
                    return Err("连接配置缺少私钥文件路径".into());
                };
                Ok(ResolvedAuth::plain(
                    username,
                    secret,
                    RemoteAuthMethod::PrivateKey,
                    Some(path),
                ))
            }
        };
    }
    let username = url.username.clone().unwrap_or_default();
    match url.protocol {
        RemoteProtocol::S3 => {
            let _ = username;
            Err("未找到该 S3 连接：请先在侧栏「网络位置」新增连接并保存凭据".into())
        }
        RemoteProtocol::Sftp => Err("未找到该 SFTP 连接：请先在侧栏「网络位置」新增连接并保存凭据".into()),
        RemoteProtocol::Ftp | RemoteProtocol::Ftps => {
            if username.is_empty() || username.eq_ignore_ascii_case("anonymous") {
                Ok(ResolvedAuth::plain(
                    "anonymous".into(),
                    Some("anonymous@".into()),
                    RemoteAuthMethod::Password,
                    None,
                ))
            } else {
                Err("未找到该 FTP 连接：请先在侧栏「网络位置」新增连接并保存凭据".into())
            }
        }
    }
}

fn timeout_or_default(timeout_ms: Option<u64>) -> Duration {
    let ms = timeout_ms.unwrap_or(10_000).clamp(500, 120_000);
    Duration::from_millis(ms)
}

/// 按 URL 打开连接并列出目录（阻塞调用，放在后台线程执行）。
/// 目录列表短时缓存（远端往返昂贵，历史前进/后退或短暂重入时避免重复握手）。
const LIST_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(8);

type ListCacheMap = std::collections::HashMap<String, (std::time::Instant, Vec<RemoteEntry>)>;

static LIST_CACHE: std::sync::OnceLock<std::sync::Mutex<ListCacheMap>> = std::sync::OnceLock::new();

fn list_cache() -> &'static std::sync::Mutex<ListCacheMap> {
    LIST_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 清空远端目录缓存（显式刷新时调用）。
pub fn invalidate_directory_cache() {
    if let Ok(mut cache) = list_cache().lock() {
        cache.clear();
    }
}

/// 带 TTL 缓存的目录列举。
pub fn list_directory_cached(
    url_text: &str,
    connections: &[RemoteConnection],
    secrets: &dyn SecretStore,
    timeout_ms: Option<u64>,
) -> Result<Vec<RemoteEntry>, String> {
    let key = RemoteUrl::parse(url_text)
        .map(|url| url.to_url_string())
        .unwrap_or_else(|_| url_text.to_string());
    if let Ok(cache) = list_cache().lock() {
        if let Some((at, entries)) = cache.get(&key) {
            if at.elapsed() < LIST_CACHE_TTL {
                return Ok(entries.clone());
            }
        }
    }
    let entries = list_directory(url_text, connections, secrets, timeout_ms)?;
    if let Ok(mut cache) = list_cache().lock() {
        cache.insert(key, (std::time::Instant::now(), entries.clone()));
    }
    Ok(entries)
}

pub fn list_directory(
    url_text: &str,
    connections: &[RemoteConnection],
    secrets: &dyn SecretStore,
    timeout_ms: Option<u64>,
) -> Result<Vec<RemoteEntry>, String> {
    let url = RemoteUrl::parse(url_text)?;
    let auth = resolve_auth(&url, connections, secrets)?;
    let timeout = timeout_or_default(timeout_ms);
    match url.protocol {
        RemoteProtocol::Sftp => sftp_backend::list(&url, &auth, timeout),
        RemoteProtocol::Ftp | RemoteProtocol::Ftps => ftp_backend::list(&url, &auth, timeout),
        RemoteProtocol::S3 => s3_backend::list(&url, &auth, timeout),
    }
}

/// 下载远端文件内容（限制大小，供预览缓存）。
pub fn read_file(
    url_text: &str,
    connections: &[RemoteConnection],
    secrets: &dyn SecretStore,
    max_bytes: u64,
    timeout_ms: Option<u64>,
) -> Result<Vec<u8>, String> {
    let url = RemoteUrl::parse(url_text)?;
    let auth = resolve_auth(&url, connections, secrets)?;
    let timeout = timeout_or_default(timeout_ms);
    match url.protocol {
        RemoteProtocol::Sftp => sftp_backend::read(&url, &auth, max_bytes, timeout),
        RemoteProtocol::Ftp | RemoteProtocol::Ftps => {
            ftp_backend::read(&url, &auth, max_bytes, timeout)
        }
        RemoteProtocol::S3 => s3_backend::read(&url, &auth, max_bytes, timeout),
    }
}

/// 下载到本地临时缓存并返回本地文件路径（保留原文件名/扩展名供预览器识别）。
pub fn download_to_cache(
    url_text: &str,
    connections: &[RemoteConnection],
    secrets: &dyn SecretStore,
    max_bytes: u64,
    timeout_ms: Option<u64>,
) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest, Sha256};
    let data = read_file(url_text, connections, secrets, max_bytes, timeout_ms)?;
    let url = RemoteUrl::parse(url_text)?;
    let name = url
        .path
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("remote-file");
    let safe_name: String = name
        .chars()
        .map(|c| if std::path::is_separator(c) || c == '\0' { '_' } else { c })
        .collect();
    let safe_name = if safe_name == "." || safe_name == ".." {
        "remote-file".to_string()
    } else {
        safe_name
    };
    let digest = Sha256::digest(url_text.as_bytes());
    let key: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join("findx-remote-cache").join(key);
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建远端缓存目录：{e}"))?;
    let target = dir.join(safe_name);
    let tmp = dir.join(format!(".part-{}-{}", std::process::id(), digest.iter().take(4).map(|b| format!("{b:02x}")).collect::<String>()));
    std::fs::write(&tmp, &data).map_err(|e| format!("无法写入远端缓存：{e}"))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("无法落盘远端缓存：{e}")
    })?;
    Ok(target)
}

/// 新建/编辑连接后测试连通性：列出根目录。
pub fn test_connection(
    conn: &RemoteConnection,
    secret: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<Vec<RemoteEntry>, String> {
    test_connection_with_token(conn, secret, None, timeout_ms)
}

/// 同 `test_connection`，额外携带 S3 Session Token（临时凭据）。
pub fn test_connection_with_token(
    conn: &RemoteConnection,
    secret: Option<&str>,
    session_token: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<Vec<RemoteEntry>, String> {
    let url = conn.home_url();
    let timeout = timeout_or_default(timeout_ms);
    if conn.protocol == RemoteProtocol::S3 {
        if conn.username.trim().is_empty() {
            return Err("请填写 S3 Access Key ID".into());
        }
        let Some(secret) = secret.filter(|s| !s.is_empty()) else {
            return Err("请填写 S3 Secret Access Key".into());
        };
        let auth = ResolvedAuth {
            username: conn.username.clone(),
            secret: Some(secret.to_string()),
            method: RemoteAuthMethod::Password,
            key_path: None,
            session_token: session_token
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            endpoint: conn
                .s3_endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            region: Some(conn.s3_region_or_default()),
            path_style: conn.s3_path_style,
        };
        return s3_backend::list(&url, &auth, timeout);
    }
    match conn.auth {
        RemoteAuthMethod::Password => {
            let auth = ResolvedAuth::plain(
                if conn.username.is_empty() {
                    "anonymous".into()
                } else {
                    conn.username.clone()
                },
                secret.map(str::to_string),
                RemoteAuthMethod::Password,
                None,
            );
            if conn.protocol == RemoteProtocol::Sftp && auth.secret.is_none() {
                return Err("请填写密码".into());
            }
            match conn.protocol {
                RemoteProtocol::Sftp => sftp_backend::list(&url, &auth, timeout),
                RemoteProtocol::S3 => unreachable!("S3 handled above"),
                _ => ftp_backend::list(&url, &auth, timeout),
            }
        }
        RemoteAuthMethod::PrivateKey => {
            let auth = ResolvedAuth::plain(
                conn.username.clone(),
                secret.map(str::to_string),
                RemoteAuthMethod::PrivateKey,
                conn.key_path.clone(),
            );
            match conn.protocol {
                RemoteProtocol::Sftp => sftp_backend::list(&url, &auth, timeout),
                _ => Err("私钥登录仅支持 SFTP".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_urls_and_normalizes_paths() {
        let u = RemoteUrl::parse("sftp://alice@Example.COM:2222/a/../b%20c/").unwrap();
        assert_eq!(u.protocol, RemoteProtocol::Sftp);
        assert_eq!(u.username.as_deref(), Some("alice"));
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, Some(2222));
        assert_eq!(u.path, "/b c");
        assert_eq!(u.effective_port(), 2222);
        let text = u.to_url_string();
        assert_eq!(text, "sftp://alice@example.com:2222/b%20c");
        let back = RemoteUrl::parse(&text).unwrap();
        assert_eq!(back, u);
        assert!(is_remote_path(&text));
        assert!(!is_remote_path(r"C:\Windows"));
    }

    #[test]
    fn parent_and_breadcrumbs_stay_inside_remote_root() {
        let u = RemoteUrl::parse("ftp://host/a/b/c").unwrap();
        assert_eq!(u.breadcrumbs(), vec![
            ("a".into(), "/a".into()),
            ("b".into(), "/a/b".into()),
            ("c".into(), "/a/b/c".into()),
        ]);
        assert_eq!(u.parent().unwrap().path, "/a/b");
        let root = RemoteUrl::parse("ftp://host/../../x").unwrap();
        assert_eq!(root.path, "/x");
        assert_eq!(root.parent().unwrap().path, "/");
        assert!(root.parent().unwrap().parent().is_none());
        assert_eq!(root.child_path("y"), "/x/y");
    }

    #[test]
    fn parses_ipv6_and_rejects_bad_schemes() {
        let u = RemoteUrl::parse("sftp://[::1]:2200/tmp").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, Some(2200));
        assert_eq!(u.to_url_string(), "sftp://[::1]:2200/tmp");
        assert!(RemoteUrl::parse("file:///c:/x").is_err());
        assert!(RemoteUrl::parse("sftp://").is_err());
        assert!(RemoteUrl::parse("ftp://host:0/").is_err());
        assert!(RemoteUrl::parse("C:\\local").is_err());
    }

    #[test]
    fn resolves_saved_connection_and_credential() {
        let conn = RemoteConnection {
            id: "c1".into(),
            name: "NAS".into(),
            protocol: RemoteProtocol::Sftp,
            host: "nas.local".into(),
            port: None,
            username: "alice".into(),
            root: "/home/alice".into(),
            auth: RemoteAuthMethod::Password,
            key_path: None,
            s3_endpoint: None,
            s3_region: None,
            s3_path_style: false,
        };
        let secrets = MemorySecretStore::default();
        let url = RemoteUrl::parse("sftp://nas.local/home/alice/docs").unwrap();
        assert!(resolve_auth(&url, &[conn.clone()], &secrets).is_err());
        secrets.set(&conn.credential_key(), "s3cret").unwrap();
        let auth = resolve_auth(&url, &[conn.clone()], &secrets).unwrap();
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.secret.as_deref(), Some("s3cret"));
        assert_eq!(conn.home_url().to_url_string(), "sftp://alice@nas.local/home/alice");
        // 匿名 FTP 无需保存连接
        let anon = RemoteUrl::parse("ftp://ftp.example.com/pub").unwrap();
        let auth = resolve_auth(&anon, &[], &secrets).unwrap();
        assert_eq!(auth.username, "anonymous");
        // 未配置的 SFTP 明确报错而不是匿名尝试
        assert!(resolve_auth(&url, &[], &secrets).is_err());
    }

    #[test]
    fn resolves_s3_url_connection_and_session_token() {
        let url = RemoteUrl::parse("s3://My-Bucket/team/docs%20v2").unwrap();
        assert_eq!(url.protocol, RemoteProtocol::S3);
        assert_eq!(url.host, "my-bucket");
        assert_eq!(url.path, "/team/docs v2");
        assert_eq!(url.to_url_string(), "s3://my-bucket/team/docs%20v2");
        assert!(is_remote_path("s3://bucket/prefix"));
        assert_eq!(url.parent().unwrap().path, "/team");

        let conn = RemoteConnection {
            id: "s3-1".into(),
            name: "bucket".into(),
            protocol: RemoteProtocol::S3,
            host: "my-bucket".into(),
            port: None,
            username: "AKIA-TEST".into(),
            root: "/team".into(),
            auth: RemoteAuthMethod::Password,
            key_path: None,
            s3_endpoint: Some("http://127.0.0.1:9000/".into()),
            s3_region: Some("cn-north-1".into()),
            s3_path_style: true,
        };
        assert_eq!(conn.home_url().to_url_string(), "s3://my-bucket/team");
        let secrets = MemorySecretStore::default();
        let err = resolve_auth(&url, &[conn.clone()], &secrets).unwrap_err();
        assert!(err.contains("凭据"), "{err}");
        secrets.set(&conn.credential_key(), "SECRET").unwrap();
        secrets.set(&conn.session_token_key(), "TOKEN").unwrap();
        let auth = resolve_auth(&url, &[conn.clone()], &secrets).unwrap();
        assert_eq!(auth.username, "AKIA-TEST");
        assert_eq!(auth.secret.as_deref(), Some("SECRET"));
        assert_eq!(auth.session_token.as_deref(), Some("TOKEN"));
        assert_eq!(auth.endpoint.as_deref(), Some("http://127.0.0.1:9000/"));
        assert_eq!(auth.region.as_deref(), Some("cn-north-1"));
        assert!(auth.path_style);

        // 同一 S3 连接可打开未显式配置的另一个 bucket；多个不同 bucket 连接时不乱猜。
        let other = RemoteUrl::parse("s3://other-bucket/x").unwrap();
        assert!(resolve_auth(&other, &[conn.clone()], &secrets).is_ok());
        let mut second = conn.clone();
        second.id = "s3-2".into();
        second.host = "another-bucket".into();
        assert!(resolve_auth(&other, &[conn, second], &secrets).is_err());
    }

    #[test]
    fn mem_secret_store_roundtrip_and_delete() {
        let store = MemorySecretStore::default();
        assert_eq!(store.get("k").unwrap(), None);
        store.set("k", "v").unwrap();
        assert_eq!(store.get("k").unwrap().as_deref(), Some("v"));
        store.delete("k").unwrap();
        assert_eq!(store.get("k").unwrap(), None);
    }
}