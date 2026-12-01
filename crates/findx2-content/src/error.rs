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
