//! 通过命名管道连接 findx2-service。

use findx2_core::{Error, Result};
use findx2_ipc::{IpcRequest, IpcResponse};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;

/// CLI 端整体超时——回填高峰期 service 偶尔几秒不响应，但绝不应让 fx 死等。
/// 超时后用户 ctrl+c 也能立刻退出，且能看到明确的错误。
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn normalize_pipe_path(pipe: &str) -> String {
    if pipe.starts_with(r"\\") {
        pipe.to_string()
    } else {
        format!(r"\\.\pipe\{pipe}")
    }
}

pub(crate) fn remote_search_blocking(
    pipe: &str,
    query: &str,
    pinyin: bool,
    limit: usize,
) -> Result<Vec<findx2_ipc::SearchHitDto>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Platform(e.to_string()))?;
    rt.block_on(async {
        tokio::time::timeout(REMOTE_TIMEOUT, remote_search(pipe, query, pinyin, limit))
            .await
            .map_err(|_| {
                Error::Platform(format!(
                    "远程搜索超时（>{}s），service 可能正在合并回填或卡死",
                    REMOTE_TIMEOUT.as_secs()
                ))
            })?
    })
}

async fn remote_search(
    pipe: &str,
    query: &str,
    pinyin: bool,
    limit: usize,
) -> Result<Vec<findx2_ipc::SearchHitDto>> {
    let path = normalize_pipe_path(pipe);
    let mut client = ClientOptions::new()
        .open(path)
        .map_err(|e| Error::Platform(format!("连接管道失败: {e}")))?;

    let req = IpcRequest::Search {
        query: query.to_string(),
        pinyin,
        limit,
        offset: 0,
        pinyin_initials: true,
        pinyin_full: true,
        request_id: 0,
        session_id: 0,
    };
    let mut body = serde_json::to_string(&req).map_err(|e| Error::Json(e))?;
    body.push('\n');
    client
        .write_all(body.as_bytes())
        .await
        .map_err(|e| Error::Platform(e.to_string()))?;
    client
        .flush()
        .await
        .map_err(|e| Error::Platform(e.to_string()))?;

    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .map_err(|e| Error::Platform(e.to_string()))?;

    let resp: IpcResponse = serde_json::from_str(line.trim()).map_err(|e| Error::Json(e))?;
    match resp {
        IpcResponse::SearchResult { hits, .. } => Ok(hits),
        IpcResponse::Error { message } => Err(Error::Platform(message)),
        _ => Err(Error::Platform("管道响应类型异常".into())),
    }
}
/// 把一份策略投递给运行中的 service（`IpcRequest::PolicySet`），让它重跑全表复核。
///
/// 服务端会 revision+1、应用策略、落盘边车并 `mark_applied`。不需要重启服务，
/// 也不需要提权（复核对索引的写入由 LocalSystem 的 service 自己完成）。
pub(crate) fn remote_policy_set_blocking(
    pipe: &str,
    policy: findx2_core::policy::IndexPolicy,
) -> Result<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Platform(e.to_string()))?;
    rt.block_on(async {
        tokio::time::timeout(REMOTE_TIMEOUT, remote_policy_set(pipe, policy))
            .await
            .map_err(|_| {
                Error::Platform(format!(
                    "策略下发超时（>{}s）；全表复核可能仍在进行，稍后用 status 确认",
                    REMOTE_TIMEOUT.as_secs()
                ))
            })?
    })
}

async fn remote_policy_set(
    pipe: &str,
    policy: findx2_core::policy::IndexPolicy,
) -> Result<String> {
    let path = normalize_pipe_path(pipe);
    let mut client = ClientOptions::new()
        .open(path)
        .map_err(|e| Error::Platform(format!("连接管道失败: {e}")))?;
    let mut body = serde_json::to_string(&IpcRequest::PolicySet { policy })
        .map_err(|e| Error::Json(e))?;
    body.push('\n');
    client
        .write_all(body.as_bytes())
        .await
        .map_err(|e| Error::Platform(e.to_string()))?;
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .map_err(|e| Error::Platform(e.to_string()))?;
    match serde_json::from_str::<IpcResponse>(line.trim()).map_err(|e| Error::Json(e))? {
        IpcResponse::Policy { policy } => Ok(format!(
            "策略已重新应用：{} 条规则，revision={}",
            policy.rules.len(),
            policy.revision
        )),
        IpcResponse::Error { message } => Err(Error::Platform(format!("service 拒绝：{message}"))),
        other => Err(Error::Platform(format!("未预期的响应：{other:?}"))),
    }
}