//! S3 / S3 兼容对象存储只读后端（aws-sdk-s3）。
//!
//! 位置 `s3://bucket/prefix`；列目录使用 ListObjectsV2 的 prefix + delimiter
//! 模拟文件夹并跟随 ContinuationToken 分页，读取文件先 HeadObject 校验大小上限
//! 再 GetObject。连接元数据（endpoint/region/路径风格）来自 `ResolvedAuth`，
//! 凭据由调用方从系统凭据库解析。所有 SDK 调用包在独立 tokio runtime 与硬超时内。
use super::{RemoteEntry, RemoteUrl, ResolvedAuth};
use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::Client;
use std::time::Duration;

const MAX_LIST_PAGES: usize = 200;

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("无法创建 S3 运行时：{e}"))
}

fn block_on<F, T>(timeout: Duration, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let rt = runtime()?;
    rt.block_on(async {
        match tokio::time::timeout(timeout, fut).await {
            Ok(result) => result,
            Err(_) => Err(format!("S3 请求超时（{} 秒）", format_secs(timeout))),
        }
    })
}

fn format_secs(duration: Duration) -> String {
    let secs = duration.as_secs_f32();
    if (secs - secs.round()).abs() < 0.05 {
        format!("{}", secs.round() as u64)
    } else {
        format!("{secs:.1}")
    }
}

fn build_client(auth: &ResolvedAuth, timeout: Duration) -> Result<Client, String> {
    if auth.username.trim().is_empty() {
        return Err("S3 连接缺少 Access Key ID".into());
    }
    let Some(secret) = auth.secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err("S3 连接缺少 Secret Access Key".into());
    };
    let credentials = Credentials::new(
        auth.username.clone(),
        secret.to_string(),
        auth.session_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        None,
        "findx2",
    );
    let region = auth
        .region
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .unwrap_or("us-east-1")
        .to_string();
    let timeout_config = aws_sdk_s3::config::timeout::TimeoutConfig::builder()
        .connect_timeout(timeout)
        .operation_attempt_timeout(timeout)
        .operation_timeout(timeout)
        .build();
    let mut builder = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(region))
        .credentials_provider(credentials)
        .force_path_style(auth.path_style)
        .timeout_config(timeout_config);
    if let Some(endpoint) = auth
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        builder = builder.endpoint_url(endpoint.trim_end_matches('/').to_string());
    }
    Ok(Client::from_conf(builder.build()))
}

fn validate_bucket<'a>(url: &'a RemoteUrl) -> Result<&'a str, String> {
    let bucket = url.host.trim();
    if bucket.is_empty() || bucket.contains('/') {
        return Err("S3 地址缺少 bucket（形如 s3://bucket/prefix）".into());
    }
    Ok(bucket)
}

/// `/docs` -> `docs/`；根 `/` -> 空前缀。
fn directory_prefix(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}/")
    }
}

fn friendly_s3_error(action: &str, code: Option<&str>, raw: &str) -> String {
    let code_text = code.unwrap_or("");
    let lower = code_text.to_ascii_lowercase();
    if lower.contains("accessdenied") || raw.contains("AccessDenied") {
        return format!(
            "S3 {action}失败：拒绝访问（AccessDenied），请检查 Access Key 权限、bucket 策略或前缀"
        );
    }
    if lower.contains("invalidaccesskeyid") || raw.contains("InvalidAccessKeyId") {
        return "S3 Access Key ID 无效，请检查连接配置".into();
    }
    if lower.contains("signaturedoesnotmatch") || raw.contains("SignatureDoesNotMatch") {
        return "S3 签名不匹配：请检查 Secret Access Key 与 Region 是否正确".into();
    }
    if lower.contains("nosuchbucket") || raw.contains("NoSuchBucket") {
        return format!("S3 {action}失败：bucket 不存在（NoSuchBucket）");
    }
    if lower.contains("nosuchkey") || raw.contains("NoSuchKey") {
        return "S3 对象不存在（NoSuchKey）".into();
    }
    if lower.contains("requesttimeskewed") || raw.contains("RequestTimeTooSkewed") {
        return "本机时间与 S3 服务端偏差过大，请校准系统时间后重试".into();
    }
    if lower.contains("permanentredirect")
        || lower.contains("authorizationheadermalformed")
        || raw.contains("PermanentRedirect")
        || raw.contains("AuthorizationHeaderMalformed")
    {
        return "S3 Region 或 endpoint 配置不正确：请检查区域/服务端点是否与 bucket 匹配".into();
    }
    let detail: String = raw.chars().take(400).collect();
    let raw_lower = raw.to_ascii_lowercase();
    if raw_lower.contains("timed out") || raw_lower.contains("timeout") {
        return format!("S3 {action}超时：请求超过时限，请检查网络/Endpoint 后重试");
    }
    if raw_lower.contains("connection refused")
        || raw_lower.contains("dispatch failure")
        || raw_lower.contains("dns error")
        || raw_lower.contains("connection closed")
    {
        return format!("S3 无法连接 endpoint：{}", detail.trim());
    }
    if code_text.is_empty() {
        format!("S3 {action}失败：{}", detail.trim())
    } else {
        format!("S3 {action}失败（{code_text}）：{}", detail.trim())
    }
}

fn format_sdk_error<E, R>(action: &str, err: SdkError<E, R>) -> String
where
    E: std::fmt::Display + ProvideErrorMetadata,
    R: std::fmt::Debug,
{
    let code = err.as_service_error().and_then(|e| e.code());
    let raw = err.to_string();
    friendly_s3_error(action, code, &raw)
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 列出 `s3://bucket/prefix` 对应目录：CommonPrefixes 作为子目录，Contents 作为文件。
pub fn list(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    timeout: Duration,
) -> Result<Vec<RemoteEntry>, String> {
    let bucket = validate_bucket(url)?.to_string();
    let client = build_client(auth, timeout)?;
    let prefix = directory_prefix(&url.path);
    let base_url = url.clone();
    block_on(timeout, async move {
        let mut entries: Vec<RemoteEntry> = Vec::new();
        let mut token: Option<String> = None;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > MAX_LIST_PAGES {
                return Err(format!(
                    "S3 目录项过多（已读取超过 {} 页），请缩小前缀或进入子目录",
                    MAX_LIST_PAGES
                ));
            }
            let mut request = client
                .list_objects_v2()
                .bucket(&bucket)
                .prefix(&prefix)
                .delimiter("/");
            if let Some(token) = token.as_deref() {
                request = request.continuation_token(token);
            }
            let response = request
                .send()
                .await
                .map_err(|e| format_sdk_error("列目录", e))?;
            for common in response.common_prefixes() {
                let Some(raw) = common.prefix() else {
                    continue;
                };
                let Some(name) = raw.strip_prefix(&prefix) else {
                    continue;
                };
                let name = name.trim_end_matches('/');
                if name.is_empty() || name.contains('/') {
                    continue;
                }
                entries.push(RemoteEntry {
                    path: base_url.child_path(name),
                    name: name.to_string(),
                    is_directory: true,
                    is_symlink: false,
                    size: 0,
                    mtime: 0,
                });
            }
            for object in response.contents() {
                let Some(key) = object.key() else {
                    continue;
                };
                if key == prefix || key.ends_with('/') {
                    continue;
                }
                let Some(name) = key.strip_prefix(&prefix) else {
                    continue;
                };
                if name.is_empty() || name.contains('/') {
                    continue;
                }
                entries.push(RemoteEntry {
                    path: base_url.child_path(name),
                    name: name.to_string(),
                    is_directory: false,
                    is_symlink: false,
                    size: object.size().unwrap_or(0).max(0) as u64,
                    mtime: object.last_modified().map(|d| d.secs()).unwrap_or(0),
                });
            }
            let truncated = response.is_truncated().unwrap_or(false);
            token = response.next_continuation_token().map(str::to_string);
            if !truncated || token.is_none() {
                break;
            }
        }
        entries.sort_by(|a, b| {
            b.is_directory
                .cmp(&a.is_directory)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name))
        });
        entries.dedup_by(|a, b| a.name == b.name && a.is_directory == b.is_directory);
        Ok(entries)
    })
}

/// 读取 S3 对象（用于预览缓存 / 交给系统打开）：先 HeadObject 验证不超上限。
pub fn read(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let bucket = validate_bucket(url)?.to_string();
    let key = url.path.trim_start_matches('/').to_string();
    if key.is_empty() {
        return Err("S3 文件路径为空".into());
    }
    let client = build_client(auth, timeout)?;
    block_on(timeout, async move {
        let head = client
            .head_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .map_err(|e| format_sdk_error("读取文件信息", e))?;
        if let Some(size) = head.content_length() {
            let size = size.max(0) as u64;
            if size > max_bytes {
                return Err(format!(
                    "S3 文件大小 {} 超过上限 {}，已跳过预览/下载",
                    human_size(size),
                    human_size(max_bytes)
                ));
            }
        }
        let response = client
            .get_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .map_err(|e| format_sdk_error("下载文件", e))?;
        if let Some(size) = response.content_length() {
            let size = size.max(0) as u64;
            if size > max_bytes {
                return Err(format!(
                    "S3 文件大小 {} 超过上限 {}，已跳过下载",
                    human_size(size),
                    human_size(max_bytes)
                ));
            }
        }
        let body = response
            .body
            .collect()
            .await
            .map_err(|e| format!("读取 S3 响应体失败：{e}"))?;
        let bytes = body.into_bytes();
        if bytes.len() as u64 > max_bytes {
            return Err(format!(
                "S3 文件超过上限 {}，已中止读取",
                human_size(max_bytes)
            ));
        }
        Ok(bytes.to_vec())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct MockState {
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn spawn_mock(
        handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (SocketAddr, MockState) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock s3");
        let addr = listener.local_addr().unwrap();
        let state = MockState::default();
        let state_for_thread = state.clone();
        let handler: Arc<dyn Fn(&str) -> Vec<u8> + Send + Sync> = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let state = state_for_thread.clone();
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let request = String::from_utf8_lossy(&buf).to_string();
                    let first = request.lines().next().unwrap_or("").to_string();
                    state.requests.lock().unwrap().push(request);
                    let response = handler(&first);
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                });
            }
        });
        (addr, state)
    }

    fn auth_for(addr: SocketAddr) -> ResolvedAuth {
        ResolvedAuth {
            username: "test-access".into(),
            secret: Some("test-secret".into()),
            method: super::super::RemoteAuthMethod::Password,
            key_path: None,
            session_token: None,
            endpoint: Some(format!("http://{addr}")),
            region: Some("us-east-1".into()),
            path_style: true,
        }
    }

    fn http_response(
        status: &str,
        content_type: &str,
        body: &[u8],
        extra_headers: &str,
    ) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn head_response(len: usize) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nETag: \"e\"\r\nLast-Modified: Fri, 02 Jan 2026 03:04:05 GMT\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn list_parses_common_prefixes_contents_and_pagination() {
        let (addr, state) = spawn_mock(|first| {
            if first.contains("continuation-token=page2") {
                let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>my-bucket</Name><Prefix>docs/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys><Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
<Contents><Key>docs/zeta.txt</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>"e1"</ETag><Size>42</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
                return http_response("200 OK", "application/xml", xml.as_bytes(), "");
            }
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>my-bucket</Name><Prefix>docs/</Prefix><KeyCount>3</KeyCount><MaxKeys>1000</MaxKeys><Delimiter>/</Delimiter><IsTruncated>true</IsTruncated>
<NextContinuationToken>page2</NextContinuationToken>
<CommonPrefixes><Prefix>docs/sub/</Prefix></CommonPrefixes>
<Contents><Key>docs/alpha.txt</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>"e2"</ETag><Size>11</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
            http_response("200 OK", "application/xml", xml.as_bytes(), "")
        });
        let url = RemoteUrl::parse("s3://my-bucket/docs").unwrap();
        let entries = list(&url, &auth_for(addr), Duration::from_secs(5)).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "sub");
        assert!(entries[0].is_directory);
        assert_eq!(entries[0].path, "/docs/sub");
        assert_eq!(entries[1].name, "alpha.txt");
        assert_eq!(entries[1].size, 11);
        assert_eq!(entries[1].mtime, 1767323045);
        assert_eq!(entries[2].name, "zeta.txt");
        assert_eq!(entries[2].size, 42);
        let requests = state.requests.lock().unwrap().clone();
        assert!(requests.len() >= 2);
        assert!(requests.iter().any(|r| r.contains("AWS4-HMAC-SHA256")));
        assert!(requests[0].contains("delimiter=%2F"));
        assert!(requests[0].contains("prefix=docs%2F"));
        assert!(requests
            .iter()
            .any(|r| r.contains("continuation-token=page2")));
    }

    #[test]
    fn list_skips_directory_placeholder_objects() {
        let (addr, _) = spawn_mock(|_| {
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>my-bucket</Name><Prefix></Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys><Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
<Contents><Key>folder/</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>"e"</ETag><Size>0</Size><StorageClass>STANDARD</StorageClass></Contents>
<Contents><Key>readme.md</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>"e"</ETag><Size>5</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
            http_response("200 OK", "application/xml", xml.as_bytes(), "")
        });
        let url = RemoteUrl::parse("s3://my-bucket/").unwrap();
        let entries = list(&url, &auth_for(addr), Duration::from_secs(5)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "readme.md");
        assert!(!entries[0].is_directory);
    }

    #[test]
    fn read_checks_size_then_downloads_body() {
        let (addr, _) = spawn_mock(|first| {
            if first.starts_with("HEAD ") {
                return head_response(11);
            }
            http_response("200 OK", "application/octet-stream", b"hello world", "")
        });
        let url = RemoteUrl::parse("s3://my-bucket/docs/hello.txt").unwrap();
        let bytes = read(&url, &auth_for(addr), 1024, Duration::from_secs(5)).unwrap();
        assert_eq!(bytes, b"hello world");
    }

    #[test]
    fn read_rejects_files_over_max_bytes() {
        let (addr, state) = spawn_mock(|first| {
            if first.starts_with("HEAD ") {
                return head_response(2048);
            }
            panic!("GetObject must not be called when HeadObject exceeds max size");
        });
        let url = RemoteUrl::parse("s3://my-bucket/big.bin").unwrap();
        let err = read(&url, &auth_for(addr), 1024, Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("超过上限"), "{err}");
        assert!(!state
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("GET ")));
    }

    #[test]
    fn access_denied_is_mapped_to_clear_message() {
        let (addr, _) = spawn_mock(|_| {
            let xml = r#"<?xml version="1.0" encoding="UTF-8"?><Error><Code>AccessDenied</Code><Message>Access Denied</Message><RequestId>req1</RequestId></Error>"#;
            http_response("403 Forbidden", "application/xml", xml.as_bytes(), "")
        });
        let url = RemoteUrl::parse("s3://my-bucket/").unwrap();
        let err = list(&url, &auth_for(addr), Duration::from_secs(5)).unwrap_err();
        assert!(
            err.contains("拒绝访问") || err.contains("AccessDenied"),
            "{err}"
        );
    }

    #[test]
    fn public_pipeline_lists_reads_caches_and_tests_connection() {
        let (addr, state) = spawn_mock(|first| {
            if first.starts_with("HEAD ") {
                return head_response(11);
            }
            if first.starts_with("GET ") && first.contains("list-type=2") {
                let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>my-bucket</Name><Prefix>docs/</Prefix><KeyCount>1</KeyCount><MaxKeys>1000</MaxKeys><Delimiter>/</Delimiter><IsTruncated>false</IsTruncated>
<Contents><Key>docs/hello.txt</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>"e"</ETag><Size>11</Size><StorageClass>STANDARD</StorageClass></Contents>
</ListBucketResult>"#;
                return http_response("200 OK", "application/xml", xml.as_bytes(), "");
            }
            http_response("200 OK", "application/octet-stream", b"hello world", "")
        });
        let conn = super::super::RemoteConnection {
            id: "s3-pipeline".into(),
            name: "my-bucket".into(),
            protocol: super::super::RemoteProtocol::S3,
            host: "my-bucket".into(),
            port: None,
            username: "test-access".into(),
            root: "/docs".into(),
            auth: super::super::RemoteAuthMethod::Password,
            key_path: None,
            s3_endpoint: Some(format!("http://{addr}")),
            s3_region: Some("us-east-1".into()),
            s3_path_style: true,
        };
        let secrets = super::super::MemorySecretStore::default();
        super::super::SecretStore::set(&secrets, &conn.credential_key(), "test-secret").unwrap();
        super::super::SecretStore::set(&secrets, &conn.session_token_key(), "temp-token").unwrap();
        super::super::invalidate_directory_cache();

        let listed = super::super::list_directory_cached(
            "s3://my-bucket/docs",
            std::slice::from_ref(&conn),
            &secrets,
            Some(5000),
        )
        .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "hello.txt");
        assert_eq!(listed[0].size, 11);
        // TTL 缓存命中时不再发请求。
        let before = state.requests.lock().unwrap().len();
        let cached = super::super::list_directory_cached(
            "s3://my-bucket/docs",
            std::slice::from_ref(&conn),
            &secrets,
            Some(5000),
        )
        .unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(state.requests.lock().unwrap().len(), before);

        let bytes = super::super::read_file(
            "s3://my-bucket/docs/hello.txt",
            std::slice::from_ref(&conn),
            &secrets,
            1024,
            Some(5000),
        )
        .unwrap();
        assert_eq!(bytes, b"hello world");

        let cached_path = super::super::download_to_cache(
            "s3://my-bucket/docs/hello.txt",
            std::slice::from_ref(&conn),
            &secrets,
            1024,
            Some(5000),
        )
        .unwrap();
        assert_eq!(std::fs::read(&cached_path).unwrap(), b"hello world");
        if let Some(parent) = cached_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }

        let test_entries = super::super::test_connection_with_token(
            &conn,
            Some("test-secret"),
            Some("temp-token"),
            Some(5000),
        )
        .unwrap();
        assert_eq!(test_entries.len(), 1);
        let requests = state.requests.lock().unwrap().clone();
        assert!(requests.iter().all(|r| r.contains("AWS4-HMAC-SHA256")));
        assert!(requests.iter().all(|r| r.contains("x-amz-security-token")));
    }

    #[test]
    fn request_timeout_is_reported_without_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(1200));
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let url = RemoteUrl::parse("s3://my-bucket/").unwrap();
        let start = std::time::Instant::now();
        let err = list(&url, &auth_for(addr), Duration::from_millis(250)).unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout took too long"
        );
        assert!(
            err.contains("超时") || err.to_lowercase().contains("timeout"),
            "{err}"
        );
    }
}
