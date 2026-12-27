use thiserror::Error as ThisError;

/// Coarse reason for a content-extraction failure. Kept separate from the
/// human-readable message so status/retry policy can count categories without
/// matching arbitrary text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractReason {
    Encrypted,
    RightsManaged,
    NeedsOcr,
    TooLarge,
    Damaged,
    UnsupportedFormat,
    Panic,
    Other,
}

impl Error {
    pub fn reason(&self) -> Option<ExtractReason> {
        let Error::Extract(_, msg) = self else {
            return None;
        };
        let m = msg.to_ascii_lowercase();
        Some(
            if m.contains("密码") || m.contains("加密") || m.contains("password") {
                ExtractReason::Encrypted
            } else if m.contains("rights") || m.contains("irm") {
                ExtractReason::RightsManaged
            } else if m.contains("ocr") || m.contains("无文本") || m.contains("扫描") {
                ExtractReason::NeedsOcr
            } else if m.contains("超限") || m.contains("过大") || m.contains("预算") {
                ExtractReason::TooLarge
            } else if m.contains("损坏") || m.contains("corrupt") || m.contains("damaged") {
                ExtractReason::Damaged
            } else if m.contains("不支持") || m.contains("unsupported") {
                ExtractReason::UnsupportedFormat
            } else if m.contains("panic") {
                ExtractReason::Panic
            } else {
                ExtractReason::Other
            },
        )
    }
}

#[derive(Debug, ThisError)]
pub enum Error {
    #[error("文本抽取失败 {0}: {1}")]
    Extract(String, String),
    #[error("内容索引失败: {0}")]
    Index(String),
    #[error("IO 失败 {0}: {1}")]
    Io(String, #[source] std::io::Error),
    /// 构建被取消（progress 回调返回 false）。调用方应清理临时目录。
    #[error("内容索引构建已取消")]
    Cancelled,
}

impl Error {
    /// 云占位文件（OneDrive / WPS 云「按需文件」）在云文件提供程序未运行、断网、超时等
    /// 状态下打开/读取会返回 `ERROR_CLOUD_FILE_*` 系列系统错误（本机实测 OneDrive 未运行时
    /// 为 362 `ERROR_CLOUD_FILE_PROVIDER_NOT_RUNNING`）。这是「现在读不到」而非文件损坏，
    /// 调用方应计为跳过，不要算作抽取失败。
    ///
    /// 码值来自 Windows SDK `winerror.h`（ERROR_CLOUD_FILE_* 各条）。
    pub fn is_cloud_unavailable(&self) -> bool {
        let Error::Io(_, e) = self else {
            return false;
        };
        matches!(
            e.raw_os_error(),
            Some(358 | 362..=366 | 374..=383 | 386..=398 | 404 | 426 | 434 | 475)
        )
    }

    /// 索引残留条目指向已删除/移动的路径（USN 游标滞后或旧库遗留）。
    /// 这是「文件已不在」而不是抽取器故障：构建统计应计入跳过/缺失，不能冒充抽取失败。
    pub fn is_path_missing(&self) -> bool {
        match self {
            Error::Io(_, e) => {
                e.kind() == std::io::ErrorKind::NotFound || matches!(e.raw_os_error(), Some(2 | 3))
            }
            Error::Extract(_, msg) => {
                let m = msg.to_ascii_lowercase();
                m.contains("系统找不到指定的文件")
                    || m.contains("系统找不到指定的路径")
                    || m.contains("文件不存在")
                    || m.contains("no such file")
                    || m.contains("os error 2")
                    || m.contains("os error 3")
            }
            _ => false,
        }
    }
}

impl From<tantivy::TantivyError> for Error {
    fn from(e: tantivy::TantivyError) -> Self {
        Error::Index(e.to_string())
    }
}

impl From<Error> for findx2_core::Error {
    fn from(e: Error) -> Self {
        findx2_core::Error::Persist(format!("内容索引: {e}"))
    }
}

impl From<tantivy::query::QueryParserError> for Error {
    fn from(e: tantivy::query::QueryParserError) -> Self {
        Error::Index(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 云占位读取失败（ERROR_CLOUD_FILE_*，实测 362）归为「云不可用」；
    /// 普通 IO 错误与抽取错误不算。
    #[test]
    fn cloud_unavailable_only_matches_cloud_file_errors() {
        let cloud = Error::Io("p".into(), std::io::Error::from_raw_os_error(362));
        assert!(cloud.is_cloud_unavailable());
        let unavail = Error::Io("p".into(), std::io::Error::from_raw_os_error(388));
        assert!(unavail.is_cloud_unavailable());
        let denied = Error::Io("p".into(), std::io::Error::from_raw_os_error(5));
        assert!(!denied.is_cloud_unavailable());
        let extract = Error::Extract("p".into(), "x".into());
        assert!(!extract.is_cloud_unavailable());
    }

    #[test]
    fn path_missing_only_matches_missing_file_errors() {
        let io_missing = Error::Io("p".into(), std::io::Error::from_raw_os_error(2));
        assert!(io_missing.is_path_missing());
        let soft = Error::Extract("p".into(), "文本抽取失败: No such file or directory (os error 2)".into());
        assert!(soft.is_path_missing());
        let denied = Error::Io("p".into(), std::io::Error::from_raw_os_error(5));
        assert!(!denied.is_path_missing());
        let damaged = Error::Extract("p".into(), "PDF 损坏".into());
        assert!(!damaged.is_path_missing());
    }
}
