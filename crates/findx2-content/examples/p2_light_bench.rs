//! P2 轻量引擎合成基准：纯入库（不含磁盘抽取），用于测片段构建吞吐/内存/查询延迟。
//! 用法：cargo run --release -p findx2-content --example p2_light_bench -- [docs] [dir]
//! 默认 100000 篇、每篇约 800–1200 中文字符 + 随机 ASCII 片段。

use findx2_content::index::DocMeta;
use findx2_content::light_store::LightContentIndex;
use std::path::PathBuf;
use std::time::Instant;

fn make_text(i: u64, rng: &mut u64) -> String {
    const WORDS: &[&str] = &[
        "青松数赋教育平台", "季度报告", "山东哈尔滨理工大学", "会议纪要", "合同评审",
        "项目进度", "客户回访", "财务对账", "采购申请", "产品需求文档", "技术方案设计",
        "市场推广计划", "课程安排", "学员反馈", "供应商评估", "质量检查报告",
        "年度预算", "工作总结", "培训材料", "系统运维日志", "数据统计分析", "安全合规审计",
    ];
    let mut s = String::with_capacity(1100);
    s.push_str(&format!("文档编号 doc{i:07} 唯一标识 uid{i:07}。"));
    let mut x = i.wrapping_add(0x9e3779b97f4a7c15);
    for n in 0..18 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *rng = x;
        let w = WORDS[(x as usize) % WORDS.len()];
        s.push_str(w);
        if n % 4 == 3 {
            s.push_str(&format!("，指标 {} 值 {}。", x % 997, (x >> 8) % 100_000));
        } else {
            s.push('，');
        }
    }
    s.push_str(&format!("综述：本文件由系统生成用于全文索引基准测试，编号 {i}。"));
    if i % 7 == 0 {
        s.push_str(" alpha beta gamma delta epsilon zeta theta lambda");
    }
    s
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let total: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let dir = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("findx2-p2-bench-{}", std::process::id())));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    let idx = LightContentIndex::open_or_create(&dir)?;
    let mut rng = 0x1234_5678u64;
    let t_all = Instant::now();
    let mut commit_time = std::time::Duration::ZERO;
    let mut last_commit = Instant::now();
    let mut bytes = 0u64;
    for i in 0..total {
        let text = make_text(i, &mut rng);
        bytes += text.len() as u64;
        let meta = DocMeta {
            frn: i + 1,
            volume_id: "C:".into(),
            path: format!("C:/bench/doc_{i:07}.txt"),
            mtime: 1,
            size: text.len() as u64,
            meta: Default::default(),
            tags: if i % 13 == 0 { vec!["合同".into()] } else { Vec::new() },
            fingerprint: None,
        };
        idx.index_doc(&meta, &text)?;
        if (i + 1) % 50_000 == 0 {
            let t = Instant::now();
            idx.commit()?;
            commit_time += t.elapsed();
            eprintln!(
                "[commit] docs={} elapsed={:.1}s last_commit={:.1}ms",
                i + 1,
                t_all.elapsed().as_secs_f64(),
                last_commit.elapsed().as_secs_f64() * 1000.0
            );
            last_commit = Instant::now();
        }
    }
    let t = Instant::now();
    idx.commit()?;
    commit_time += t.elapsed();
    let build_secs = t_all.elapsed().as_secs_f64();
    let stats = idx.stats();
    println!(
        "BUILD docs={} text={:.1}MB secs={:.2} docs/s={:.0} commit_secs={:.2} segments={} prints={} compressed_text={:.1}MB disk={:.1}MB gen={}",
        stats.docs,
        bytes as f64 / 1048576.0,
        build_secs,
        total as f64 / build_secs,
        commit_time.as_secs_f64(),
        stats.segments,
        stats.prints,
        stats.compressed_text_bytes as f64 / 1048576.0,
        stats.disk_bytes as f64 / 1048576.0,
        stats.generation
    );
    for (label, q) in [
        ("cjk-phrase", "青松数赋教育平台"),
        ("cjk-long", "季度报告 财务对账"),
        ("cjk-short", "青松"),
        ("ascii", "gamma"),
        ("unique", "uid0004321"),
        ("tag", "tag:合同 季度报告"),
    ] {
        let mut best = f64::MAX;
        let mut n = 0;
        for _ in 0..5 {
            let t = Instant::now();
            n = idx.search_ids(q, 1000)?.len();
            best = best.min(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!("QUERY {label} q={q:?} hits={n} best={best:.2}ms");
    }
    let t = Instant::now();
    let loaded = LightContentIndex::open_reader(&dir)?;
    println!(
        "OPEN_READER docs={} segs={} took={:.1}ms",
        loaded.num_docs(),
        loaded.segment_count(),
        t.elapsed().as_secs_f64() * 1000.0
    );
    DropGuard::cleanup(&dir, &args);
    Ok(())
}

struct DropGuard;
impl DropGuard {
    fn cleanup(dir: &PathBuf, args: &[String]) {
        // 传了显式目录就保留，方便外部测量/复查；否则删除临时目录。
        if args.len() < 3 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}