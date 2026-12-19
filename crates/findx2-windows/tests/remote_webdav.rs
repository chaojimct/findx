//! W8 WebDAV 本地 fixture：PROPFIND 递归、GET、增量刷新、远程索引可搜。
#![cfg(windows)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use findx2_core::{load_store_auto, QueryParser, SearchEngine, SearchOptions};
use findx2_windows::remote::{build_remote_index, RemoteSyncOptions, WebDavSource};

#[derive(Clone)]
struct Node {
    is_dir: bool,
    size: u64,
    sig: String,
    content: Vec<u8>,
}

fn fixture_server(
    tree: Arc<Mutex<HashMap<String, Node>>>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let tree = tree.clone();
            let requests = requests.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 2 {
                    return;
                }
                let method = parts[0].to_string();
                let raw_target = parts[1].to_string();
                let target = raw_target.split('?').next().unwrap_or("");
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                requests.lock().unwrap().push((method.clone(), target.to_string()));
                let resp = if method == "PROPFIND" {
                    let xml = propfind_xml(target, &tree.lock().unwrap());
                    format!(
                        "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    )
                } else if method == "GET" {
                    let rel = target.trim_matches('/').strip_prefix("dav/").unwrap_or("").to_string();
                    match tree.lock().unwrap().get(&rel) {
                        Some(n) if !n.is_dir => {
                            let mut r = Vec::new();
                            r.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: ");
                            r.extend_from_slice(n.size.to_string().as_bytes());
                            r.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
                            r.extend_from_slice(&n.content);
                            String::from_utf8_lossy(&r).into_owned()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                    }
                } else {
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn propfind_xml(target: &str, tree: &HashMap<String, Node>) -> String {
    let target = target.trim_end_matches('/');
    let rel = target.strip_prefix("/dav").unwrap_or("").trim_start_matches('/');
    let base = target.to_string();
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"DAV:\">",
    );
    // 自身
    xml.push_str(&format!(
        "<d:response><d:href>{}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>",
        base
    ));
    let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
    let mut kids: Vec<(&String, &Node)> = tree
        .iter()
        .filter(|(p, _)| {
            p.as_str().starts_with(&prefix)
                && !p[prefix.len()..].contains('/')
                && p.as_str() != rel
        })
        .collect();
    kids.sort_by(|a, b| a.0.cmp(b.0));
    for (p, n) in kids {
        let name = p.rsplit('/').next().unwrap_or(p);
        let href = format!("{}/{}", base, name);
        if n.is_dir {
            xml.push_str(&format!(
                "<d:response><d:href>{}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>\"{}\"</d:getetag></d:prop></d:propstat></d:response>",
                href, n.sig
            ));
        } else {
            xml.push_str(&format!(
                "<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>{}</d:getcontentlength><d:getlastmodified>Sat, 19 Dec 2026 07:00:00 GMT</d:getlastmodified></d:prop></d:propstat></d:response>",
                href, n.size
            ));
        }
    }
    xml.push_str("</d:multistatus>");
    xml
}

#[test]
fn webdav_sync_get_incremental_and_searchable_index() {
    let mut t = HashMap::new();
    t.insert("docs".into(), Node { is_dir: true, size: 0, sig: "d1".into(), content: vec![] });
    t.insert("docs/readme.txt".into(), Node { is_dir: false, size: 5, sig: "m1".into(), content: b"hello".to_vec() });
    t.insert("static".into(), Node { is_dir: true, size: 0, sig: "s1".into(), content: vec![] });
    t.insert("static/logo.txt".into(), Node { is_dir: false, size: 4, sig: "m2".into(), content: b"logo".to_vec() });
    let tree = Arc::new(Mutex::new(t));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (base, _srv) = fixture_server(tree.clone(), requests.clone());
    let root = format!("{base}/dav");

    // GET（预览/打开远程文件）
    let dav = WebDavSource::new(&root, Duration::from_secs(5), Duration::ZERO).unwrap();
    assert_eq!(dav.get("docs/readme.txt").unwrap(), b"hello");

    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("remote-index.bin");
    let opts = RemoteSyncOptions { timeout: Duration::from_secs(5), max_parallel: 1, ..Default::default() };
    let (_s1, st1) = build_remote_index(&root, &index, &opts).unwrap();
    assert_eq!(st1.entries, 4, "{st1:?}");
    let store = load_store_auto(&index).unwrap();
    let engine = SearchEngine::new(store);
    let pq = QueryParser::parse("readme").unwrap();
    let (hits, _) = engine.search(&pq, &SearchOptions::default()).unwrap();
    assert_eq!(hits.len(), 1);
    let path = engine.index_store().entry_display_path(hits[0].entry_idx as usize).unwrap();
    assert!(path.starts_with(&format!("{root}/docs")), "{path}");
    assert!(path.ends_with("readme.txt"), "{path}");

    // 修改 docs 目录：etag d1 → d2 且新增文件；static 子树未变应复用（不再 PROPFIND static）。
    requests.lock().unwrap().clear();
    {
        let mut g = tree.lock().unwrap();
        g.get_mut("docs").unwrap().sig = "d2".into();
        g.insert("docs/new.txt".into(), Node { is_dir: false, size: 3, sig: "m3".into(), content: b"new".to_vec() });
    }
    let (_s2, st2) = build_remote_index(&root, &index, &opts).unwrap();
    assert_eq!(st2.entries, 5);
    assert!(st2.reused_dirs >= 1, "static subtree should be reused: {st2:?}");
    let reqs = requests.lock().unwrap().clone();
    assert!(reqs.iter().any(|(m, p)| m == "PROPFIND" && p == "/dav/docs"));
    assert!(!reqs.iter().any(|(_, p)| p == "/dav/static"), "unchanged static must not be relisted: {reqs:?}");
    let store2 = load_store_auto(&index).unwrap();
    let engine2 = SearchEngine::new(store2);
    let hits2 = engine2.search(&QueryParser::parse("new").unwrap(), &SearchOptions::default()).unwrap().0;
    assert!(hits2.iter().any(|h| engine2
        .index_store()
        .entry_display_path(h.entry_idx as usize)
        .unwrap()
        .ends_with("docs/new.txt")));
}