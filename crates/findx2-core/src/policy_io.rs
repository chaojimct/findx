//! `<index>.policy.json` 读写与旧 `.exclude.json` 迁移。

use findx2_policy::{Base, ExcludeRule, IndexPolicy, RulePattern, RuleSource, Scopes};
use std::path::{Path, PathBuf};

const POLICY_SUFFIX: &str = ".policy.json";
const APPLIED_SUFFIX: &str = ".policy-applied.json";
const LEGACY_SUFFIX: &str = ".exclude.json";

pub fn policy_sidecar_path(index: &Path) -> PathBuf {
    let mut p = index.as_os_str().to_owned();
    p.push(POLICY_SUFFIX);
    PathBuf::from(p)
}

pub fn legacy_sidecar_path(index: &Path) -> PathBuf {
    let mut p = index.as_os_str().to_owned();
    p.push(LEGACY_SUFFIX);
    PathBuf::from(p)
}

pub fn applied_sidecar_path(index: &Path) -> PathBuf {
    let mut p = index.as_os_str().to_owned();
    p.push(APPLIED_SUFFIX);
    PathBuf::from(p)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AppliedPolicy {
    revision: u64,
    crc32: u32,
    /// 应用策略后 `IndexStore::policy_excluded` 的条目数。sidecar 只证明「策略版本
    /// 复核过」，不能证明当前加载的索引快照真的带着 `ATTR_POLICY_EXCLUDED`
    ///（v5→v6 转换/旧快照回退都可能丢位）。USN 增量会正常增减排除条目，所以不要求
    /// 数量精确相等；只在「当时有排除条目、当前却一条都没有」时判定快照丢位并强制重算。
    /// 旧版 sidecar 无此字段视为不可信，首次启动重算一次。
    #[serde(default)]
    excluded_count: Option<u64>,
}

fn policy_crc(policy: &IndexPolicy) -> u32 {
    crc32fast::hash(&serde_json::to_vec(policy).unwrap_or_default())
}

fn read_applied(index: &Path) -> Option<AppliedPolicy> {
    let bytes = std::fs::read(applied_sidecar_path(index)).ok()?;
    serde_json::from_slice::<AppliedPolicy>(&bytes).ok()
}

/// 上次启动/应用时已复核过该策略版本，且索引快照仍带有策略排除位时返回 true；
/// 否则需要重跑全表墓碑/复活扫描。
pub fn applied_matches(index: &Path, policy: &IndexPolicy, excluded_count: u64) -> bool {
    let Some(applied) = read_applied(index) else {
        return false;
    };
    let version_ok = applied.revision == policy.revision && applied.crc32 == policy_crc(policy);
    if !version_ok {
        return false;
    }
    match applied.excluded_count {
        // 旧版 marker 没有记录排除位数，无法证明快照带位：重算一次补齐。
        None => false,
        // 原策略本就零命中，或当前快照仍有排除条目（数量随增量变动属正常）：可信。
        Some(recorded) => recorded == 0 || excluded_count > 0,
    }
}

pub fn mark_applied(index: &Path, policy: &IndexPolicy, excluded_count: u64) {
    let marker = AppliedPolicy {
        revision: policy.revision,
        crc32: policy_crc(policy),
        excluded_count: Some(excluded_count),
    };
    let path = applied_sidecar_path(index);
    let tmp = path.with_extension("policy-applied.json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(&marker) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

pub fn load(index: &Path) -> Option<IndexPolicy> {
    let bytes = std::fs::read(policy_sidecar_path(index)).ok()?;
    serde_json::from_slice(strip_bom(&bytes)).ok()
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

pub fn save(index: &Path, policy: &IndexPolicy) -> std::io::Result<()> {
    let path = policy_sidecar_path(index);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("policy.json.tmp");
    let bytes = serde_json::to_vec_pretty(policy).unwrap_or_default();
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 旧 `.exclude.json` 的 `excluded_dirs` → User 绝对路径规则（三作用域全开）。
/// 返回 `None` 表示没有旧边车或格式不可识别。
pub fn migrate_legacy(index: &Path) -> Option<IndexPolicy> {
    let bytes = std::fs::read(legacy_sidecar_path(index)).ok()?;
    let value: serde_json::Value = serde_json::from_slice(strip_bom(&bytes)).ok()?;
    let dirs = value.get("excluded_dirs")?.as_array()?;
    let mut policy = IndexPolicy::with_defaults();
    for (i, dir) in dirs.iter().enumerate() {
        let Some(dir) = dir.as_str() else {
            continue;
        };
        policy.rules.push(ExcludeRule {
            id: format!("legacy:{i}"),
            pattern: RulePattern::DirPrefix {
                base: Base::Absolute,
                path: dir.to_string(),
            },
            scopes: Scopes::ALL,
            source: RuleSource::User,
            enabled: true,
            note: "从旧 .exclude.json 迁移".into(),
        });
    }
    Some(policy)
}

/// 加载策略：policy 边车优先；没有则迁移旧边车；再没有则默认规则。
/// `extra_dirs` 来自 CLI `--exclude-dir`，作为额外的 User 绝对路径规则合并。
pub fn load_or_migrate(index: &Path, extra_dirs: &[String]) -> IndexPolicy {
    let mut policy = load(index)
        .or_else(|| migrate_legacy(index))
        .unwrap_or_else(IndexPolicy::with_defaults);
    // 空规则边车几乎都是「早期版本写出默认空策略」的产物（实测服务把
    // `{"rules":[]}` 落盘后，node_modules/`.git` 全部进了内容索引规划，
    // 4 百多万文件白扫）。规则为空时补回自动基线，保留用户对 gitignore 等
    // 非规则字段的改动。
    if policy.rules.is_empty() {
        policy = IndexPolicy {
            rules: IndexPolicy::with_defaults().rules,
            ..policy
        };
    }
    for dir in extra_dirs {
        if dir.trim().is_empty() {
            continue;
        }
        if policy.rules.iter().any(|r| {
            r.enabled
                && matches!(
                    &r.pattern,
                    RulePattern::DirPrefix { base: Base::Absolute, path } if path.eq_ignore_ascii_case(dir)
                )
        }) {
            continue;
        }
        policy.add_user_dir(dir.clone(), Scopes::ALL);
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 实测「规划阶段每条路径的策略判定」到底多贵：读真实策略文件（不依赖索引库），
    /// 用真实形状的长路径跑 `is_excluded`，打印 µs/条。
    ///
    /// 用途：规划段是「全量重建 ≤3 min」的串行拦路项（阶段 1 每 10 万条 10–37 s），
    /// 先钉死策略判定本身占多少，再决定是并行化还是给目录前缀加缓存。
    ///
    /// 用法（PowerShell）：
    /// `$env:FINDX_POLICY_JSON='C:\ProgramData\FindX\index.bin.policy.json'`
    /// `cargo test -p findx2-core --lib -- --ignored --nocapture --exact policy_io::tests::bench_is_excluded_real_policy`
    #[test]
    #[ignore]
    fn bench_is_excluded_real_policy() {
        use findx2_policy::{CompiledPolicy, Scope};
        let Ok(path) = std::env::var("FINDX_POLICY_JSON") else {
            eprintln!("[bench] 未设置 FINDX_POLICY_JSON，跳过");
            return;
        };
        let policy = if path.to_ascii_lowercase().ends_with(".json") {
            serde_json::from_str::<IndexPolicy>(&std::fs::read_to_string(&path).unwrap())
                .expect("策略 JSON 解析失败")
        } else {
            load(std::path::Path::new(&path)).expect("策略文件读不出来")
        };
        let roots_v: Vec<String> = ["C:\\", "D:\\", "E:\\"].iter().map(|s| s.to_string()).collect();
        let cp = CompiledPolicy::compile(&policy, &roots_v, None).unwrap();
        let dirs = [
            r"D:\Users\Mact\Documents\WeChat Files\wxid_abc\FileStorage\File\2025-03",
            r"D:\dev\tools\findx2\target\debug\deps",
            r"C:\Users\Mact\AppData\Local\Temp\build-cache",
            r"E:\资料\合同\2025年度\已签署",
            r"D:\FindX\content\seg-0000000048",
        ];
        let n: usize = 100_000;
        let mut paths = Vec::with_capacity(n);
        for i in 0..n {
            let d = dirs[i % dirs.len()];
            paths.push(format!("{d}\\郑州灞波儿奔文化传媒有限公司第{i}版 项目总结报告 final.docx"));
        }
        for p in paths.iter().take(1000) {
            std::hint::black_box(cp.is_excluded(p, Scope::Content));
        }
        let t = std::time::Instant::now();
        let mut hits = 0usize;
        for p in &paths {
            if cp.is_excluded(p, Scope::Content) {
                hits += 1;
            }
        }
        let el = t.elapsed().as_secs_f64();
        println!(
            "[bench] is_excluded {} 条 用时 {:.1}ms → {:.2}µs/条（命中 {}，{} 条规则 / revision {}）",
            n,
            el * 1000.0,
            el * 1e6 / n as f64,
            hits,
            policy.rules.len(),
            policy.revision
        );
    }

    #[test]
    fn policy_file_with_utf8_bom_is_readable() {
        let dir = std::env::temp_dir().join(format!(
            "findx-policy-bom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        let bytes = serde_json::to_vec(&IndexPolicy::with_defaults()).unwrap();
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend(bytes);
        std::fs::write(policy_sidecar_path(&index), with_bom).unwrap();
        assert!(load(&index).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn applied_marker_ties_excluded_count_to_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "findx-policy-applied-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        let policy = IndexPolicy::with_defaults();

        // 旧版 sidecar 没有 excluded_count：不能证明快照带排除位，必须视为未应用。
        std::fs::write(
            applied_sidecar_path(&index),
            format!(
                r#"{{"revision":{},"crc32":{}}}"#,
                policy.revision,
                policy_crc(&policy)
            ),
        )
        .unwrap();
        assert!(!applied_matches(&index, &policy, 0));

        // 新版记录排除条目数：快照丢位变成 0 时必须触发重算；增量引起的数量变化仍可信。
        mark_applied(&index, &policy, 1234);
        assert!(applied_matches(&index, &policy, 1234));
        assert!(applied_matches(&index, &policy, 1200));
        assert!(!applied_matches(&index, &policy, 0));
        mark_applied(&index, &policy, 0);
        assert!(applied_matches(&index, &policy, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn applied_marker_tolerates_live_usn_excluded_count_churn() {
        // 实机数据：策略 revision/crc 未变时，USN 增量会让排除数在一天内持续波动
        // （4,950,229 → 4,950,046 → 4,949,293），不能按精确相等判定快照失效。
        // 这里锁死历史 183 条差异及后续更大波动都不触发无谓的全表复核；
        // 只有「策略确实有排除、快照却完全丢位为 0」才强制重算。
        let dir = std::env::temp_dir().join(format!(
            "findx-policy-applied-churn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        let policy = IndexPolicy::with_defaults();

        mark_applied(&index, &policy, 4_950_229);
        assert!(applied_matches(&index, &policy, 4_950_046));
        assert!(applied_matches(&index, &policy, 4_949_293));
        assert!(applied_matches(&index, &policy, 4_950_381));
        assert!(!applied_matches(&index, &policy, 0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_rule_sidecar_falls_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "findx-policy-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        // 实机现场：服务把默认空策略（rules: []）落盘，node_modules 再也没被排除。
        save(&index, &IndexPolicy::default()).unwrap();
        let p = load_or_migrate(&index, &[]);
        assert!(!p.rules.is_empty(), "空规则边车必须补回自动基线");
        assert!(
            p.rules.iter().any(|r| r.id == "auto:node-modules"),
            "缺 node_modules 排除"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrates_legacy_dirs_to_absolute_rules() {
        let dir = std::env::temp_dir().join(format!(
            "findx-policy-io-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.bin");
        std::fs::write(
            legacy_sidecar_path(&index),
            r#"{"excluded_dirs":["C:\\Windows\\WinSxS"]}"#,
        )
        .unwrap();
        let p = load_or_migrate(&index, &[]);
        assert!(p
            .rules
            .iter()
            .any(|r| matches!(&r.pattern, RulePattern::DirPrefix { base: Base::Absolute, path } if path.contains("WinSxS"))));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
