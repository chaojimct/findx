//! X11：语义搜索（本地 / 云向量后端可插拔，默认关闭、显式开启）。
//!
//! - 本地后端：对文本做词/CJK 二元组哈希到固定维度并 L2 归一化，索引落盘为
//!   `<index>.semantic.json`，零外部依赖、零网络。
//! - 云后端：OpenAI 兼容 `/embeddings` 接口（`endpoint` + 环境变量里的 API Key），
//!   调用前必须先展示字数与估算费用，未带 `--confirm-cost` 时只报预算不发送。
//! - `semantic-search` 必须显式传 `--enable-semantic`，否则拒绝执行。
//! - 命中结果带 `"semantic": true` 标记。

use clap::Args;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const DIM: usize = 128;
const SEMANTIC_VERSION: u32 = 1;

#[derive(Args)]
pub struct SemanticIndexArgs {
    /// index.bin 路径
    #[arg(short, long, default_value = "index.bin")]
    pub index: PathBuf,
    /// 向量后端：local（本地哈希）或 cloud（OpenAI 兼容 embeddings 接口）
    #[arg(long, default_value = "local")]
    pub backend: String,
    /// 云后端接口地址（如 https://api.example.com/v1/embeddings）
    #[arg(long)]
    pub endpoint: Option<String>,
    /// 云后端模型名
    #[arg(long, default_value = "text-embedding-3-small")]
    pub model: String,
    /// 存放 API Key 的环境变量名
    #[arg(long, default_value = "FINDX_SEMANTIC_API_KEY")]
    pub api_key_env: String,
    /// 费用估算：每百万字符美元单价
    #[arg(long, default_value_t = 0.02)]
    pub usd_per_mchar: f64,
    /// 已阅读费用估算并确认发送到云端
    #[arg(long, default_value_t = false)]
    pub confirm_cost: bool,
    /// 最多收录文件数
    #[arg(long, default_value_t = 5000)]
    pub max_files: usize,
    /// 单文件读取上限字节
    #[arg(long, default_value_t = 65_536)]
    pub max_bytes: usize,
    /// 只打印费用估算 JSON，不写索引
    #[arg(long, default_value_t = false)]
    pub estimate_only: bool,
}

#[derive(Args)]
pub struct SemanticSearchArgs {
    /// index.bin 路径
    #[arg(short, long, default_value = "index.bin")]
    pub index: PathBuf,
    /// 语义查询
    pub query: String,
    /// 显式开启语义搜索（默认关闭）
    #[arg(long, default_value_t = false)]
    pub enable_semantic: bool,
    /// 后端：local 或 cloud（cloud 查询需 endpoint + API Key）
    #[arg(long, default_value = "local")]
    pub backend: String,
    #[arg(long)]
    pub endpoint: Option<String>,
    #[arg(long, default_value = "text-embedding-3-small")]
    pub model: String,
    #[arg(long, default_value = "FINDX_SEMANTIC_API_KEY")]
    pub api_key_env: String,
    /// 返回条数
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// 最低余弦相似度（0–1）
    #[arg(long, default_value_t = 0.15)]
    pub min_score: f32,
    /// 输出 JSON
    #[arg(long)]
    pub json: bool,
    /// 费用估算：每百万字符美元单价
    #[arg(long, default_value_t = 0.02)]
    pub usd_per_mchar: f64,
    /// 已阅读费用估算并确认发送到云端
    #[arg(long, default_value_t = false)]
    pub confirm_cost: bool,
}

#[derive(Serialize, Deserialize)]
struct SemanticDoc {
    path: String,
    name: String,
    chars: usize,
    vector: Vec<f32>,
}

#[derive(Serialize, Deserialize)]
struct SemanticIndexFile {
    version: u32,
    dim: usize,
    backend: String,
    docs: Vec<SemanticDoc>,
}

fn semantic_path(index: &Path) -> PathBuf {
    let mut s = index.as_os_str().to_owned();
    s.push(".semantic.json");
    PathBuf::from(s)
}

/// 把文本拆成可哈希的特征 token：ASCII 单词（小写）+ CJK 单字与相邻二元组。
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut cjk: Vec<char> = Vec::new();
    let flush_word = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            out.push(std::mem::take(w));
        }
    };
    let flush_cjk = |c: &mut Vec<char>, out: &mut Vec<String>| {
        for ch in c.iter() {
            out.push(ch.to_string());
        }
        for w in c.windows(2) {
            let mut s = String::with_capacity(8);
            s.push(w[0]);
            s.push(w[1]);
            out.push(s);
        }
        c.clear();
    };
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk, &mut out);
            word.push(ch.to_ascii_lowercase());
        } else if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_word(&mut word, &mut out);
            cjk.push(ch);
        } else {
            flush_word(&mut word, &mut out);
            flush_cjk(&mut cjk, &mut out);
        }
    }
    flush_word(&mut word, &mut out);
    flush_cjk(&mut cjk, &mut out);
    out
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// 本地哈希向量：每个 token 投到两个带符号维度，最后 L2 归一化。
pub fn embed_local(text: &str) -> Vec<f32> {
    let mut v = vec![0.0f32; DIM];
    for t in tokens(text) {
        let h = fnv1a(t.as_bytes());
        let i = (h % DIM as u64) as usize;
        let j = ((h >> 32) as usize) % DIM;
        let sign = if (h >> 31) & 1 == 0 { 1.0 } else { -1.0 };
        v[i] += sign;
        v[j] += sign * 0.5;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

trait CloudEmbed {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String>;
}

struct CloudBackend<'a> {
    endpoint: &'a str,
    api_key: &'a str,
    model: &'a str,
}

impl CloudEmbed for CloudBackend<'_> {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let body = serde_json::json!({ "model": self.model, "input": texts });
        let body = serde_json::to_string(&body).map_err(|e| e.to_string())?;
        let resp = ureq::post(self.endpoint)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(30))
            .send_string(&body)
            .map_err(|e| format!("云向量接口请求失败: {e}"))?;
        let text = resp
            .into_string()
            .map_err(|e| format!("读取云向量响应失败: {e}"))?;
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let arr = v
            .get("data")
            .and_then(|d| d.as_array())
            .or_else(|| v.get("embeddings").and_then(|d| d.as_array()))
            .ok_or_else(|| "云向量响应缺少 data".to_string())?;
        let mut out = Vec::new();
        for item in arr {
            let emb = item
                .get("embedding")
                .or(Some(item))
                .and_then(|e| e.as_array())
                .ok_or_else(|| "云向量响应缺少 embedding".to_string())?;
            let vec: Vec<f32> = emb.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect();
            if vec.is_empty() {
                return Err("云向量为空".into());
            }
            out.push(vec);
        }
        if out.len() != texts.len() {
            return Err(format!("云向量条数 {} != 输入 {}", out.len(), texts.len()));
        }
        Ok(out)
    }
}

fn maybe_confirm_cloud(chars: usize, usd_per_mchar: f64, confirm: bool, what: &str) -> Result<(), String> {
    let cost = (chars as f64 / 1_000_000.0) * usd_per_mchar;
    let estimate = serde_json::json!({
        "backend": "cloud", "what": what, "chars": chars,
        "estimated_tokens": (chars as f64 / 1.5).round() as u64,
        "estimated_cost_usd": (cost * 1_000_000.0).round() / 1_000_000.0,
        "confirmed": confirm,
    });
    eprintln!("{}", estimate);
    if !confirm {
        return Err(format!(
            "云向量后端默认不发送：{} 字符，预估费用约 ${cost:.6}；确认后请加 --confirm-cost",
            chars
        ));
    }
    Ok(())
}

/// 读取文本语料（跳过二进制/超大文件）。
fn gather_docs(index: &Path, max_files: usize, max_bytes: usize) -> findx2_core::Result<(Vec<(String, String, String)>, usize)> {
    let store = findx2_core::load_store_auto(index)?;
    let mut docs = Vec::new();
    let mut chars = 0usize;
    for i in 0..store.entries.len() {
        if docs.len() >= max_files {
            break;
        }
        let Ok(path) = store.entry_display_path(i) else { continue };
        let p = Path::new(&path);
        let Ok(md) = std::fs::metadata(p) else { continue };
        if !md.is_file() || md.len() == 0 || md.len() > max_bytes as u64 {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
        const TEXT_EXTS: &[&str] = &["txt", "md", "log", "rs", "toml", "json", "csv", "xml", "html", "htm", "yml", "yaml", "py", "js", "ts", "c", "h", "cpp", "java", "go", "ps1", "bat", "cmd"];
        if !TEXT_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(p) else { continue };
        if bytes.iter().take(4096).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        chars += text.chars().count();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        docs.push((path, name, text));
    }
    Ok((docs, chars))
}

/// 执行 `semantic-index`。
pub fn run_semantic_index(a: SemanticIndexArgs) -> findx2_core::Result<()> {
    let (docs, chars) = gather_docs(&a.index, a.max_files.max(1), a.max_bytes.max(1024))?;
    let cloud = a.backend == "cloud";
    if cloud {
        maybe_confirm_cloud(chars, a.usd_per_mchar, a.confirm_cost, "index").map_err(findx2_core::Error::Platform)?;
    } else if a.backend != "local" {
        return Err(findx2_core::Error::Platform(format!("未知向量后端 {}（仅 local/cloud）", a.backend)));
    }
    let out_path = semantic_path(&a.index);
    if a.estimate_only {
        let est = serde_json::json!({
            "backend": a.backend, "docs": docs.len(), "chars": chars,
            "estimated_cost_usd": (chars as f64 / 1_000_000.0 * a.usd_per_mchar * 1e6).round() / 1e6,
            "output": out_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&est).unwrap_or_default());
        return Ok(());
    }
    let mut out_docs = Vec::new();
    let mut dim = DIM;
    if cloud {
        let endpoint = a.endpoint.as_deref().ok_or_else(|| findx2_core::Error::Platform("cloud 后端需要 --endpoint".into()))?;
        let key = std::env::var(&a.api_key_env)
            .map_err(|_| findx2_core::Error::Platform(format!("未设置 API Key 环境变量 {}", a.api_key_env)))?;
        let backend = CloudBackend { endpoint, api_key: &key, model: &a.model };
        // 分批发送，单批 64 篇
        for chunk in docs.chunks(64) {
            let texts: Vec<String> = chunk.iter().map(|(_, _, t)| t.clone()).collect();
            let vecs = backend.embed(&texts).map_err(findx2_core::Error::Platform)?;
            for ((path, name, text), vec) in chunk.iter().zip(vecs.into_iter()) {
                dim = vec.len();
                out_docs.push(SemanticDoc { path: path.clone(), name: name.clone(), chars: text.chars().count(), vector: vec });
            }
        }
    } else {
        for (path, name, text) in &docs {
            out_docs.push(SemanticDoc {
                path: path.clone(),
                name: name.clone(),
                chars: text.chars().count(),
                vector: embed_local(text),
            });
        }
    }
    let file = SemanticIndexFile { version: SEMANTIC_VERSION, dim, backend: a.backend.clone(), docs: out_docs };
    let json = serde_json::to_string(&file).map_err(|e| findx2_core::Error::Platform(e.to_string()))?;
    std::fs::write(&out_path, json)?;
    let report = serde_json::json!({
        "backend": a.backend, "docs": file.docs.len(), "chars": chars, "dim": dim,
        "index_file": out_path.display().to_string(),
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    Ok(())
}

/// 执行 `semantic-search`（必须显式 `--enable-semantic`）。
pub fn run_semantic_search(a: SemanticSearchArgs) -> findx2_core::Result<()> {
    if !a.enable_semantic {
        return Err(findx2_core::Error::Platform(
            "语义搜索默认关闭：请显式传 --enable-semantic 开启".into(),
        ));
    }
    let path = semantic_path(&a.index);
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        findx2_core::Error::Persist(format!("语义索引 {} 不可读（先跑 semantic-index）: {e}", path.display()))
    })?;
    let idx: SemanticIndexFile = serde_json::from_str(&raw)
        .map_err(|e| findx2_core::Error::Persist(format!("语义索引解析失败: {e}")))?;
    if idx.version != SEMANTIC_VERSION {
        return Err(findx2_core::Error::Persist(format!("语义索引版本不兼容: {}", idx.version)));
    }
    let qvec: Vec<f32> = if a.backend == "cloud" {
        let chars = a.query.chars().count();
        maybe_confirm_cloud(chars, a.usd_per_mchar, a.confirm_cost, "query").map_err(findx2_core::Error::Platform)?;
        let endpoint = a.endpoint.as_deref().ok_or_else(|| findx2_core::Error::Platform("cloud 后端需要 --endpoint".into()))?;
        let key = std::env::var(&a.api_key_env)
            .map_err(|_| findx2_core::Error::Platform(format!("未设置 API Key 环境变量 {}", a.api_key_env)))?;
        let b = CloudBackend { endpoint, api_key: &key, model: &a.model };
        b.embed(&[a.query.clone()]).map_err(findx2_core::Error::Platform)?.remove(0)
    } else if a.backend == "local" {
        embed_local(&a.query)
    } else {
        return Err(findx2_core::Error::Platform(format!("未知向量后端 {}", a.backend)));
    };
    let mut hits: Vec<(f32, &SemanticDoc)> = idx
        .docs
        .iter()
        .filter(|d| d.vector.len() == qvec.len())
        .map(|d| (cosine(&qvec, &d.vector), d))
        .filter(|(s, _)| *s >= a.min_score)
        .collect();
    hits.sort_by(|x, y| y.0.total_cmp(&x.0).then_with(|| x.1.path.cmp(&y.1.path)));
    hits.truncate(a.limit.max(1));
    let rows: Vec<serde_json::Value> = hits
        .iter()
        .map(|(score, d)| {
            serde_json::json!({
                "path": d.path, "name": d.name, "score": (score * 10000.0).round() / 10000.0,
                "semantic": true, "match": "semantic",
            })
        })
        .collect();
    if a.json {
        let out = serde_json::json!({
            "query": a.query, "backend": a.backend, "semantic": true,
            "enabled": true, "semantic_index_backend": idx.backend,
            "count": rows.len(), "hits": rows,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!("语义搜索（{}，{}）：{} 条命中", a.query, a.backend, rows.len());
        for (i, r) in rows.iter().enumerate() {
            println!("{:>3}. [{:.3}] [语义命中] {}", i + 1, r["score"].as_f64().unwrap_or(0.0), r["path"].as_str().unwrap_or(""));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_local_embedding_semantic_neighbors_and_annotation() {
        let a = embed_local("项目计划 roadmap 文档 alpha beta");
        let b = embed_local("roadmap 项目计划 alpha 文档");
        let c = embed_local("completely unrelated zebra quantum");
        assert!(cosine(&a, &b) > 0.7, "相近文本相似度应高: {}", cosine(&a, &b));
        assert!(cosine(&a, &c) < 0.2, "无关文本相似度应低: {}", cosine(&a, &c));
        assert!((a.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn x11_cloud_requires_cost_confirmation() {
        let err = maybe_confirm_cloud(1000, 0.02, false, "index").unwrap_err();
        assert!(err.contains("--confirm-cost"), "{err}");
        assert!(maybe_confirm_cloud(1000, 0.02, true, "index").is_ok());
    }
}