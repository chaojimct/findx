//! FTP / FTPS（显式 TLS）只读后端：suppaftp 被动模式；列目录优先 MLSD，失败回退 LIST。
use super::{RemoteEntry, RemoteUrl, ResolvedAuth};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use suppaftp::list::File as FtpFile;
use suppaftp::{FtpStream, RustlsConnector, RustlsFtpStream};

fn resolve_addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析 FTP 主机 {host}：{e}"))?
        .next()
        .ok_or_else(|| format!("FTP 主机 {host} 没有可用地址"))
}

fn login_user(auth: &ResolvedAuth) -> (String, String) {
    let user = if auth.username.trim().is_empty() {
        "anonymous".to_string()
    } else {
        auth.username.clone()
    };
    let pass = auth
        .secret
        .clone()
        .unwrap_or_else(|| "anonymous@".to_string());
    (user, pass)
}

fn entry_from_line(line: &str, parent: &str) -> Option<RemoteEntry> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return None;
    }
    if trimmed.starts_with(' ') || trimmed.starts_with("total ") {
        return None;
    }
    // MLSD 的 cdir/pdir 是当前目录与父目录元数据，不是子项。
    if trimmed.contains("type=cdir;") || trimmed.contains("type=pdir;") {
        return None;
    }
    let file = if trimmed.contains(';') && trimmed.contains("type=") {
        FtpFile::from_mlsx_line(trimmed).ok()?
    } else if trimmed.starts_with(['-', 'd', 'l']) && trimmed.split_whitespace().count() >= 9 {
        FtpFile::from_posix_line(trimmed).ok()?
    } else if trimmed.as_bytes().first().is_some_and(|b| b.is_ascii_digit())
        && trimmed.contains('-')
        && trimmed.contains(':')
    {
        FtpFile::from_dos_line(trimmed).ok()?
    } else {
        return None;
    };
    let name = file.name().trim();
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return None;
    }
    let is_directory = file.is_directory();
    let is_symlink = file.is_symlink();
    let mtime = file
        .modified()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(RemoteEntry {
        name: name.to_string(),
        path: if parent == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.trim_end_matches('/'))
        },
        is_directory,
        is_symlink,
        size: if is_directory { 0 } else { file.size() as u64 },
        mtime,
    })
}

pub fn parse_listing(lines: &[String], parent: &str) -> Vec<RemoteEntry> {
    let mut out: Vec<RemoteEntry> = lines
        .iter()
        .filter_map(|line| entry_from_line(line, parent))
        .collect();
    out.sort_by(|a, b| {
        (!a.is_directory, a.name.to_lowercase()).cmp(&(!b.is_directory, b.name.to_lowercase()))
    });
    out
}

fn tls_config() -> Arc<suppaftp::rustls::ClientConfig> {
    let root_store = suppaftp::rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    );
    Arc::new(
        suppaftp::rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth(),
    )
}

pub fn list(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    timeout: Duration,
) -> Result<Vec<RemoteEntry>, String> {
    let addr = resolve_addr(&url.host, url.effective_port())?;
    let (user, pass) = login_user(auth);
    match url.protocol {
        super::RemoteProtocol::Ftp => {
            let mut ftp = FtpStream::connect_timeout(addr, timeout)
                .map_err(|e| format!("FTP 连接失败：{e}"))?;
            let _ = ftp.get_ref().set_read_timeout(Some(timeout));
            let _ = ftp.get_ref().set_write_timeout(Some(timeout));
            let mut ftp = ftp.passive_stream_builder(move |addr| {
                let stream = std::net::TcpStream::connect_timeout(&addr, timeout)
                    .map_err(suppaftp::FtpError::ConnectionError)?;
                let _ = stream.set_read_timeout(Some(timeout));
                Ok(stream)
            });
            ftp.login(&user, &pass)
                .map_err(|e| format!("FTP 登录失败：{e}"))?;
            let lines = ftp
                .mlsd(Some(&url.path))
                .or_else(|_| ftp.list(Some(&url.path)))
                .map_err(|e| format!("FTP 读取目录失败：{e}"))?;
            let _ = ftp.quit();
            Ok(parse_listing(&lines, &url.path))
        }
        super::RemoteProtocol::Ftps => {
            let stream = RustlsFtpStream::connect_timeout(addr, timeout)
                .map_err(|e| format!("FTPS 连接失败：{e}"))?;
            let _ = stream.get_ref().set_read_timeout(Some(timeout));
            let _ = stream.get_ref().set_write_timeout(Some(timeout));
            let mut ftp = stream
                .into_secure(RustlsConnector::from(tls_config()), &url.host)
                .map_err(|e| format!("FTPS 握手失败：{e}"))?;
            let mut ftp = ftp.passive_stream_builder(move |addr| {
                let stream = std::net::TcpStream::connect_timeout(&addr, timeout)
                    .map_err(suppaftp::FtpError::ConnectionError)?;
                let _ = stream.set_read_timeout(Some(timeout));
                Ok(stream)
            });
            ftp.login(&user, &pass)
                .map_err(|e| format!("FTPS 登录失败：{e}"))?;
            let lines = ftp
                .mlsd(Some(&url.path))
                .or_else(|_| ftp.list(Some(&url.path)))
                .map_err(|e| format!("FTPS 读取目录失败：{e}"))?;
            let _ = ftp.quit();
            Ok(parse_listing(&lines, &url.path))
        }
        super::RemoteProtocol::Sftp => Err("FTP 后端不能处理 SFTP 地址".into()),
        super::RemoteProtocol::S3 => Err("FTP 后端不能处理 S3 地址".into()),
    }
}

pub fn read(
    url: &RemoteUrl,
    auth: &ResolvedAuth,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let addr = resolve_addr(&url.host, url.effective_port())?;
    let (user, pass) = login_user(auth);
    match url.protocol {
        super::RemoteProtocol::Ftp => {
            let mut ftp = FtpStream::connect_timeout(addr, timeout)
                .map_err(|e| format!("FTP 连接失败：{e}"))?;
            let _ = ftp.get_ref().set_read_timeout(Some(timeout));
            let _ = ftp.get_ref().set_write_timeout(Some(timeout));
            let mut ftp = ftp.passive_stream_builder(move |addr| {
                let stream = std::net::TcpStream::connect_timeout(&addr, timeout)
                    .map_err(suppaftp::FtpError::ConnectionError)?;
                let _ = stream.set_read_timeout(Some(timeout));
                Ok(stream)
            });
            ftp.login(&user, &pass)
                .map_err(|e| format!("FTP 登录失败：{e}"))?;
            let cursor = ftp
                .retr_as_buffer(&url.path)
                .map_err(|e| format!("FTP 下载失败：{e}"))?;
            let _ = ftp.quit();
            let buf = cursor.into_inner();
            check_size(buf.len() as u64, max_bytes)?;
            Ok(buf)
        }
        super::RemoteProtocol::Ftps => {
            let stream = RustlsFtpStream::connect_timeout(addr, timeout)
                .map_err(|e| format!("FTPS 连接失败：{e}"))?;
            let _ = stream.get_ref().set_read_timeout(Some(timeout));
            let _ = stream.get_ref().set_write_timeout(Some(timeout));
            let mut ftp = stream
                .into_secure(RustlsConnector::from(tls_config()), &url.host)
                .map_err(|e| format!("FTPS 握手失败：{e}"))?;
            let mut ftp = ftp.passive_stream_builder(move |addr| {
                let stream = std::net::TcpStream::connect_timeout(&addr, timeout)
                    .map_err(suppaftp::FtpError::ConnectionError)?;
                let _ = stream.set_read_timeout(Some(timeout));
                Ok(stream)
            });
            ftp.login(&user, &pass)
                .map_err(|e| format!("FTPS 登录失败：{e}"))?;
            let cursor = ftp
                .retr_as_buffer(&url.path)
                .map_err(|e| format!("FTPS 下载失败：{e}"))?;
            let _ = ftp.quit();
            let buf = cursor.into_inner();
            check_size(buf.len() as u64, max_bytes)?;
            Ok(buf)
        }
        super::RemoteProtocol::Sftp => Err("FTP 后端不能处理 SFTP 地址".into()),
        super::RemoteProtocol::S3 => Err("FTP 后端不能处理 S3 地址".into()),
    }
}

fn check_size(len: u64, max_bytes: u64) -> Result<(), String> {
    if len > max_bytes {
        Err(format!("远端文件过大（{len} 字节，预览上限 {max_bytes} 字节）"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mlsd_and_posix_lines_into_remote_entries() {
        let lines = vec![
            "type=cdir;modify=20260101000000; .".to_string(),
            "type=file;size=12;modify=20261217083000; report.txt".to_string(),
            "type=dir;modify=20261217090000; docs".to_string(),
            "type=OS.unix=slink:/target;modify=20261217090100; latest".to_string(),
            "-rw-r--r-- 1 owner group 42 Dec 17 09:10 notes.md".to_string(),
        ];
        let entries = parse_listing(&lines, "/pub");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"docs"));
        assert!(names.contains(&"report.txt"));
        assert!(names.contains(&"notes.md"));
        assert!(!names.contains(&"."));
        let docs = entries.iter().find(|e| e.name == "docs").unwrap();
        assert!(docs.is_directory);
        assert_eq!(docs.path, "/pub/docs");
        assert!(docs.mtime > 1_700_000_000);
        let report = entries.iter().find(|e| e.name == "report.txt").unwrap();
        assert!(!report.is_directory);
        assert_eq!(report.size, 12);
    }

    #[test]
    fn ignores_total_and_garbage_lines() {
        let lines = vec!["total 3".to_string(), "garbage".to_string(), String::new()];
        assert!(parse_listing(&lines, "/").is_empty());
    }

    /// 极简被动模式 FTP 回环服务端：实现测试所需的登录/MLSD/RETR/QUIT。
    fn spawn_loopback_ftp() -> u16 {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{TcpListener, TcpStream};

        fn handle(mut stream: TcpStream) {
            let clone = stream.try_clone().unwrap();
            let mut reader = BufReader::new(clone);
            let mut pasv: Option<TcpListener> = None;
            let _ = writeln!(stream, "220 loopback ftp ready");
            let _ = stream.flush();
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let (cmd, arg) = trimmed
                    .split_once(' ')
                    .map(|(c, a)| (c.to_ascii_uppercase(), a.trim().to_string()))
                    .unwrap_or((trimmed.to_ascii_uppercase(), String::new()));
                let reply = match cmd.as_str() {
                    "USER" => "331 Password required".to_string(),
                    "PASS" => "230 Logged in".to_string(),
                    "TYPE" | "OPTS" | "NOOP" | "SYST" | "FEAT" => "200 Ok".to_string(),
                    "PWD" => "257 \"/\" is current directory".to_string(),
                    "CWD" => "250 Directory changed".to_string(),
                    "PASV" => match TcpListener::bind("127.0.0.1:0") {
                        Ok(listener) => {
                            let port = listener.local_addr().unwrap().port();
                            pasv = Some(listener);
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})",
                                port >> 8,
                                port & 0xFF
                            )
                        }
                        Err(_) => "425 Cannot open data connection".to_string(),
                    },
                    "MLSD" | "LIST" => {
                        let _ = writeln!(stream, "150 Here comes the directory listing");
                        let _ = stream.flush();
                        let Some(listener) = pasv.take() else {
                            let _ = writeln!(stream, "425 Use PASV first");
                            let _ = stream.flush();
                            continue;
                        };
                        if let Ok((mut data, _)) = listener.accept() {
                            if arg == "/" || arg.is_empty() {
                                let _ = write!(
                                    data,
                                    "type=cdir;modify=20260101000000; .\r\n\
                                     type=dir;modify=20260101000000; docs\r\n\
                                     type=file;size=5;modify=20260101000000; readme.txt\r\n"
                                );
                            } else {
                                let _ = write!(
                                    data,
                                    "type=file;size=12;modify=20260101000000; note.txt\r\n"
                                );
                            }
                            let _ = data.flush();
                        }
                        "226 Transfer complete".to_string()
                    }
                    "RETR" => {
                        let _ = writeln!(stream, "150 Opening binary connection");
                        let _ = stream.flush();
                        let Some(listener) = pasv.take() else {
                            let _ = writeln!(stream, "425 Use PASV first");
                            let _ = stream.flush();
                            continue;
                        };
                        if let Ok((mut data, _)) = listener.accept() {
                            let body: &[u8] = if arg.contains("readme") {
                                b"hello"
                            } else if arg.contains("note") {
                                b"hello, world"
                            } else {
                                b""
                            };
                            let _ = data.write_all(body);
                            let _ = data.flush();
                        }
                        "226 Transfer complete".to_string()
                    }
                    "QUIT" => {
                        let _ = writeln!(stream, "221 Bye");
                        let _ = stream.flush();
                        break;
                    }
                    _ => "502 Command not implemented".to_string(),
                };
                let _ = writeln!(stream, "{reply}");
                let _ = stream.flush();
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if let Ok(stream) = stream {
                    std::thread::spawn(move || handle(stream));
                }
            }
        });
        port
    }

    #[test]
    fn loopback_ftp_list_navigate_and_read() {
        let port = spawn_loopback_ftp();
        let root = format!("ftp://alice:secret@127.0.0.1:{port}/");
        let conn = super::super::RemoteConnection {
            id: "loopback".into(),
            name: "loopback".into(),
            protocol: super::super::RemoteProtocol::Ftp,
            host: "127.0.0.1".into(),
            port: Some(port),
            username: "alice".into(),
            root: "/".into(),
            auth: super::super::RemoteAuthMethod::Password,
            key_path: None,
            s3_endpoint: None,
            s3_region: None,
            s3_path_style: false,
        };
        let secrets = super::super::MemorySecretStore::default();
        super::super::SecretStore::set(&secrets, &conn.credential_key(), "secret").unwrap();
        // 清缓存避免与其它测试互相影响。
        super::super::invalidate_directory_cache();
        let entries = super::super::list_directory(&root, &[conn.clone()], &secrets, Some(4000)).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "readme.txt"]);
        let docs = entries.iter().find(|e| e.name == "docs").unwrap();
        assert!(docs.is_directory);
        assert_eq!(docs.path, "/docs");
        let docs_url = format!("ftp://alice:secret@127.0.0.1:{port}/docs");
        let sub_entries =
            super::super::list_directory(&docs_url, &[conn.clone()], &secrets, Some(4000)).unwrap();
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(sub_entries[0].name, "note.txt");
        assert_eq!(sub_entries[0].path, "/docs/note.txt");
        // TTL 缓存：同一 URL 第二次读取直接命中缓存。
        assert!(super::super::list_directory_cached(&docs_url, &[conn.clone()], &secrets, Some(4000)).is_ok());
        let bytes = super::super::read_file(
            &format!("ftp://alice:secret@127.0.0.1:{port}/docs/note.txt"),
            &[conn.clone()],
            &secrets,
            1024,
            Some(4000),
        )
        .unwrap();
        assert_eq!(bytes, b"hello, world");
        let too_large = super::super::read_file(
            &format!("ftp://alice:secret@127.0.0.1:{port}/readme.txt"),
            &[conn],
            &secrets,
            3,
            Some(4000),
        );
        assert!(too_large.unwrap_err().contains("过大"));
    }
}