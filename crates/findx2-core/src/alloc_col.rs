//! v8 起 `FileEntry` 缩回 32B，`allocated`（簇对齐的磁盘成本）独立成列。
//!
//! 为什么独立成列：
//! - 名字搜索扫描热路径只需要 `size/mtime/ctime/name_offset/dir_idx/attrs/n_len`，
//!   从不读 `allocated`；把它留在 40B 热表里既让条目跨 cacheline，又占 8B/条。
//! - 落盘拆成 `entries.dat`（32B/条）+ `allocated.dat`（8B/条）后，加载 v8 代际时
//!   `allocated.dat` 直接 `mmap`：只有占用页 / 磁盘清理 / 排序真正读取时才缺页进内存，
//!   稳态（加载后只搜索）RSS 近零。
//! - 之后 USN 增量对 `allocated` 的修改（`Mutation::Meta` / `MetadataBatch`）写进
//!   小覆盖表或追加段，不把整列拉进内存。

use std::path::Path;
use std::sync::Arc;

use fxhash::FxHashMap;
use memmap2::Mmap;

/// 与 `entries` 等长的 `allocated` 列（0 = 未知）。
#[derive(Clone, Debug)]
pub enum AllocCol {
    /// 内存列：新建索引 / 加载 v5–v7 老库 / 合并重建时使用。
    Mem(Vec<u64>),
    /// v8 代际：`allocated.dat` mmap（按需缺页）+ 增量覆盖层。
    Mapped {
        map: Arc<Mmap>,
        len: usize,
        patch: FxHashMap<u32, u64>,
        appended: Vec<u64>,
    },
}

impl Default for AllocCol {
    fn default() -> Self {
        AllocCol::Mem(Vec::new())
    }
}

impl AllocCol {
    pub fn new() -> Self {
        AllocCol::Mem(Vec::new())
    }

    pub fn from_vec(v: Vec<u64>) -> Self {
        AllocCol::Mem(v)
    }

    /// 以 mmap 挂载 `allocated.dat`（长度必须恰好 `len * 8` 字节）。
    pub fn map_file(path: &Path, len: usize) -> crate::Result<Self> {
        let expect = len.saturating_mul(8);
        let f = std::fs::File::open(path)
            .map_err(|e| crate::Error::Persist(format!("v8 打开 {} 失败: {e}", path.display())))?;
        let meta = f
            .metadata()
            .map_err(|e| crate::Error::Persist(format!("v8 stat {} 失败: {e}", path.display())))?;
        if (meta.len() as usize) < expect {
            return Err(crate::Error::Persist(format!(
                "v8 allocated.dat 长度 {} 小于期望 {}（文件损坏，走全量重建）",
                meta.len(),
                expect
            )));
        }
        if len == 0 {
            return Ok(AllocCol::Mem(Vec::new()));
        }
        // SAFETY: 代际文件发布后只读（增量提交写的是新代际副本，不改已发布文件）；
        // 文件句柄在 Map 后即可关闭，mmap 视图独立持有引用。
        let map = unsafe { Mmap::map(&f) }
            .map_err(|e| crate::Error::Persist(format!("v8 mmap {} 失败: {e}", path.display())))?;
        Ok(AllocCol::Mapped {
            map: Arc::new(map),
            len,
            patch: FxHashMap::default(),
            appended: Vec::new(),
        })
    }

    /// 当前列的逻辑长度（与 `entries.len()` 对齐）。
    pub fn len(&self) -> usize {
        match self {
            AllocCol::Mem(v) => v.len(),
            AllocCol::Mapped { len, appended, .. } => *len + appended.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 读一条；越界返回 0（与「未知」同义）。
    #[inline]
    pub fn get(&self, idx: usize) -> u64 {
        match self {
            AllocCol::Mem(v) => v.get(idx).copied().unwrap_or(0),
            AllocCol::Mapped { map, len, patch, appended } => {
                if idx < *len {
                    if let Some(&v) = patch.get(&(idx as u32)) {
                        return v;
                    }
                    let off = idx * 8;
                    let b = &map[off..off + 8];
                    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
                } else {
                    appended.get(idx - *len).copied().unwrap_or(0)
                }
            }
        }
    }

    /// 改一条（越界自动补零到 `idx + 1`）。
    pub fn set(&mut self, idx: usize, val: u64) {
        match self {
            AllocCol::Mem(v) => {
                if idx >= v.len() {
                    v.resize(idx + 1, 0);
                }
                v[idx] = val;
            }
            AllocCol::Mapped { len, patch, appended, .. } => {
                if idx < *len {
                    // 0 也要记进覆盖层：它可能把盘上的非零值改成未知。
                    patch.insert(idx as u32, val);
                } else {
                    let ai = idx - *len;
                    if ai >= appended.len() {
                        appended.resize(ai + 1, 0);
                    }
                    appended[ai] = val;
                }
            }
        }
    }

    /// 追加一条（新条目进库时调用）。
    pub fn push(&mut self, val: u64) {
        match self {
            AllocCol::Mem(v) => v.push(val),
            AllocCol::Mapped { appended, .. } => appended.push(val),
        }
    }

    /// 截断到 `n` 条（checkpoint 回滚）。
    pub fn truncate(&mut self, n: usize) {
        match self {
            AllocCol::Mem(v) => v.truncate(n),
            AllocCol::Mapped { map, len, patch, appended } => {
                if n < *len {
                    // 回滚到 mmap 基线以下（正常 checkpoint 回滚只截新追加条目，
                    // 不会走到这里）：物化前 n 条到内存列，保证逻辑长度准确。
                    let mut v = Vec::with_capacity(n);
                    for i in 0..n {
                        let val = match patch.get(&(i as u32)) {
                            Some(&p) => p,
                            None => {
                                let off = i * 8;
                                let b = &map[off..off + 8];
                                u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
                            }
                        };
                        v.push(val);
                    }
                    *self = AllocCol::Mem(v);
                } else {
                    appended.truncate(n - *len);
                }
            }
        }
    }

    /// 消费自己，展开成连续 `Vec<u64>`（多卷合并 / 老接口需要整列时用）。
    pub fn into_vec(self) -> Vec<u64> {
        match self {
            AllocCol::Mem(v) => v,
            AllocCol::Mapped { map, len, patch, mut appended } => {
                let mut out = vec![0u64; len];
                for (i, slot) in out.iter_mut().enumerate() {
                    let off = i * 8;
                    let b = &map[off..off + 8];
                    *slot = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                }
                for (k, v) in patch {
                    if let Some(slot) = out.get_mut(k as usize) {
                        *slot = v;
                    }
                }
                out.append(&mut appended);
                out
            }
        }
    }

    /// 序列化成小端 `u64 × len` 字节（v8 `allocated.dat` 内容）。
    pub fn to_le_bytes(&self) -> Vec<u8> {
        let n = self.len();
        let mut out = Vec::with_capacity(n * 8);
        match self {
            AllocCol::Mem(v) => {
                for x in v {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            AllocCol::Mapped { .. } => {
                for i in 0..n {
                    out.extend_from_slice(&self.get(i).to_le_bytes());
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_col_push_set_truncate() {
        let mut c = AllocCol::new();
        c.push(10);
        c.push(20);
        assert_eq!(c.len(), 2);
        assert_eq!(c.get(0), 10);
        c.set(1, 4096);
        c.set(0, 0);
        assert_eq!(c.get(1), 4096);
        assert_eq!(c.get(0), 0);
        c.truncate(1);
        assert_eq!(c.len(), 1);
        assert_eq!(c.get(1), 0);
    }

    #[test]
    fn mapped_col_overlay_and_truncate() {
        let dir = std::env::temp_dir().join(format!("findx-alloc-col-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("allocated.dat");
        let raw: Vec<u8> = [7u64, 8, 9].iter().flat_map(|v| v.to_le_bytes()).collect();
        std::fs::write(&p, &raw).unwrap();
        let mut c = AllocCol::map_file(&p, 3).unwrap();
        assert_eq!(c.get(0), 7);
        assert_eq!(c.get(2), 9);
        c.set(1, 0);
        assert_eq!(c.get(1), 0);
        c.push(111);
        assert_eq!(c.len(), 4);
        assert_eq!(c.get(3), 111);
        let bytes = c.to_le_bytes();
        let vals: Vec<u64> = bytes.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
        assert_eq!(vals, vec![7, 0, 9, 111]);
        c.truncate(2);
        assert_eq!(c.len(), 2);
        assert_eq!(c.get(1), 0);
        assert_eq!(c.into_vec(), vec![7, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}