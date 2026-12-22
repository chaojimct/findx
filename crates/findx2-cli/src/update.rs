//! X12：增量更新清单检查（`findx2 update-check`）。
//!
//! 清单格式（由 `scripts/package-dist-matrix.ps1` 生成）：
//! `{ "version": "2.8.7", "channel": "stable", "assets": [{"name","sha256","url","size"}] }`

use clap::Args;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Args)]
pub struct UpdateCheckArgs {
    /// 当前版本（如 2.8.6）
    #[arg(long)]
    pub current_version: String,
    /// 更新清单：本地 JSON 文件路径或 http(s) URL
    #[arg(long)]
    pub manifest: String,
    /// 输出 JSON
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateAsset {
    name: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Deserialize)]
struct UpdateManifest {
    version: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    assets: Vec<UpdateAsset>,
}

fn parse_ver(v: &str) -> Option<(u64, u64, u64)> {
    let s = v.trim().trim_start_matches('v');
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut it = core.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// 比较语义化版本：返回 `Some(std::cmp::Ordering)`；解析失败返回 None。
pub fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(parse_ver(a)?.cmp(&parse_ver(b)?))
}

fn load_manifest(src: &str) -> Result<UpdateManifest, String> {
    let text = if src.starts_with("http://") || src.starts_with("https://") {
        ureq::get(src)
            .timeout(std::time::Duration::from_secs(20))
            .call()
            .map_err(|e| format!("拉取更新清单失败: {e}"))?
            .into_string()
            .map_err(|e| format!("读取更新清单失败: {e}"))?
    } else {
        std::fs::read_to_string(PathBuf::from(src)).map_err(|e| format!("读取更新清单失败: {e}"))?
    };
    serde_json::from_str(&text).map_err(|e| format!("更新清单解析失败: {e}"))
}

/// 执行 `update-check`。
pub fn run_update_check(a: UpdateCheckArgs) -> findx2_core::Result<()> {
    let cur = parse_ver(&a.current_version)
        .ok_or_else(|| findx2_core::Error::Platform(format!("当前版本号非法: {}", a.current_version)))?;
    let m = load_manifest(&a.manifest).map_err(findx2_core::Error::Platform)?;
    let latest = parse_ver(&m.version)
        .ok_or_else(|| findx2_core::Error::Platform(format!("清单版本号非法: {}", m.version)))?;
    let available = latest > cur;
    let assets: Vec<serde_json::Value> = m
        .assets
        .iter()
        .map(|x| serde_json::json!({"name": x.name, "sha256": x.sha256, "url": x.url, "size": x.size}))
        .collect();
    let out = serde_json::json!({
        "current_version": a.current_version,
        "latest_version": m.version,
        "channel": m.channel,
        "update_available": available,
        "assets": assets,
    });
    if a.json {
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else if available {
        println!("发现新版本 {}（当前 {}）", out["latest_version"], a.current_version);
        for x in &m.assets {
            println!("  {}  {}", x.name, x.url);
        }
    } else {
        println!("已是最新版本（{}）", a.current_version);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x12_version_compare_and_manifest_update_check() {
        assert_eq!(compare_versions("2.8.7", "2.8.6"), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare_versions("v2.8.6", "2.8.6"), Some(std::cmp::Ordering::Equal));
        assert_eq!(compare_versions("bad", "2.8.6"), None);
        let dir = std::env::temp_dir().join(format!("findx-x12-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mf = dir.join("update.json");
        std::fs::write(
            &mf,
            r#"{"version":"2.9.0","channel":"stable","assets":[{"name":"a.zip","sha256":"abc","url":"https://x/a.zip","size":1}]}"#,
        )
        .unwrap();
        let m = load_manifest(mf.to_str().unwrap()).unwrap();
        assert_eq!(m.version, "2.9.0");
        assert_eq!(m.assets.len(), 1);
        assert!(parse_ver(&m.version).unwrap() > parse_ver("2.8.6").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}