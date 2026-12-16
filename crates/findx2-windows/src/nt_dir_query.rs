//! 按目录批量拉取 `(FileId, size, mtime, ctime)` 的快路径。
//!
//! ## 为什么需要它
//! `fill_metadata_by_id_pooled`（`OpenFileById` per file）在 8.5M 文件的盘上实测 ~10 K files/s，
//! 是 `IRP_MJ_CREATE` + `IRP_MJ_QUERY_INFORMATION` 两次内核往返 × N 的物理上限。
//! 而 `GetFileInformationByHandleEx(h_dir, FileIdBothDirectoryInfo, buf, 64K)` 一次 syscall
//! 就能拿回目录里**一批**子项的 size/时间/FRN，摊销到单文件只剩 ~几百纳秒 memcpy。
//!
//! ## 原理
//! - 入口：所有目录的 (dir_frn, file_id_128_opt) 列表 + 每个目录预期含多少子文件的快速估计；
//! - 每个 rayon 任务独立打开一次卷句柄（与 `fill_metadata_by_id_pooled` 同策略）；
//! - 对每个 dir_frn：`OpenFileById(vol, dir_frn, FILE_LIST_DIRECTORY)` → 循环
//!   `GetFileInformationByHandleEx(FileIdBothDirectoryInfo, buf)` 直到 ERROR_NO_MORE_FILES；
//! - 每条记录提取 `FileId(u64)` + `EndOfFile(i64, 单位字节)` + `LastWriteTime(FILETIME u64)` +
//!   `CreationTime(FILETIME u64)`，直接塞进输出 vec；
//! - 输出键是 FRN（u64），由上层按 FRN→entry_idx 映射写回 `files[]`。
//!
//! ## 取舍
//! - 未处理 ReFS 128-bit ID：ReFS 下 `FileIdBothDirectoryInfo` 的 FileId 字段就不是稳定的 FRN，
//!   本实现跳过这种卷（上层 fall back 到 OpenFileById）。实际 Win10/11 默认 NTFS，99% 用户不踩到。
//! - 目录内的子目录 entry 也会被 syscall 顺带返回，我们简单过滤掉 `FILE_ATTRIBUTE_DIRECTORY`，
//!   目录自己的 mtime/ctime 由其父目录的这次扫描附带拿到。
//! - reparse point 的处理：`OpenFileById` 默认会跟随，我们不加 `FILE_FLAG_OPEN_REPARSE_POINT`
//!   —— 因为 reparse 目录通常就是我们想进去的符号链接/junction；OneDrive cloud 占位文件
//!   不会触发下载（只读元数据）。

#[cfg(windows)]
use std::mem::size_of;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(windows)]
use std::sync::Arc;

#[cfg(windows)]
use rayon::prelude::*;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ExtendedFileIdType, FileIdExtdDirectoryInfo, FileIdType,
    GetFileInformationByHandleEx, OpenFileById, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_128,
    FILE_ID_DESCRIPTOR, FILE_ID_EXTD_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

/// `FILE_ID_128` → 64 位 FRN：取 `Identifier` 的前 8 字节按小端拼 u64
/// （NTFS 上即 `序号<<48 | MFT 记录号`，与 `USN_RECORD` / `$MFT` 扫描得到的 FRN 同源，
/// 与 `mft.rs` 里 `u64::from_le_bytes(id128[0..8])` 同一口径）。
///
/// 注意 `Identifier` 是 `[u8; 16]` 而不是 `[u32; 4]`：以前这里写成
/// `Identifier[0] as u64 | (Identifier[1] as u64) << 32`，把**字节 0 和字节 1**
/// 拼成了一个值（真 FRN `0x0001_0000_0023_8F0D` 被解成 `0x0000_008F_0000_000D`），
/// 目录批读拿到的每一条 FRN 都查不到索引条目 → `commit_metadata_observation`
/// 永远提交 0 条（线上日志「已补全 0/10851856」），回填卡在目录扫描阶段空转。
#[cfg(windows)]
#[inline]
fn file_id_128_low64(id: &FILE_ID_128) -> u64 {
    let b = &id.Identifier;
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// 单条回填结果：`(frn, size, mtime_filetime, ctime_filetime, allocated)`。
///
/// `allocated` = `FILE_ID_EXTD_DIR_INFO.AllocationSize`：簇对齐后的磁盘成本。
/// `0` = 未取到（老 API 回退路径）。
#[cfg(windows)]
pub type DirMetaRec = (u64, u64, u64, u64, u64);
#[cfg(not(windows))]
pub type DirMetaRec = (u64, u64, u64, u64, u64);

/// syscall 缓冲区大小。1MB：普通目录一次吃完，node_modules 这类大目录也少几次往返。
/// 每个 rayon 任务一份 buf；HDD 2 线程 ≈ 2MB，SSD 十余线程 ≈ 十几 MB，可接受。
#[cfg(windows)]
const BUF_CAP: usize = 1024 * 1024;
/// 每个 rayon 任务承担的目录数下限。目录级 syscall 已经很便宜，切过细反而浪费。
#[cfg(windows)]
const MIN_DIRS_PER_CHUNK: usize = 1024;
/// 每线程目标块数。
#[cfg(windows)]
const CHUNKS_PER_THREAD: usize = 8;
/// 进度上报节流（按已处理目录数）。
#[cfg(windows)]
const PROGRESS_EVERY_DIRS: usize = 50_000;

/// 按目录批量回填：对每个 `(dir_frn, dir_id_128)` 打开目录并枚举子项，
/// 返回一个 `(frn, size, mtime, ctime)` 的扁平 vec。
///
/// 失败的目录（权限、已删、句柄失效）会被直接跳过，不阻塞整体。
#[cfg(windows)]
pub fn fetch_dir_meta_batched(
    volume_device_path: &str,
    dir_frns: &[(u64, Option<[u8; 16]>)],
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
    cancel: Option<Arc<AtomicBool>>,
) -> Vec<DirMetaRec> {
    if dir_frns.is_empty() {
        return Vec::new();
    }
    let total_dirs = dir_frns.len();
    let threads = std::thread::available_parallelism()
        .map(|x| x.get())
        .unwrap_or(8)
        .max(1);
    let desired_chunks = threads.saturating_mul(CHUNKS_PER_THREAD);
    let mut chunk_sz = (total_dirs + desired_chunks - 1) / desired_chunks;
    if chunk_sz < MIN_DIRS_PER_CHUNK {
        chunk_sz = MIN_DIRS_PER_CHUNK;
    }

    findx2_core::progress!(
        "NtQueryDirectoryFile 批量：dirs={} threads={} chunk={} (~{} 块)",
        total_dirs,
        threads,
        chunk_sz,
        (total_dirs + chunk_sz - 1) / chunk_sz,
    );

    let done_dirs = Arc::new(AtomicUsize::new(0));
    let path_owned = volume_device_path.to_string();

    let nested: Vec<Vec<DirMetaRec>> = dir_frns
        .par_chunks(chunk_sz)
        .map(|chunk| {
            if let Some(c) = cancel.as_ref() {
                if c.load(Ordering::Relaxed) {
                    return Vec::new();
                }
            }

            let wide: Vec<u16> = path_owned.encode_utf16().chain(Some(0)).collect();
            let vol = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            };
            let vol_h = match vol {
                Ok(h) if !h.is_invalid() => h,
                Ok(h) => {
                    let _ = unsafe { CloseHandle(h) };
                    findx2_core::progress!(
                        "NtQueryDirectoryFile: CreateFileW 返回无效句柄（需管理员权限）{}",
                        path_owned
                    );
                    return Vec::new();
                }
                Err(e) => {
                    findx2_core::progress!(
                        "NtQueryDirectoryFile: CreateFileW 失败（需管理员权限）{}: {}",
                        path_owned,
                        e
                    );
                    return Vec::new();
                }
            };

            // 单 chunk 里所有 dir 共享 1MB syscall buf（u64 对齐，FILE_ID_BOTH_DIR_INFO 要求）。
            let mut buf: Vec<u64> = vec![0u64; BUF_CAP / 8];
            let mut out: Vec<DirMetaRec> = Vec::with_capacity(chunk.len() * 6);

            let mut local_done = 0usize;
            for &(dir_frn, dir_id128) in chunk {
                if local_done & 0x3FF == 0 {
                    if let Some(c) = cancel.as_ref() {
                        if c.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                }
                local_done += 1;

                let Some(dir_h) = (unsafe { open_dir_by_id(vol_h, dir_frn, dir_id128) }) else {
                    continue;
                };
                unsafe {
                    enumerate_dir_into(dir_h, &mut buf, &mut out);
                    let _ = CloseHandle(dir_h);
                }
            }

            let _ = unsafe { CloseHandle(vol_h) };

            let prev = done_dirs.fetch_add(chunk.len(), Ordering::Relaxed);
            let cur = (prev + chunk.len()).min(total_dirs);
            let prev_bucket = prev / PROGRESS_EVERY_DIRS;
            let cur_bucket = cur / PROGRESS_EVERY_DIRS;
            if cur_bucket > prev_bucket || cur >= total_dirs {
                findx2_core::progress!(
                    "NtQueryDirectoryFile 进度：dirs {}/{} ({}%) 累计条目 ~{}",
                    cur,
                    total_dirs,
                    cur * 100 / total_dirs.max(1),
                    out.len(),
                );
            }
            if let Some(cb) = progress {
                cb(cur, total_dirs);
            }
            out
        })
        .collect();

    let mut all = Vec::with_capacity(total_dirs * 6);
    for v in nested {
        all.extend(v);
    }
    findx2_core::progress!(
        "NtQueryDirectoryFile 批量结束：处理目录 {}，回填条目 {}",
        total_dirs,
        all.len(),
    );
    all
}

#[cfg(not(windows))]
pub fn fetch_dir_meta_batched(
    _volume_device_path: &str,
    _dir_frns: &[(u64, Option<[u8; 16]>)],
    _progress: Option<&(dyn Fn(usize, usize) + Sync)>,
    _cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Vec<DirMetaRec> {
    Vec::new()
}

#[cfg(windows)]
unsafe fn open_dir_by_id(vol: HANDLE, dir_frn: u64, dir_id128: Option<[u8; 16]>) -> Option<HANDLE> {
    // 首选 64 位 FileId。
    let mut desc = FILE_ID_DESCRIPTOR::default();
    desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
    desc.Type = FileIdType;
    desc.Anonymous.FileId = dir_frn as i64;
    // FILE_LIST_DIRECTORY 必须 + BACKUP_SEMANTICS 以便 GetFileInformationByHandleEx 返回目录信息。
    let h1 = OpenFileById(
        vol,
        &desc,
        FILE_LIST_DIRECTORY.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        None,
        FILE_FLAG_BACKUP_SEMANTICS,
    );
    if let Ok(h) = h1 {
        if !h.is_invalid() {
            return Some(h);
        }
        let _ = CloseHandle(h);
    }
    // 回退 128 位 ID（ReFS / USN v3 场景）。
    let id128 = dir_id128?;
    let mut desc2 = FILE_ID_DESCRIPTOR::default();
    desc2.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
    desc2.Type = ExtendedFileIdType;
    desc2.Anonymous.ExtendedFileId = FILE_ID_128 { Identifier: id128 };
    let h2 = OpenFileById(
        vol,
        &desc2,
        FILE_LIST_DIRECTORY.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        None,
        FILE_FLAG_BACKUP_SEMANTICS,
    )
    .ok()?;
    if h2.is_invalid() {
        return None;
    }
    Some(h2)
}

#[cfg(windows)]
unsafe fn enumerate_dir_into(dir_h: HANDLE, buf: &mut [u64], out: &mut Vec<DirMetaRec>) {
    const ATTR_DIRECTORY: u32 = 0x10;
    let buf_bytes = buf.as_mut_ptr() as *mut u8;
    let buf_len = (buf.len() * 8) as u32;

    loop {
        // 用 FileIdExtdDirectoryInfo（不是 FileIdBothDirectoryInfo）：只有 EXTD 同时带
        // `EndOfFile`（逻辑大小）和 `AllocationSize`（簇对齐的磁盘成本）。BOTH 只有前者，
        // 物理占用必须事后逐文件 `GetCompressedFileSizeW`——那条路在 200 万条上要多花几秒，
        // 而且拿不到「索引里已经有多少」的一致口径。
        let r = GetFileInformationByHandleEx(
            dir_h,
            FileIdExtdDirectoryInfo,
            buf_bytes as *mut _,
            buf_len,
        );
        if r.is_err() {
            // 首次就失败（含 ERROR_NO_MORE_FILES / ERROR_ACCESS_DENIED 等）：直接退出该目录。
            break;
        }
        // 遍历链式 FILE_ID_EXTD_DIR_INFO：每条 NextEntryOffset=0 表示末尾。
        let mut p = buf_bytes;
        loop {
            let rec = &*(p as *const FILE_ID_EXTD_DIR_INFO);
            let next = rec.NextEntryOffset;
            // 过滤 "." / ".." / 子目录。
            let is_dir = (rec.FileAttributes & ATTR_DIRECTORY) != 0;
            // FileName 是 WCHAR 变长数组，长度字节数 rec.FileNameLength；
            // 我们不关心文件名，只看 [".", ".."]：第 1 字符 '.' 且长度 2/4 字节。
            let name_bytes = rec.FileNameLength as usize;
            let is_dot = if name_bytes == 2 || name_bytes == 4 {
                let name_ptr = (&rec.FileName) as *const u16;
                let c0 = *name_ptr;
                if c0 != b'.' as u16 {
                    false
                } else if name_bytes == 2 {
                    true
                } else {
                    let c1 = *name_ptr.add(1);
                    c1 == b'.' as u16
                }
            } else {
                false
            };

            if !is_dir && !is_dot {
                // FileId 是 128 位；NTFS 下低 64 位等于 FRN，与 `FileIdBothDirectoryInfo`
                // 的语义一致。ReFS/其他可能是不稳定 id，上层按 frn 映射找不到就自然丢弃。
                let frn = file_id_128_low64(&rec.FileId);
                // LARGE_INTEGER：这里直接拼成 i64 当 FILETIME 处理。
                let mtime = rec.LastWriteTime as u64;
                let ctime = rec.CreationTime as u64;
                let size = rec.EndOfFile as u64;
                // 稀疏/压缩文件：AllocationSize 是「预留」而非真实成本，但它是索引里
                // 唯一能零成本拿到的物理口径；精确值仍由 `findx2-actions::alloc` 按需测。
                let allocated = rec.AllocationSize as u64;
                out.push((frn, size, mtime, ctime, allocated));
            }
            if next == 0 {
                break;
            }
            p = p.add(next as usize);
        }
        // 下一轮 syscall 会续接剩余条目（GetFileInformationByHandleEx 对同一句柄是有状态的）。
    }
}

/// Stateful bounded directory reader. One reusable syscall buffer and one page of
/// records; even a directory containing millions of files never builds a result Vec
/// for the whole directory. The caller consumes each page before issuing another IO.
#[cfg(windows)]
pub struct DirMetadataReader {
    volume:Option<HANDLE>, directory:Option<HANDLE>, buffer:Vec<u64>, records:Vec<DirMetaRec>,
}
#[cfg(windows)]
impl DirMetadataReader {
    fn storage(bytes:usize)->Result<(Vec<u64>,Vec<DirMetaRec>),String> {
        if !(4096..=1024*1024).contains(&bytes){return Err("directory IO page byte budget must be 4KiB..1MiB".into());}
        let mut buffer=Vec::new();buffer.try_reserve_exact(bytes/8).map_err(|_|"directory IO buffer allocation failed")?;buffer.resize(bytes/8,0);
        let max_records=bytes/std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO,FileName);
        let mut records=Vec::new();records.try_reserve_exact(max_records).map_err(|_|"directory record page allocation failed")?;
        Ok((buffer,records))
    }
    pub fn open_volume(path:&str,bytes:usize)->Result<Self,String> {
        let (buffer,records)=Self::storage(bytes)?;
        let wide:Vec<u16>=path.encode_utf16().chain(Some(0)).collect();
        let handle=unsafe{CreateFileW(PCWSTR(wide.as_ptr()),GENERIC_READ.0,FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,None,OPEN_EXISTING,FILE_FLAG_BACKUP_SEMANTICS,None)}.map_err(|e|e.to_string())?;
        Ok(Self{volume:Some(handle),directory:None,buffer,records})
    }
    /// Explicit finite public-fixture directories only; no volume/journal access.
    pub fn open_path(path:&std::path::Path,bytes:usize)->Result<Self,String> {
        use std::os::windows::ffi::OsStrExt;
        let (buffer,records)=Self::storage(bytes)?;
        let wide:Vec<u16>=path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle=unsafe{CreateFileW(PCWSTR(wide.as_ptr()),FILE_LIST_DIRECTORY.0,FILE_SHARE_READ|FILE_SHARE_WRITE|FILE_SHARE_DELETE,None,OPEN_EXISTING,FILE_FLAG_BACKUP_SEMANTICS,None)}.map_err(|e|e.to_string())?;
        Ok(Self{volume:None,directory:Some(handle),buffer,records})
    }
    pub fn start_directory(&mut self,frn:u64,id128:Option<[u8;16]>)->Result<(),String> {
        if let Some(old)=self.directory.take(){let _=unsafe{CloseHandle(old)};}
        let volume=self.volume.ok_or("reader has no volume handle")?;
        self.directory=unsafe{open_dir_by_id(volume,frn,id128)};
        if self.directory.is_none(){return Err("directory metadata open failed; fallback required".into());}
        Ok(())
    }
    pub fn capacity_bytes(&self)->usize{self.buffer.capacity()*8+self.records.capacity()*std::mem::size_of::<DirMetaRec>()}
    pub fn read_page(&mut self)->Result<Option<&[DirMetaRec]>,String> {
        let dir=self.directory.ok_or("directory reader is not positioned")?;
        self.records.clear();
        let bytes=self.buffer.len()*8;
        let base=self.buffer.as_mut_ptr() as *mut u8;
        if let Err(error)=unsafe{GetFileInformationByHandleEx(dir,FileIdExtdDirectoryInfo,base as *mut _,bytes as u32)} {
            if error.code().0 as u32 & 0xffff == 18 {return Ok(None);}
            return Err(error.to_string());
        }
        self.decode_page()?;
        Ok(Some(&self.records))
    }
    fn decode_page(&mut self)->Result<(),String> {
        self.records.clear();
        let bytes=self.buffer.len()*8;
        let base=self.buffer.as_ptr() as *const u8;
        let header=std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO,FileName);
        let mut offset=0usize;
        loop {
            if offset.saturating_add(size_of::<FILE_ID_EXTD_DIR_INFO>())>bytes{return Err("short directory record page".into());}
            let rec=unsafe{&*(base.add(offset) as *const FILE_ID_EXTD_DIR_INFO)};
            let name_bytes=rec.FileNameLength as usize;
            if name_bytes<2 || name_bytes%2!=0 || offset.saturating_add(header).saturating_add(name_bytes)>bytes{return Err("invalid directory name length".into());}
            if rec.FileAttributes&0x10==0 {
                if self.records.len()==self.records.capacity(){return Err("directory record page exceeds reserved byte budget".into());}
                self.records.push((file_id_128_low64(&rec.FileId),rec.EndOfFile.max(0) as u64,rec.LastWriteTime as u64,rec.CreationTime as u64,rec.AllocationSize.max(0) as u64));
            }
            if rec.NextEntryOffset==0{break;}
            let next=rec.NextEntryOffset as usize;
            if next<header.saturating_add(name_bytes) || next%8!=0 || offset.saturating_add(next)>=bytes{return Err("invalid directory record link".into());}
            offset+=next;
        }
        Ok(())
    }
}
#[cfg(windows)]
impl Drop for DirMetadataReader {
    fn drop(&mut self){
        if let Some(h)=self.directory.take(){let _=unsafe{CloseHandle(h)};}
        if let Some(h)=self.volume.take(){let _=unsafe{CloseHandle(h)};}
    }
}

#[cfg(all(test,windows))]
mod streaming_fixture_tests {
 use super::*;
 #[test]
 fn streaming_parser_rejects_short_overlapping_and_invalid_name_pages(){
  let (buffer,records)=DirMetadataReader::storage(4096).unwrap();
  let mut reader=DirMetadataReader{volume:None,directory:None,buffer,records};
  let write=|r:&mut DirMetadataReader,name:u32,next:u32|{
   let mut rec:FILE_ID_EXTD_DIR_INFO=unsafe{std::mem::zeroed()};rec.FileNameLength=name;rec.NextEntryOffset=next;rec.EndOfFile=7;rec.AllocationSize=4096;
   rec.FileId.Identifier[0]=10;rec.FileId.Identifier[1]=0;
   unsafe{std::ptr::write(r.buffer.as_mut_ptr() as *mut FILE_ID_EXTD_DIR_INFO,rec);}
  };
  write(&mut reader,2,0);reader.decode_page().unwrap();assert_eq!(reader.records.len(),1);
  // EXTD 记录同时带出 AllocationSize，索引里直接有物理占用。
  assert_eq!(reader.records[0].0,10,"FRN 取 128 位 id 的低 64 位");
  assert_eq!(reader.records[0].1,7,"EndOfFile = 逻辑大小");
  assert_eq!(reader.records[0].4,4096,"AllocationSize = 簇对齐的磁盘成本");
  write(&mut reader,3,0);assert!(reader.decode_page().unwrap_err().contains("name"));
  write(&mut reader,u32::MAX-1,0);assert!(reader.decode_page().unwrap_err().contains("name"));
  let header=std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO,FileName);
  write(&mut reader,256,((header+7)/8*8) as u32);assert!(reader.decode_page().unwrap_err().contains("link"));
  write(&mut reader,2,0);reader.buffer.truncate(size_of::<FILE_ID_EXTD_DIR_INFO>()/8-1);
  assert!(reader.decode_page().unwrap_err().contains("short"));
 }
 #[test]
 fn file_id_128_decodes_little_endian_low64_not_byte_pairs(){
  // 线上真实形状的 FRN：序号 1<<48 | 记录号 0x238F0D。Identifier 是 [u8;16]，
  // 正确解出来必须等于这个 u64；把 byte0/byte1 当 u32 拼会得到 0x0000_008F_0000_000D。
  let frn: u64 = 0x0001_0000_0023_8F0D;
  let (buffer,records)=DirMetadataReader::storage(4096).unwrap();
  let mut reader=DirMetadataReader{volume:None,directory:None,buffer,records};
  let mut rec:FILE_ID_EXTD_DIR_INFO=unsafe{std::mem::zeroed()};
  rec.FileNameLength=2;rec.NextEntryOffset=0;rec.EndOfFile=7;rec.AllocationSize=4096;
  let mut id128=[0u8;16];id128[..8].copy_from_slice(&frn.to_le_bytes());
  rec.FileId.Identifier=id128;
  unsafe{std::ptr::write(reader.buffer.as_mut_ptr() as *mut FILE_ID_EXTD_DIR_INFO,rec);}
  reader.decode_page().unwrap();
  assert_eq!(reader.records.len(),1);
  assert_eq!(reader.records[0].0,frn,"FRN 必须按小端 8 字节解出完整 64 位值");
  assert_ne!(reader.records[0].0,0x0000_008F_0000_000D,"不能是 byte0 | byte1<<32 的错误拼接");
 }
 #[test]
 fn bounded_reader_consumes_finite_public_directory_in_multiple_pages(){
  let nonce=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
  let root=std::env::temp_dir().join(format!("findx-t109-public-directory-{}-{nonce}",std::process::id()));std::fs::create_dir(&root).unwrap();
  for i in 0..512 {std::fs::write(root.join(format!("synthetic-{i}.bin")),vec![1u8;i%17]).unwrap();}
  let mut reader=DirMetadataReader::open_path(&root,4096).unwrap();let capacity=reader.capacity_bytes();let mut count=0;let mut pages=0;let mut bytes=0;
  while let Some(records)=reader.read_page().unwrap(){pages+=1;count+=records.len();bytes+=records.iter().map(|r|r.1).sum::<u64>();assert!(reader.capacity_bytes()==capacity);}
  assert_eq!(count,512);assert!(pages>1);assert_eq!(bytes,(0..512).map(|i|(i%17) as u64).sum::<u64>());assert!(capacity<8192);
  println!("public-path directory streaming records={count} pages={pages} fixed_capacity_bytes={capacity}; no volume/journal/MFT access");
  drop(reader);std::fs::remove_dir_all(root).unwrap();
 }
}
