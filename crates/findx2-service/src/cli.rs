//! 命令行参数（前台进程与 SCM 拉起的服务进程共用）。

use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(name = "findx2-service", version)]
pub struct Cli {
    /// Windows 服务模式（须由 SCM 启动；手动调试请删此参数用前台）
    #[arg(long, global = true)]
    pub service: bool,

    /// index.bin 路径
    #[arg(short, long, default_value = "index.bin", global = true)]
    pub index: PathBuf,

    /// USN 卷（须与建索引一致）
    #[arg(short, long, default_value = "C:", global = true)]
    pub volume: String,

    /// 命名管道名（实际为 \\\\.\\pipe\\<名称>）
    #[arg(short, long, default_value = "findx2", global = true)]
    pub pipe: String,

    /// WAL 心跳间隔（秒）：内存变更日志 fsync 落盘的频率，决定 crash
    /// 最多丢失多少秒的增量（重放幂等，backfill 兜底）。fold（整段拷贝）
    /// 节奏另见 --fold-*，不受此值影响。
    #[arg(long, default_value_t = 5, global = true)]
    pub save_interval_secs: u64,

    /// Fold 触发：WAL 攒到多少 MB 才做一次全量整段拷贝（默认 256）。
    /// 日常只有心跳 KB 写盘；fold 是唯一的 GB 级 IO。
    #[arg(long, default_value_t = 256, global = true)]
    pub fold_size_mb: u64,

    /// Fold 触发：最多隔多少分钟 fold 一次（默认 120；0 = 不按时间触发）。
    #[arg(long, default_value_t = 120, global = true)]
    pub fold_interval_min: u64,

    /// Fold 触发：内存日志攒到多少条目就 fold（默认 1000000，防 RAM 无限涨）。
    #[arg(long, default_value_t = 1_000_000, global = true)]
    pub fold_dirty_entries: usize,

    /// 若 index.bin 不存在时自动全量建库：首遍读全量元数据（较慢；时间与大小一上来即准）
    #[arg(long, default_value_t = false, global = true)]
    pub full_stat: bool,

    /// 自动全量建库时并行扫描的最大卷线程数（仅多卷生效）
    #[arg(long, default_value_t = 4, global = true)]
    pub max_scan_threads: usize,

    /// 关闭 Everything SDK v2 兼容窗口（默认开启；老 Everything 客户端将无法连本服务）。
    #[arg(long, default_value_t = false, global = true)]
    pub no_everything_ipc: bool,

    /// 仅在当前用户会话创建 Everything 兼容窗口，查询走命名管道。
    /// 由 Session 0 系统服务拉起；勿与 `--service` 同时手动使用。
    #[arg(long, default_value_t = false, global = true)]
    pub everything_host: bool,

    /// 关闭后台元数据回填线程（默认开启；关闭后 fast 首遍未命中的 size/mtime 将一直为 0）。
    /// 适合超弱机：CPU/磁盘 IO 占用最低，但搜索时大小/时间筛选与排序不准。
    #[arg(long, default_value_t = false, global = true)]
    pub no_backfill: bool,
    /// Strict fixture mode: no journal, volume probes, watch or automatic volume rebuild.
    #[arg(long, global = true)]
    pub no_watch: bool,
    /// Additional logical-tree memory budget; default one quarter of currently available physical RAM.
    #[arg(long, global = true)]
    pub usage_memory_mib: Option<usize>,

    /// 离线迁移内容索引的文本存储格式（v1 整篇 zstd → v2 64KB 分块 + 块级布隆）后退出。
    /// 必须先停服、并以管理员身份运行：只重写各段的文本区，倒排与 manifest 都不动。
    #[arg(long, global = true)]
    pub migrate_content_text: Option<PathBuf>,

    /// 占用树空闲多少分钟后释放（0 = 不释放；默认 10）。
    #[arg(long, default_value_t = 10, global = true)]
    pub usage_idle_minutes: u64,
    /// Foreground lifecycle stop signal file (fixture harness only).
    #[arg(long, global = true)]
    pub shutdown_file: Option<PathBuf>,
    /// Explicit new fixture directory only; synthetic identities, never USN/MFT.
    #[arg(long, global = true)]
    pub fixture_root: Option<PathBuf>,
    #[arg(long, global = true)]
    pub fixture_events: Option<PathBuf>,

    /// 追加的排除目录（可多次传入）；优先级 = sidecar ∪ 命令行。
    /// 对历史已入库的命中条目，service 启动时会一次性打"已删除"墓碑。
    #[arg(long = "exclude-dir", value_name = "PATH", global = true)]
    pub exclude_dir: Vec<String>,

    #[command(subcommand)]
    pub cmd: Option<ServiceCmd>,
}

#[derive(Debug, Clone, clap::Subcommand)]
pub enum ServiceCmd {
    /// 注册 Windows 服务（需管理员）
    Install,
    /// 卸载 Windows 服务（需管理员）
    Uninstall,
}

#[cfg(test)]
mod version_probe_tests {
    use super::*;
    #[test]
    fn version_probe_exits_during_argument_parsing_without_loading_or_watching() {
        let error=Cli::try_parse_from(["findx2-service", "--version"]).unwrap_err();
        assert_eq!(error.kind(),clap::error::ErrorKind::DisplayVersion);
        assert!(crate::parse_failure_is_probe(error.kind()));
        let version=env!("CARGO_PKG_VERSION");
        let rendered=error.to_string();
        let line=rendered.lines().next().unwrap().trim();
        assert_eq!(line, format!("findx2-service {version}"));
        let bad=Cli::try_parse_from(["findx2-service", "--not-a-real-flag"]).unwrap_err();
        assert!(!crate::parse_failure_is_probe(bad.kind()));
    }
}
