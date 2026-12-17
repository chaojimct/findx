//! SFTP 后端：russh（ring 后端）+ russh-sftp，全异步但对外暴露阻塞接口，
//! 由调用方放进后台线程，超时使用 tokio::time::timeout 包住整个会话。
use super::{RemoteAuthMethod, RemoteEntry, RemoteUrl, ResolvedAuth};
use russh::client::Handler;
use russh_sftp::client::SftpSession;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// 主机密钥校验错误（指纹变更/文件不可读），转成清晰的用户提示而不是通用 russh 错误。
#[derive(Debug)]
struct HostKeyError(String);

impl fmt::Display for HostKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostKeyError {}

impl From<russh::Error> for HostKeyError {
    fn from(value: russh::Error) -> Self {
        HostKeyError(value.to_string())
    }
}

/// 应用私有的 known_hosts 文件（不污染用户 ~/.ssh/known_hosts）。
fn known_hosts_path() -> PathBuf {
    if let Some(base) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA")) {
        return PathBuf::from(base).join("findx2").join("known_hosts");
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".findx2").join("known_hosts");
    }
    std::env::temp_dir().join("findx2-known_hosts")
}

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
}

impl Handler for ClientHandler {
    type Error = HostKeyError;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        use russh::keys::check_known_hosts_path;
        match check_known_hosts_path(&self.host, self.port, server_public_key, &self.known_hosts) {
            Ok(true) => Ok(true),
            Ok(false) => {
                // 首次连接（TOFU）：记录主机指纹，后续指纹变化将被拒绝并提示。
                if let Some(parent) = self.known_hosts.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let host_field = if self.port == 22 {
                    self.host.clone()
                } else {
                    format!("[{}]:{}", self.host, self.port)
                };
                let line = server_public_key
                    .to_openssh()
                    .map(|key| format!("{host_field} {key}\n"))
                    .map_err(|e| HostKeyError(format!("无法编码 SFTP 主机公钥：{e}")))?;
                let write_result = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.known_hosts)
                    .and_then(|mut file| file.write_all(line.as_bytes()));
                if let Err(error) = write_result {
                    return Err(HostKeyError(format!(
                        "无法保存 SFTP 主机指纹到 {}：{error}",
                        self.known_hosts.display()
                    )));
                }
                Ok(true)
            }
            Err(error) => Err(HostKeyError(format!(
                "SFTP 主机指纹校验失败：{} 的主机密钥与已记录指纹不一致（{}）。如确认服务器已更换密钥，请删除 {} 中对应条目后重试。",
                self.host,
                error,
                self.known_hosts.display()
            ))),
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建 SFTP 运行时：{e}"))
}

async fn connect(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
) -> Result<SftpSession, String> {
    let config = Arc::new(russh::client::Config::default());
    let addr = (url.host.as_str(), url.effective_port());
    let mut session = russh::client::connect(
        config,
        addr,
        ClientHandler {
            host: url.host.clone(),
            port: url.effective_port(),
            known_hosts: known_hosts_path(),
        },
    )
    .await
    .map_err(|e| format!("SFTP 连接失败：{e}"))?;
    let success = match auth.method {
        RemoteAuthMethod::Password => session
            .authenticate_password(auth.username.clone(), auth.secret.clone().unwrap_or_default())
            .await
            .map_err(|e| format!("SFTP 认证失败：{e}"))?
            .success(),
        RemoteAuthMethod::PrivateKey => {
            let Some(key_path) = auth.key_path.as_deref() else {
                return Err("SFTP 私钥登录缺少私钥路径".into());
            };
            let key = russh::keys::load_secret_key(key_path, auth.secret.as_deref())
                .map_err(|e| format!("读取私钥失败：{e}"))?;
            let hash = session
                .best_supported_rsa_hash()
                .await
                .map_err(|e| format!("协商签名算法失败：{e}"))?
                .flatten();
            session
                .authenticate_publickey(
                    auth.username.clone(),
                    russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
                .map_err(|e| format!("SFTP 私钥认证失败：{e}"))?
                .success()
        }
    };
    if !success {
        return Err("SFTP 认证失败：用户名、密码或私钥不正确".into());
    }
    let channel = session
        .channel_open_session()
        .await
        .map_err(|e| format!("SFTP 打开会话通道失败：{e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("SFTP 启动子系统失败：{e}"))?;
    SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("SFTP 初始化失败：{e}"))
}

async fn list_async(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
) -> Result<Vec<RemoteEntry>, String> {
    let sftp = connect(url, auth).await?;
    let dir = sftp
        .read_dir(url.path.clone())
        .await
        .map_err(|e| format!("SFTP 读取目录失败：{e}"))?;
    let mut out = Vec::new();
    for entry in dir {
        let name = entry.file_name();
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        let meta = entry.metadata();
        let file_type = meta.file_type();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let is_directory = file_type.is_dir();
        out.push(RemoteEntry {
            path: if url.path == "/" {
                format!("/{name}")
            } else {
                format!("{}/{name}", url.path.trim_end_matches('/'))
            },
            name,
            is_directory,
            is_symlink: file_type.is_symlink(),
            size: if is_directory { 0 } else { meta.len() },
            mtime,
        });
    }
    out.sort_by(|a, b| {
        (!a.is_directory, a.name.to_lowercase()).cmp(&(!b.is_directory, b.name.to_lowercase()))
    });
    let _ = sftp.close().await;
    Ok(out)
}

async fn read_async(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let sftp = connect(url, auth).await?;
    let meta = sftp
        .metadata(url.path.clone())
        .await
        .map_err(|e| format!("SFTP 读取文件信息失败：{e}"))?;
    if meta.is_dir() {
        return Err("目标是目录，无法作为文件读取".into());
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "远端文件过大（{} 字节，预览上限 {} 字节）",
            meta.len(),
            max_bytes
        ));
    }
    let file = sftp
        .open(url.path.clone())
        .await
        .map_err(|e| format!("SFTP 打开文件失败：{e}"))?;
    let mut limited = file.take(max_bytes.saturating_add(1));
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .await
        .map_err(|e| format!("SFTP 读取文件失败：{e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("远端文件超过预览上限（{} 字节）", max_bytes));
    }
    let _ = sftp.close().await;
    Ok(buf)
}

fn block_on<F, T>(timeout: Duration, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let rt = runtime()?;
    rt.block_on(async {
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| format!("SFTP 操作超时（{} ms）", timeout.as_millis()))?
    })
}

pub fn list(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    timeout: Duration,
) -> Result<Vec<RemoteEntry>, String> {
    block_on(timeout, list_async(url, auth))
}

pub fn read(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    block_on(timeout, read_async(url, auth, max_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_on_reports_timeout_without_hanging() {
        let start = std::time::Instant::now();
        let result: Result<(), String> = block_on(Duration::from_millis(120), async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        });
        assert!(result.unwrap_err().contains("超时"));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[ignore = "手动联网冒烟：test.rebex.net 公共只读账号"]
    fn manual_public_sftp_smoke() {
        let conn = super::super::RemoteConnection {
            id: "rebex".into(),
            name: "rebex".into(),
            protocol: super::super::RemoteProtocol::Sftp,
            host: "test.rebex.net".into(),
            port: None,
            username: "demo".into(),
            root: "/".into(),
            auth: RemoteAuthMethod::Password,
            key_path: None,
            s3_endpoint: None,
            s3_region: None,
            s3_path_style: false,
        };
        let secrets = super::super::MemorySecretStore::default();
        super::super::SecretStore::set(&secrets, &conn.credential_key(), "password").unwrap();
        let entries = super::super::list_directory(
            "sftp://demo@test.rebex.net/",
            &[conn],
            &secrets,
            Some(15_000),
        )
        .expect("real SFTP list");
        assert!(!entries.is_empty());
    }
}