//! v9 分块 zstd 压缩段容器（W3 快照压缩）。
//!
//! v8 布局（32B `entries` + 独立 `allocated.dat` 列）之上，把逻辑上只读的
//! 快照段（entries/frns/dirs/ranges/names/dirpaths）切成固定大小的原始块
//! （默认 512 KB），逐块 zstd 压缩并并行编码/解码。容器自带块索引与每块
//! crc32，整段条目的总 crc32 与块数同时记录在代际 manifest 的 `segments`
//! 里（见 [`crate::persist_v6::V6SegmentBlock`]）。
//!
//! 布局（全部小端）：
//! - 头部 24B：magic `FXZ1`(4) / format_version=1(4) / chunk_raw(4) /
//!   chunk_count(4) / raw_crc32(4) / reserved(4)
//! - 块索引 `chunk_count × 24B`：raw_len(4) / comp_len(4) / chunk_crc32(4) /
//!   reserved(4) / payload_off(8，相对文件起点)
//! - 载荷：各块独立 zstd 帧，按块序排列
//!
//! 空段（0 字节）写成只有头部的 24 字节文件，块数为 0。

use rayon::prelude::*;

use crate::Result;

pub(crate) const ZST_MAGIC: [u8; 4] = *b"FXZ1";
pub(crate) const ZST_FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 24;
const INDEX_ENTRY_LEN: usize = 24;
/// 默认每块原始字节数（roadmap 要求 256 KB～1 MB，取中间值 512 KB）。
pub(crate) const DEFAULT_CHUNK_RAW: usize = 512 * 1024;
/// zstd 压缩级别：3 为速度/体积平衡档（冷加载优先）。
pub(crate) const COMPRESS_LEVEL: i32 = 3;

#[derive(Debug, Clone)]
pub(crate) struct ZstEncoded {
    pub bytes: Vec<u8>,
    pub raw_len: u64,
    pub crc32: u32,
    pub chunk_count: u32,
}

fn corrupt(msg: impl Into<String>) -> crate::Error {
    crate::Error::Persist(format!("压缩段损坏：{}", msg.into()))
}

/// 把 `raw` 按 `chunk_raw` 切块并行 zstd 压缩，组装成带索引/校验的容器。
pub(crate) fn encode_chunked(raw: &[u8], chunk_raw: usize, level: i32) -> Result<ZstEncoded> {
    if chunk_raw == 0 || chunk_raw > u32::MAX as usize {
        return Err(crate::Error::Persist(format!("非法 chunk_raw {chunk_raw}")));
    }
    let raw_crc = crc32fast::hash(raw);
    let chunks: Vec<(Vec<u8>, u32)> = raw
        .par_chunks(chunk_raw)
        .map(|c| {
            let comp = zstd::bulk::compress(c, level)
                .map_err(|e| crate::Error::Persist(format!("zstd 压缩失败: {e}")))?;
            Ok::<(Vec<u8>, u32), crate::Error>((comp, crc32fast::hash(c)))
        })
        .collect::<Result<Vec<_>>>()?;
    let count = chunks.len();
    if count > u32::MAX as usize {
        return Err(crate::Error::Persist("压缩块数量溢出".into()));
    }
    let index_end = HEADER_LEN
        .checked_add(count.checked_mul(INDEX_ENTRY_LEN).ok_or_else(|| corrupt("块索引大小溢出"))?)
        .ok_or_else(|| corrupt("块索引大小溢出"))?;
    let payload_total: usize = chunks.iter().map(|(c, _)| c.len()).sum();
    let mut bytes = Vec::with_capacity(index_end + payload_total);
    bytes.extend_from_slice(&ZST_MAGIC);
    bytes.extend_from_slice(&ZST_FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(chunk_raw as u32).to_le_bytes());
    bytes.extend_from_slice(&(count as u32).to_le_bytes());
    bytes.extend_from_slice(&raw_crc.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    let mut off = index_end as u64;
    let mut raw_len_acc = 0usize;
    for (chunk_raw_len, (comp, crc)) in raw.chunks(chunk_raw).zip(chunks.iter()) {
        bytes.extend_from_slice(&(chunk_raw_len.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&off.to_le_bytes());
        off += comp.len() as u64;
        raw_len_acc += chunk_raw_len.len();
    }
    for (comp, _) in &chunks {
        bytes.extend_from_slice(comp);
    }
    debug_assert_eq!(bytes.len(), off as usize);
    debug_assert_eq!(raw_len_acc, raw.len());
    Ok(ZstEncoded { bytes, raw_len: raw.len() as u64, crc32: raw_crc, chunk_count: count as u32 })
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn read_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        b[at], b[at + 1], b[at + 2], b[at + 3], b[at + 4], b[at + 5], b[at + 6], b[at + 7],
    ])
}

/// 解析容器并按块表并行解压（每块校验 raw_len / crc32，整段再校验总长 / 总 crc）。
/// `expected_chunk_count` 来自 manifest（有则校验，防索引被截断后仍能拼出短数据）。
pub(crate) fn decode_chunked(
    file: &[u8],
    expected_raw_len: usize,
    expected_crc: Option<u32>,
    expected_chunk_count: Option<u32>,
) -> Result<Vec<u8>> {
    if file.len() < HEADER_LEN {
        return Err(corrupt(format!("文件太短 {}B < 头 {HEADER_LEN}B", file.len())));
    }
    if file[0..4] != ZST_MAGIC {
        return Err(corrupt("magic 不匹配"));
    }
    let fmt = read_u32(file, 4);
    if fmt != ZST_FORMAT_VERSION {
        return Err(corrupt(format!("不支持容器版本 {fmt}")));
    }
    let chunk_raw = read_u32(file, 8) as usize;
    if chunk_raw == 0 || chunk_raw > 64 * 1024 * 1024 {
        return Err(corrupt(format!("非法块原始大小 {chunk_raw}")));
    }
    let count = read_u32(file, 12) as usize;
    let raw_crc = read_u32(file, 16);
    // [20..24] 为保留字段，不参与校验。
    if let Some(ec) = expected_chunk_count {
        if ec as usize != count {
            return Err(corrupt(format!("块数 {count} 与 manifest 记录 {ec} 不一致")));
        }
    }
    if let Some(ec) = expected_crc {
        if ec != raw_crc {
            return Err(corrupt(format!(
                "整段 crc {:08x} 与 manifest 记录 {:08x} 不一致",
                raw_crc, ec
            )));
        }
    }
    let index_end = count
        .checked_mul(INDEX_ENTRY_LEN)
        .and_then(|n| n.checked_add(HEADER_LEN))
        .ok_or_else(|| corrupt("块索引大小溢出"))?;
    if file.len() < index_end {
        return Err(corrupt(format!(
            "文件长度 {}B 不足以容纳 {count} 个块索引（需 {index_end}B）",
            file.len()
        )));
    }
    // 解析块表并校验范围。
    let mut table: Vec<(usize, usize, usize, u32)> = Vec::with_capacity(count);
    let mut sum_raw = 0usize;
    let mut prev_off = index_end;
    for i in 0..count {
        let at = HEADER_LEN + i * INDEX_ENTRY_LEN;
        let raw_len = read_u32(file, at) as usize;
        let comp_len = read_u32(file, at + 4) as usize;
        let crc = read_u32(file, at + 8);
        let off = read_u64(file, at + 16) as usize;
        if raw_len == 0 || raw_len > chunk_raw {
            return Err(corrupt(format!("块 {i} raw_len={raw_len} 超出块大小 {chunk_raw}")));
        }
        if comp_len == 0 {
            return Err(corrupt(format!("块 {i} comp_len=0")));
        }
        let end = off.checked_add(comp_len).ok_or_else(|| corrupt(format!("块 {i} 偏移溢出")))?;
        if off < index_end || end > file.len() {
            return Err(corrupt(format!(
                "块 {i} 范围 [{off},{end}) 越界（索引结束 {index_end}，文件 {}B）",
                file.len()
            )));
        }
        if off < prev_off {
            return Err(corrupt(format!("块 {i} 偏移 {off} 逆序（前一块结束 {prev_off}）")));
        }
        prev_off = end;
        sum_raw = sum_raw.checked_add(raw_len).ok_or_else(|| corrupt("总长溢出"))?;
        table.push((off, comp_len, raw_len, crc));
    }
    if sum_raw != expected_raw_len {
        return Err(corrupt(format!(
            "块表总原始长度 {sum_raw} 与期望 {expected_raw_len} 不一致"
        )));
    }
    if count == 0 {
        if expected_raw_len != 0 {
            return Err(corrupt("块数为 0 但期望非空段"));
        }
        if raw_crc != crc32fast::hash(&[]) {
            return Err(corrupt("空段 crc 不匹配"));
        }
        return Ok(Vec::new());
    }
    // 并行解压 + 每块校验。
    let decoded: Vec<Result<Vec<u8>>> = table
        .par_iter()
        .enumerate()
        .map(|(i, &(off, comp_len, raw_len, crc))| {
            let raw = zstd::bulk::decompress(&file[off..off + comp_len], raw_len)
                .map_err(|e| corrupt(format!("块 {i} zstd 解压失败: {e}")))?;
            if raw.len() != raw_len {
                return Err(corrupt(format!(
                    "块 {i} 解压长度 {} 与块表 {raw_len} 不一致",
                    raw.len()
                )));
            }
            let got = crc32fast::hash(&raw);
            if got != crc {
                return Err(corrupt(format!(
                    "块 {i} crc {got:08x} 与块表 {crc:08x} 不一致"
                )));
            }
            Ok(raw)
        })
        .collect();
    let mut out = Vec::with_capacity(expected_raw_len);
    for chunk in decoded {
        out.extend_from_slice(&chunk?);
    }
    if out.len() != expected_raw_len {
        return Err(corrupt(format!(
            "解压总长 {} 与期望 {expected_raw_len} 不一致",
            out.len()
        )));
    }
    let got_crc = crc32fast::hash(&out);
    if got_crc != raw_crc {
        return Err(corrupt(format!(
            "整段 crc {got_crc:08x} 与容器头 {raw_crc:08x} 不一致"
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_roundtrip_multi_chunk_and_empty() {
        // 多块、含不可压缩随机数据与高重复数据，边界不整除。
        let mut raw: Vec<u8> = Vec::new();
        for i in 0..300_000u32 {
            raw.extend_from_slice(&i.to_le_bytes());
            if i % 7 == 0 {
                raw.extend_from_slice(b"findx-compressed-segment");
            }
        }
        for chunk_raw in [1024usize, 64 * 1024, 512 * 1024] {
            let enc = encode_chunked(&raw, chunk_raw, COMPRESS_LEVEL).unwrap();
            assert_eq!(enc.raw_len, raw.len() as u64);
            assert_eq!(enc.chunk_count, raw.len().div_ceil(chunk_raw) as u32);
            let got = decode_chunked(&enc.bytes, raw.len(), Some(enc.crc32), Some(enc.chunk_count)).unwrap();
            assert_eq!(got, raw);
        }
        let empty = encode_chunked(&[], 1024, COMPRESS_LEVEL).unwrap();
        assert_eq!(empty.chunk_count, 0);
        assert_eq!(empty.bytes.len(), HEADER_LEN);
        let got = decode_chunked(&empty.bytes, 0, Some(empty.crc32), Some(0)).unwrap();
        assert!(got.is_empty());
    }

    #[test]
    fn chunked_detects_corruption_truncation_and_bad_magic() {
        let raw: Vec<u8> = (0..200_000u32).flat_map(|i| (i % 251) as u8..=(i % 251) as u8).collect();
        let enc = encode_chunked(&raw, 64 * 1024, COMPRESS_LEVEL).unwrap();
        assert!(enc.chunk_count >= 4);
        // 1) 末块载荷翻 1 bit → 块 crc 或 zstd 解压失败。
        let mut bad_payload = enc.bytes.clone();
        let last = bad_payload.len() - 1;
        bad_payload[last] ^= 0x01;
        let e = decode_chunked(&bad_payload, raw.len(), Some(enc.crc32), Some(enc.chunk_count)).unwrap_err();
        assert!(e.to_string().contains("损坏"), "err={e}");
        // 2) 截断文件 → 越界报错而不是 panic。
        let e = decode_chunked(&enc.bytes[..enc.bytes.len() - 5], raw.len(), Some(enc.crc32), Some(enc.chunk_count)).unwrap_err();
        assert!(e.to_string().contains("损坏"), "err={e}");
        // 3) magic 不对。
        let mut bad_magic = enc.bytes.clone();
        bad_magic[0] = b'X';
        assert!(decode_chunked(&bad_magic, raw.len(), Some(enc.crc32), Some(enc.chunk_count)).is_err());
        // 4) manifest 记录的总 crc 不一致（容器内自洽但头被改成别的值）。
        let e = decode_chunked(&enc.bytes, raw.len(), Some(enc.crc32 ^ 1), Some(enc.chunk_count)).unwrap_err();
        assert!(e.to_string().contains("损坏"), "err={e}");
        // 5) 期望长度与块表不一致。
        let e = decode_chunked(&enc.bytes, raw.len() + 1, Some(enc.crc32), Some(enc.chunk_count)).unwrap_err();
        assert!(e.to_string().contains("损坏"), "err={e}");
        // 6) 块数不一致。
        let e = decode_chunked(&enc.bytes, raw.len(), Some(enc.crc32), Some(enc.chunk_count + 1)).unwrap_err();
        assert!(e.to_string().contains("损坏"), "err={e}");
        // 7) 头部太短。
        assert!(decode_chunked(&enc.bytes[..10], raw.len(), None, None).is_err());
    }
}