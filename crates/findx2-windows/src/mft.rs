//! `FSCTL_ENUM_USN_DATA` 枚举 MFT 中的文件名（需管理员或备份特权）。

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;

    use findx2_core::{RawEntry, VolumeScanner};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use walkdir::WalkDir;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_HANDLE_EOF, GENERIC_READ, GENERIC_WRITE, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ExtendedFileIdType, FileIdType, GetFileInformationByHandle,
        GetFinalPathNameByHandleW, OpenFileById, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_128, FILE_ID_DESCRIPTOR,
        FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, MFT_ENUM_DATA_V0, MFT_ENUM_DATA_V1};
    use windows::Win32::System::IO::DeviceIoControl;

    /// USN 记录解析输出。字段：
    /// `(file_id_u64, parent_id_u64, file_attr, name_len, name_off, file_id_128, timestamp_ft)`
    /// - `timestamp_ft`：该记录的 USN TimeStamp（FILETIME u64，0 表示字段不可用）。
    ///   它并非 `$STANDARD_INFORMATION.LastWriteTime`，而是"最近一次 USN 事件的时间"。
    ///   在首次 MFT 枚举这个语境下，它几乎等于文件最后修改时间（偏差秒级，取决于当时的 journal 写入）；
    ///   比让 mtime 一直是 0 强太多，且**零额外 IO**。size 仍然拿不到（USN 记录里没 size 字段）。
    type UsnParsed = (u64, u64, u32, usize, usize, Option<[u8; 16]>, u64);

    /// 与 FindX `FindXNative.cpp` 一致：`MFT_ENUM_DATA_V0/1` 的 `HighUsn` 须为 journal 的 `NextUsn`，不能固定为 -1。
    /// 解析 `FSCTL_ENUM_USN_DATA` 缓冲区中的单条 USN 记录（v2 与 v3，见 Win32 `USN_RECORD_V2` / `USN_RECORD_V3`）。
    fn parse_enum_usn_record(rec: &[u8]) -> Option<UsnParsed> {
        if rec.len() < 8 {
            return None;
        }
        let record_len = u32::from_le_bytes(rec[0..4].try_into().ok()?) as usize;
        if record_len != rec.len() {
            return None;
        }
        let major = u16::from_le_bytes(rec[4..6].try_into().ok()?);
        match major {
            2 => {
                if rec.len() < 60 {
                    return None;
                }
                let file_id = u64::from_le_bytes(rec[8..16].try_into().ok()?);
                let parent_id = u64::from_le_bytes(rec[16..24].try_into().ok()?);
                // USN_RECORD_V2 布局：TimeStamp 在 off=32, 8B (LARGE_INTEGER = FILETIME)。
                let timestamp = u64::from_le_bytes(rec[32..40].try_into().ok()?);
                let file_attr = u32::from_le_bytes(rec[52..56].try_into().ok()?);
                let name_len = u16::from_le_bytes(rec[56..58].try_into().ok()?) as usize;
                let name_off = u16::from_le_bytes(rec[58..60].try_into().ok()?) as usize;
                Some((
                    file_id, parent_id, file_attr, name_len, name_off, None, timestamp,
                ))
            }
            3 => {
                if rec.len() < 76 {
                    return None;
                }
                // FILE_ID_128：FindX 取 Identifier 低 8 字节作为 64 位键；完整 16 字节供 OpenFileById 扩展 ID。
                let id128: [u8; 16] = rec[8..24].try_into().ok()?;
                let file_id = u64::from_le_bytes(id128[0..8].try_into().ok()?);
                let parent_id = u64::from_le_bytes(rec[24..32].try_into().ok()?);
                // USN_RECORD_V3 布局：TimeStamp 在 off=48, 8B。
                let timestamp = u64::from_le_bytes(rec[48..56].try_into().ok()?);
                let file_attr = u32::from_le_bytes(rec[68..72].try_into().ok()?);
                let name_len = u16::from_le_bytes(rec[72..74].try_into().ok()?) as usize;
                let name_off = u16::from_le_bytes(rec[74..76].try_into().ok()?) as usize;
                Some((
                    file_id,
                    parent_id,
                    file_attr,
                    name_len,
                    name_off,
                    Some(id128),
                    timestamp,
                ))
            }
            _ => None,
        }
    }

    /// 枚举缓冲：SSD 1MB / HDD 4MB。MFT 顺序读 100MB/s+，瓶颈在 ioctl 往返；
    /// HDD 更大缓冲减少寻道间隙（文献 64KB→1MB 是质变，1→4MB 再砍往返）。
    const BUF_SIZE_SSD: usize = 1024 * 1024;
    const BUF_SIZE_HDD: usize = 4 * 1024 * 1024;
    /// MFT ioctl 每若干批打印一次进度
    const MFT_PROGRESS_EVERY_BATCHES: u64 = 32;
    /// 目录遍历回退时每若干条打印一次
    const WALK_PROGRESS_EVERY: usize = 50_000;

    /// 全局"已枚举条目数"实时计数器（所有正在跑的扫描线程共同累加）。
    /// 用于让 GUI 在卷扫描过程中也能看到进度数字实时变动，
    /// 而不是等整个卷跑完才在 `index.indexing.json` 写一次。
    /// 设计为全局 atomic 而不是回调参数，是因为 `pub fn scan_volume_*` 已是稳定 API；
    /// 同时 `build_full_disk_index` 又是单例（一次建库不会并发跑两次），全局状态足够用。
    pub static SCAN_LIVE_ENTRIES: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    pub struct MftScanner;

    impl VolumeScanner for MftScanner {
        fn scan_into(
            &self,
            volume: &str,
            out: &mut dyn FnMut(RawEntry) -> findx2_core::Result<()>,
        ) -> findx2_core::Result<findx2_core::WatchCursor> {
            let (files, dirs) = scan_volume(volume)?;
            for e in dirs.into_iter().chain(files) {
                out(e)?;
            }
            Ok(findx2_core::WatchCursor::default())
        }
    }

    /// 全量元数据（$MFT 映射 + 必要时 `OpenFileById`），与历史行为一致。
    pub fn scan_volume(root: &str) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        scan_volume_inner(root, false)
    }

    /// 快速建库：仅 MFT 枚举文件名/FRN，不读 $MFT 属性流、不做 `OpenFileById` 回填；`size`/`mtime` 为占位 0。
    pub fn scan_volume_fast(root: &str) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        scan_volume_inner(root, true)
    }

    /// 从指定 FRN 开始的 ENUM 断点续扫（P1-0 extent 补尾用：只扫缺口，不回退、不注入根）。
    /// V0 单次；失败直接返回 Err（调用方决定回退策略）。
    pub fn scan_volume_from_frn(
        root: &str,
        start_frn: u64,
    ) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        let path = volume_path(root);
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let access = GENERIC_READ.0 | GENERIC_WRITE.0;
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        let h = match h {
            Ok(handle) if !handle.is_invalid() => handle,
            _ => {
                return Err(findx2_core::Error::Platform(format!(
                    "补尾枚举：无法打开卷 {path}"
                )));
            }
        };
        let high_usn = match unsafe { crate::usn::query_usn_journal(h) } {
            Ok(jd) => jd.NextUsn,
            Err(_) => -1i64,
        };
        let v0 = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: 0,
            LowUsn: 0,
            HighUsn: high_usn,
        };
        let enum_buf = if crate::volume_incurs_seek_penalty(root) {
            BUF_SIZE_HDD
        } else {
            BUF_SIZE_SSD
        };
        let r = enum_usn_data_loop(
            h,
            v0,
            std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
            "V0-tail",
            enum_buf,
            start_frn,
        );
        let _ = unsafe { CloseHandle(h) };
        let (files, dirs, _) = r?;
        Ok((files, dirs))
    }

    /// 返回 `(files, dirs)`；`fast` 为真时跳过元数据以加速首遍建库。
    fn scan_volume_inner(
        root: &str,
        fast: bool,
    ) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        // FAT/exFAT 等卷没有 NTFS MFT/USN 体系，卷句柄上的 extent/enum ioctl
        // 可能直接返回 ERROR_INVALID_FUNCTION。不要先刷一串“MFT 失败”再回退，
        // 直接走目录遍历 + Win32 元数据；身份用稳定路径哈希，避免依赖 FRN。
        let fs_name = crate::volume_filesystem_name(root).unwrap_or_default();
        if crate::is_path_enumerated_filesystem(&fs_name) {
            findx2_core::progress!(
                "检测到 {} 卷 {}：使用目录遍历索引（无 MFT/USN，实时增量需后续轮询重建）",
                fs_name,
                root
            );
            return scan_volume_walk_fallback(root, fast, true);
        }

        // P1-0 extent 直读优先：自带完整元数据，一次 IO 全拿；失败则走 ENUM 原路。
        // FINDX2_MFT_SOURCE=enum 强制 ENUM，=extents 强制 extent（失败即报错），默认 auto。
        // 2.5.16 起 extent 解析前应用 NTFS USA/fixup，并对异常 size 自动回退 ENUM。
        let mft_source = std::env::var("FINDX2_MFT_SOURCE").unwrap_or_else(|_| "auto".into());
        if mft_source != "enum" {
            match crate::mft_extents::scan_volume_extents(root) {
                Ok((mut files, mut dirs, tail_file_idx, tail_dir_idx)) => {
                    const MAX_SANE_FILE_SIZE: u64 = 1 << 50;
                    if files.iter().any(|f| f.size > MAX_SANE_FILE_SIZE) {
                        // 兜底：即使解析仍有漏网，也绝不让异常 size 进入索引。
                        findx2_core::progress!(
                            "MFT extent 结果含异常大小（>1 PiB），丢弃并回退 FSCTL_ENUM_USN_DATA …"
                        );
                    } else {
                        ensure_root_dir_entry(root, &mut dirs);
                        if tail_file_idx.is_empty() && tail_dir_idx.is_empty() {
                            findx2_core::progress!(
                                "MFT extent 直读完成：文件 {}，目录 {}（自带完整元数据，无需回填）。",
                                files.len(),
                                dirs.len()
                            );
                            let _ = fast;
                            return Ok((files, dirs));
                        }
                        // 混合路径：tail 条目缺元数据，只回填这些下标（bulk 不动）。
                        findx2_core::progress!(
                            "MFT extent 直读完成：文件 {}，目录 {}（尾部待回填文件 {}，目录 {}）…",
                            files.len(),
                            dirs.len(),
                            tail_file_idx.len(),
                            tail_dir_idx.len()
                        );
                        let path = volume_path(root);
                        if !tail_file_idx.is_empty() {
                            fill_files_metadata_open_by_indices(&path, &mut files, &tail_file_idx);
                        }
                        if !tail_dir_idx.is_empty() {
                            fill_files_metadata_open_by_indices(&path, &mut dirs, &tail_dir_idx);
                        }
                        let _ = fast;
                        return Ok((files, dirs));
                    }
                }
                Err(e) => {
                    findx2_core::progress!(
                        "MFT extent 直读不可用（{e}），回退 FSCTL_ENUM_USN_DATA …"
                    );
                    if mft_source == "extents" {
                        return Err(e);
                    }
                }
            }
        }
        let path = volume_path(root);
        findx2_core::progress!("索引：打开卷 {path} …");
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // 多数样本对卷使用 READ|WRITE，部分环境下仅 READ 会导致 FSCTL_ENUM_USN_DATA 首轮 EOF
        let access = GENERIC_READ.0 | GENERIC_WRITE.0;
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        let h = match h {
            Ok(handle) if !handle.is_invalid() => handle,
            Ok(handle) => {
                let _ = unsafe { CloseHandle(handle) };
                return Err(findx2_core::Error::Platform(format!(
                    "CreateFileW 返回无效句柄: {path}"
                )));
            }
            Err(e) => {
                return Err(findx2_core::Error::Platform(format!(
                    "无法打开卷 {path}: {e}"
                )));
            }
        };

        // MFT 直读（2024 优化）：通过卷句柄顺序读 $MFT，一次性提取所有文件的 size/mtime/ctime。
        // 替代历史上的 NtQueryDirectoryFile（逐目录）+ OpenFileById（逐文件），大幅减少系统调用。
        // 经验证 mtime/ctime 与 Win32 API 逐位一致，文件大小从 $DATA 属性正确获取。

        let high_usn = match unsafe { crate::usn::query_usn_journal(h) } {
            Ok(jd) => {
                findx2_core::progress!(
                    "USN Journal：NextUsn={}，MFT_ENUM HighUsn 与此对齐（与 FindX FindXNative 一致）",
                    jd.NextUsn
                );
                jd.NextUsn
            }
            Err(e) => {
                findx2_core::progress!(
                    "警告：FSCTL_QUERY_USN_JOURNAL 失败（{e}），MFT HighUsn 回退为 -1，枚举可能无数据"
                );
                -1i64
            }
        };

        // FindX v1：`MFT_ENUM_DATA_V0` + `HighUsn = jd.NextUsn`
        findx2_core::progress!("索引方式：MFT（FSCTL_ENUM_USN_DATA，V0）…");
        let v0 = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: 0,
            LowUsn: 0,
            HighUsn: high_usn,
        };
        let enum_buf = if crate::volume_incurs_seek_penalty(root) {
            findx2_core::progress!("卷画像：HDD（seek 惩罚），MFT 枚举缓冲 4MB");
            BUF_SIZE_HDD
        } else {
            BUF_SIZE_SSD
        };
        let r = enum_usn_data_loop(
            h,
            v0,
            std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
            "V0",
            enum_buf,
            0,
        );
        let (mut files, mut dirs, ok) = r?;

        if !ok || (files.is_empty() && dirs.is_empty()) {
            if !ok {
                findx2_core::progress!("提示：V0 未得到有效 ioctl 批次，尝试 V1 …");
            } else {
                findx2_core::progress!("提示：V0 无条目，尝试 V1 …");
            }
            let v1 = MFT_ENUM_DATA_V1 {
                StartFileReferenceNumber: 0,
                LowUsn: 0,
                HighUsn: high_usn,
                MinMajorVersion: 2,
                MaxMajorVersion: 4,
            };
            let r2 = enum_usn_data_loop(
                h,
                v1,
                std::mem::size_of::<MFT_ENUM_DATA_V1>() as u32,
                "V1",
                enum_buf,
                0,
            );
            if let Ok((f, d, ok2)) = r2 {
                if ok2 && (!f.is_empty() || !d.is_empty()) {
                    files = f;
                    dirs = d;
                }
            }
        }

        let _ = unsafe { CloseHandle(h) };

        if files.is_empty() && dirs.is_empty() {
            return scan_volume_walk_fallback(root, fast, false);
        }

        ensure_root_dir_entry(root, &mut dirs);

        findx2_core::progress!("MFT 枚举完成：文件 {}，目录 {}。", files.len(), dirs.len());

        // SSD/HDD 检测：SSD 上 MFT 直读仅覆盖 5-20%（碎片化），直接用 NtQueryDirectoryFile
        // 组合方案（99%+ 覆盖率）；HDD 上 MFT 直读仍有价值（顺序 I/O 快），保持原有策略。
        let ssd = crate::volumes::is_ssd(root);
        if ssd {
            findx2_core::progress!(
                "检测到 SSD，使用 NtQueryDirectoryFile 组合方案（跳过 MFT 直读）"
            );
        }

        if fast {
            if ssd {
                // SSD fast 路径：MFT 直读覆盖率太低(5-20%)，直接用 NtQueryDirectoryFile 拿元数据。
                // 比 MFT 直读+service 回填更快拿到完整数据。
                backfill_via_dir_query_and_open_by_id(&path, &mut files, &dirs);
            } else {
                // HDD fast 路径：把 $MFT 当文件打开直读（NTFS 驱动自动处理 extent 映射），
                // 一次性提取所有文件的 size/mtime/ctime，避免 service 后台回填。
                match crate::mft_read::read_mft_metadata(root) {
                    Ok((_record_size, mmap)) => {
                        let mut hit = 0usize;
                        for e in files.iter_mut() {
                            if let Some((sz, mt, ct, alloc)) =
                                crate::mft_read::lookup_meta(&mmap, e.file_id)
                            {
                                e.size = sz;
                                e.allocated = alloc;
                                e.mtime = mt;
                                e.ctime = ct;
                                hit += 1;
                            }
                        }
                        for e in dirs.iter_mut() {
                            if let Some((_sz, mt, ct, _alloc)) =
                                crate::mft_read::lookup_meta(&mmap, e.file_id)
                            {
                                e.mtime = mt;
                                e.ctime = ct;
                            }
                        }
                        let pct = hit * 100 / files.len().max(1);
                        findx2_core::progress!(
                            "fast 模式 MFT 直读命中：{}/{} ({}%)",
                            hit,
                            files.len(),
                            pct,
                        );
                        if pct < 50 {
                            findx2_core::progress!(
                                "fast 模式 MFT 直读命中率偏低({}%)，可能存在 FRN 不匹配或 $MFT 记录缺失",
                                pct,
                            );
                        }
                    }
                    Err(e) => {
                        findx2_core::progress!(
                            "fast 模式 MFT 直读失败（{e}），元数据将由 service 后台回填"
                        );
                    }
                }
            }
        } else {
            if ssd {
                // SSD full-stat 路径：MFT 直读覆盖率太低，直接用 NtQueryDirectoryFile 组合方案。
                // 一次扫描拿完整元数据，无需 backfill。
                backfill_via_dir_query_and_open_by_id(&path, &mut files, &dirs);
            } else {
                // HDD full-stat 路径：直读 $MFT，一次性提取所有文件的 size/mtime/ctime。
                // 比 NtQueryDirectoryFile（逐目录）+ OpenFileById（逐文件）快得多——
                // 只需一次批量顺序读取，避免百万次系统调用。
                match crate::mft_read::read_mft_metadata(root) {
                    Ok((_record_size, meta_map)) => {
                        let mut hit = 0usize;
                        let mut miss_indices: Vec<usize> = Vec::new();
                        for (i, e) in files.iter_mut().enumerate() {
                            if let Some((sz, mt, ct, alloc)) =
                                crate::mft_read::lookup_meta(&meta_map, e.file_id)
                            {
                                e.size = sz;
                                e.allocated = alloc;
                                e.mtime = mt;
                                e.ctime = ct;
                                hit += 1;
                            } else {
                                miss_indices.push(i);
                            }
                        }
                        // 目录也需要回填 mtime/ctime
                        for e in dirs.iter_mut() {
                            if let Some((_sz, mt, ct, _alloc)) =
                                crate::mft_read::lookup_meta(&meta_map, e.file_id)
                            {
                                e.mtime = mt;
                                e.ctime = ct;
                            }
                        }
                        findx2_core::progress!(
                            "MFT 直读元数据命中率：{}/{} ({}%)，未命中 {} 条走 OpenFileById 兜底",
                            hit,
                            files.len(),
                            hit * 100 / files.len().max(1),
                            miss_indices.len(),
                        );
                        if !miss_indices.is_empty() {
                            fill_files_metadata_open_by_indices(&path, &mut files, &miss_indices);
                        }
                    }
                    Err(e) => {
                        // MFT 直读失败时回退到 NtQueryDirectoryFile + OpenFileById
                        findx2_core::progress!(
                            "MFT 直读失败（{e}），回退到 NtQueryDirectoryFile + OpenFileById …",
                        );
                        backfill_via_dir_query_and_open_by_id(&path, &mut files, &dirs);
                    }
                }
            }
        }

        // 历史：上一轮怀疑 FSCTL_ENUM_USN_DATA 漏 OneDrive Cloud Files (CFAPI, tag 0x9000601a)
        // 子项，给每个 reparse 目录都用 WalkDir 二扫了一遍。实测 3 个卷共 ~3.4 万个 reparse 目录、
        // 全部「新增 0」，但额外吃了 230+ 秒建库时间——它们其实早被 USN ENUM 当作普通 NTFS 条目
        // 扫到了。默认关闭；只有用户显式 `FINDX2_REPARSE_WALK=1` 才执行（用于异常诊断）。
        if std::env::var("FINDX2_REPARSE_WALK").as_deref() == Ok("1") {
            supplement_reparse_subtrees(root, &mut files, &mut dirs, fast);
        }

        Ok((files, dirs))
    }

    /// 卷根伪目录注入（ENUM 通常不吐出根记录；extent 路径 record 5 名 "." 被跳过，同理）。
    /// 若 dirs 里已有该 FRN 则不动；否则压入空名根，保证根下文件的 parent_id 能挂上。
    fn ensure_root_dir_entry(root: &str, dirs: &mut Vec<RawEntry>) {
        // FSCTL_ENUM_USN_DATA 通常**不**把「卷根目录」本身作为一条记录吐出；若 dirs 里没有
        // 这条，则 `C:\` 根下文件的 `parent_id` 在 `index.rs::build_from_raw` 里对不上
        // `dir_index_build`，会被 `unwrap_or(0)` 挂到错误的 dir_idx，路径变成
        // `\其它目录\…`，甚至搜不到根下文件。
        //
        // 注意：NTFS 的 FileReferenceNumber 是「MFT 记录号 + 序列号」等拼成的完整 64 位值，
        // USN 里的 parent_id 也是这个完整值，**绝不是**裸常量 5。必须用与 walk 回退相同
        // 的方式打开 `X:\` 取 `BY_HANDLE_FILE_INFORMATION` 里的真实 FRN，才能与枚举一致。
        let root_folder = volume_to_folder_root(root);
        if let Some(root_frn) = file_id_from_path(Path::new(&root_folder)) {
            if !dirs.iter().any(|d| d.file_id == root_frn) {
                // 根必须是 dirs[0]：parent_id==0 的哨兵只有指向 dirs[0] 才是自父根。
                // 追加到末尾会挂到别的目录下，多卷合并后 C:\ 混入 E: 数据。
                dirs.insert(0, RawEntry {
                    file_id: root_frn,
                    file_id_128: None,
                    parent_id: 0,
                    name: String::new(),
                    size: 0,
allocated: 0,
                    mtime: 0,
                    ctime: 0,
                    attrs: 0x10,
                    is_dir: true,
                });
                findx2_core::progress!(
                    "索引：补注入卷根伪目录（FRN={:#018x}），用于挂载根下文件。",
                    root_frn
                );
            }
        }
    }

    /// MFT 直读失败时的回退：NtQueryDirectoryFile（逐目录）+ OpenFileById（逐文件）
    fn backfill_via_dir_query_and_open_by_id(
        path: &str,
        files: &mut Vec<RawEntry>,
        dirs: &[RawEntry],
    ) {
        let mut parent_has_file: std::collections::HashSet<u64> =
            std::collections::HashSet::with_capacity(files.len());
        for f in files.iter() {
            parent_has_file.insert(f.parent_id);
        }
        let mut dir_list: Vec<(u64, Option<[u8; 16]>)> = dirs
            .iter()
            .filter(|d| parent_has_file.contains(&d.file_id))
            .map(|d| (d.file_id, d.file_id_128))
            .collect();
        dir_list.sort_unstable_by_key(|(frn, _)| *frn);
        findx2_core::progress!(
            "NtQueryDirectoryFile 回退：批量扫描 {} 个目录（已按 FRN 排序）…",
            dir_list.len(),
        );
        let dir_meta = crate::nt_dir_query::fetch_dir_meta_batched(path, &dir_list, None, None);
        let mut by_frn: std::collections::HashMap<u64, (u64, u64, u64, u64)> =
            std::collections::HashMap::with_capacity(dir_meta.len());
        for (frn, sz, mt, ct, alloc) in dir_meta {
            by_frn.insert(frn, (sz, mt, ct, alloc));
        }
        let mut hit = 0usize;
        let mut miss_indices: Vec<usize> = Vec::new();
        for (i, e) in files.iter_mut().enumerate() {
            if let Some(&(sz, mt, ct, alloc)) = by_frn.get(&e.file_id) {
                e.size = sz;
                e.allocated = alloc;
                e.mtime = mt;
                e.ctime = ct;
                hit += 1;
            } else {
                miss_indices.push(i);
            }
        }
        findx2_core::progress!(
            "NtQueryDirectoryFile 命中率：{}/{} ({}%)，未命中 {} 条走 OpenFileById 兜底",
            hit,
            files.len(),
            hit * 100 / files.len().max(1),
            miss_indices.len(),
        );
        if !miss_indices.is_empty() {
            fill_files_metadata_open_by_indices(path, files, &miss_indices);
        }
    }

    fn volume_drive_letter(root: &str) -> Option<u8> {
        let s = root.trim();
        let c = s.chars().next()?;
        if c.is_ascii_alphabetic() {
            Some(c.to_ascii_uppercase() as u8)
        } else {
            None
        }
    }

    /// 对给定下标的**文件**条目执行 `OpenFileById` 批量回填 size/mtime/ctime。
    /// 仅做"raw -> raw 字段写回"的薄包装，真正的池化逻辑在 `metadata_fill::fill_metadata_by_id_pooled`。
    fn fill_files_metadata_open_by_indices(
        volume_device_path: &str,
        files: &mut Vec<RawEntry>,
        indices: &[usize],
    ) {
        if indices.is_empty() {
            return;
        }
        let file_ids: Vec<u64> = files.iter().map(|e| e.file_id).collect();
        let file_id_128s: Vec<Option<[u8; 16]>> = files.iter().map(|e| e.file_id_128).collect();
        let updates = crate::metadata_fill::fill_metadata_by_id_pooled(
            volume_device_path,
            &file_ids,
            &file_id_128s,
            indices,
            None,
            None,
        );
        for (idx, sz, mt, ct) in updates {
            if let Some(e) = files.get_mut(idx) {
                e.size = sz;
                e.mtime = mt;
                e.ctime = ct;
            }
        }
    }

    /// `input_payload`: MFT_ENUM_DATA_V0 / V1 实例，只序列化 `input_len` 字节（二者布局兼容续传时的前 8 字节 FRN）
    fn enum_usn_data_loop<T: Copy>(
        h: windows::Win32::Foundation::HANDLE,
        mut input: T,
        input_len: u32,
        stage: &'static str,
        buf_size: usize,
        start_frn: u64,
    ) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>, bool)> {
        // 起始 FRN（两种输入结构前 8 字节均为 StartFileReferenceNumber）。
        // P1-0 extent 补尾用：从缺口 FRN 开始枚举，避免全量重扫。
        {
            let p = (&mut input as *mut T) as *mut u64;
            unsafe {
                *p = start_frn;
            }
        }
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut had_enum_batch = false;
        let mut buf = vec![0u8; buf_size.max(64 * 1024)];
        let mut batch_idx: u64 = 0;

        loop {
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    h,
                    FSCTL_ENUM_USN_DATA,
                    Some((&input as *const T) as *const _),
                    input_len,
                    Some(buf.as_mut_ptr() as *mut _),
                    buf.len() as u32,
                    Some(&mut returned),
                    None,
                )
            };
            if let Err(e) = ok {
                if e.code() == ERROR_HANDLE_EOF.to_hresult() {
                    break;
                }
                return Err(findx2_core::Error::Platform(format!(
                    "DeviceIoControl(FSCTL_ENUM_USN_DATA): {e}"
                )));
            }
            if returned < 8 {
                break;
            }
            had_enum_batch = true;
            batch_idx += 1;
            let slice = &buf[..returned as usize];
            let next_start = u64::from_le_bytes(slice[0..8].try_into().unwrap());
            let mut off = 8usize;
            let mut recs_this_batch = 0u64;
            while off + 8 <= slice.len() {
                let record_len =
                    u32::from_le_bytes(slice[off..off + 4].try_into().unwrap()) as usize;
                if record_len < 8 || off + record_len > slice.len() {
                    break;
                }
                let rec = &slice[off..off + record_len];
                off += record_len;

                let Some((file_id, parent_id, file_attr, name_len, name_off, file_id_128, ts)) =
                    parse_enum_usn_record(rec)
                else {
                    continue;
                };
                if name_off + name_len > rec.len() {
                    continue;
                }
                let wide = u16_slice(&rec[name_off..name_off + name_len]);
                let name = OsString::from_wide(wide).to_string_lossy().into_owned();
                if name == "." || name == ".." {
                    continue;
                }
                let is_dir = (file_attr & 0x10) != 0;
                // 保留完整 32 位 file_attr：高位含 FILE_ATTRIBUTE_REPARSE_POINT (0x400) 等，
                // 后续补抓 OneDrive cloud reparse 子树时需要识别。
                // mtime/ctime 先填 USN TimeStamp（近似值、零 IO）；后续 full-stat / service 后台
                // 回填时会被真 STANDARD_INFORMATION 覆盖。fast 模式下这就是最终值，用户搜索已可按时间排序/过滤。
                let entry = RawEntry {
                    file_id,
                    file_id_128,
                    parent_id,
                    name,
                    size: 0,
allocated: 0,
                    mtime: ts,
                    ctime: ts,
                    attrs: file_attr,
                    is_dir,
                };
                if is_dir {
                    dirs.push(entry);
                } else {
                    files.push(entry);
                }
                recs_this_batch += 1;
            }

            // 实时进度：让 GUI 的 indexing.json ticker 能读到当前累计条数。
            // batch 级累加（每批 ~几万条）开销忽略不计，比每条记录递增便宜得多。
            if recs_this_batch > 0 {
                SCAN_LIVE_ENTRIES.fetch_add(recs_this_batch, std::sync::atomic::Ordering::Relaxed);
            }

            if batch_idx % MFT_PROGRESS_EVERY_BATCHES == 0 {
                findx2_core::progress!(
                    "MFT 枚举 [{stage}]：ioctl 批次 {}，本批记录 {}，累计 文件 {} 目录 {} …",
                    batch_idx,
                    recs_this_batch,
                    files.len(),
                    dirs.len()
                );
            }

            if next_start == 0 {
                break;
            }
            // 两种输入结构前 8 字节均为 StartFileReferenceNumber
            let p = (&mut input as *mut T) as *mut u64;
            unsafe {
                *p = next_start;
            }
        }

        Ok((files, dirs, had_enum_batch))
    }

    /// FSCTL 不可用或 FAT/exFAT 卷的目录遍历回退。
    ///
    /// `path_identity=true` 用于没有可靠 FRN/`OpenFileById` 语义的文件系统：
    /// 直接采用 `symlink_metadata` 的大小与 FILETIME，并用规范化完整路径的稳定
    /// 64 位哈希构造 `file_id/parent_id`。NTFS 罕见回退仍保留旧的 FRN + 批量回填路径。
    fn scan_volume_walk_fallback(
        root: &str,
        fast: bool,
        path_identity: bool,
    ) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        let root_path = volume_to_folder_root(root);
        findx2_core::progress!(
            "索引方式：目录遍历（{}）根目录: {}",
            if path_identity {
                "FAT/exFAT 或路径身份卷"
            } else {
                "MFT 无数据时的回退，较慢"
            },
            root_path
        );
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        // 与 USN 路径对齐：先把卷根目录本身入 dirs（WalkDir 第一项的 file_name() 为 None
        // 会被后面的空名过滤跳过，需要在循环外手动补一条），否则根下文件的 parent_id
        // 在 index.rs 的 dir_index 里找不到，会被错误归到 dir_idx=0。
        let root_id = if path_identity {
            stable_path_id(Path::new(&root_path))
        } else {
            file_id_from_path(Path::new(&root_path)).unwrap_or(0)
        };
        let root_meta = std::fs::symlink_metadata(&root_path).ok();
        dirs.push(RawEntry {
                file_id: root_id,
                file_id_128: None,
                parent_id: 0,
                name: String::new(),
                size: 0,
                allocated: 0,
                mtime: root_meta.as_ref().map(|m| m.last_write_time()).unwrap_or(0),
                ctime: root_meta.as_ref().map(|m| m.creation_time()).unwrap_or(0),
                attrs: root_meta
                    .as_ref()
                    .map(|m| m.file_attributes())
                    .filter(|a| *a != 0)
                    .unwrap_or(0x10),
                is_dir: true,
            });
        let mut walked: usize = 0;
        let mut live_since_tick: u64 = 0;
        for ent in WalkDir::new(&root_path)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = ent.path();
            let is_dir = ent.file_type().is_dir();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            // 单个文件无权限或在枚举期间消失时跳过该项，不能让整个可移动卷失败。
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                continue;
            };
            let parent_path = path.parent().unwrap_or(Path::new(&root_path));
            let (fid, parent_id) = if path_identity {
                (stable_path_id(path), stable_path_id(parent_path))
            } else {
                let Some(fid) = file_id_from_path(path) else {
                    continue;
                };
                (fid, file_id_from_path(parent_path).unwrap_or(0))
            };
            let attr = if meta.file_attributes() != 0 {
                meta.file_attributes()
            } else if is_dir {
                0x10
            } else {
                0
            };
            let entry = RawEntry {
                file_id: fid,
                file_id_128: None,
                parent_id,
                name,
                size: meta.len(),
                allocated: 0,
                mtime: meta.last_write_time(),
                ctime: meta.creation_time(),
                attrs: attr,
                is_dir,
            };
            if is_dir {
                dirs.push(entry);
            } else {
                files.push(entry);
            }
            walked += 1;
            live_since_tick += 1;
            if live_since_tick >= 4096 {
                SCAN_LIVE_ENTRIES
                    .fetch_add(live_since_tick, std::sync::atomic::Ordering::Relaxed);
                live_since_tick = 0;
            }
            if walked % WALK_PROGRESS_EVERY == 0 {
                findx2_core::progress!(
                    "目录遍历：已处理 {} 项，当前 文件 {} 目录 {} …",
                    walked,
                    files.len(),
                    dirs.len()
                );
            }
        }
        if live_since_tick > 0 {
            SCAN_LIVE_ENTRIES.fetch_add(live_since_tick, std::sync::atomic::Ordering::Relaxed);
        }
        findx2_core::progress!(
            "目录遍历完成：共 {} 项，文件 {} 目录 {}。",
            walked,
            files.len(),
            dirs.len()
        );
        if files.is_empty() && dirs.len() <= 1 {
            return Err(findx2_core::Error::Platform(
                "目录遍历未得到条目：请确认卷已就绪、路径可访问；NTFS 卷还可尝试管理员运行。"
                    .into(),
            ));
        }
        if path_identity {
            // 元数据直接来自目录枚举，不需要 OpenFileById，也不能按 NTFS FRN 回填。
            return Ok((files, dirs));
        }
        if fast {
            // walk_fallback 是 MFT 不可用时（极少见）的兜底，这里本来就没拿到 USN TimeStamp，
            // 只能清零交给 backfill。
            for e in files.iter_mut() {
                e.size = 0;
                e.mtime = 0;
                e.ctime = 0;
            }
            for e in dirs.iter_mut() {
                e.mtime = 0;
                e.ctime = 0;
            }
            return Ok((files, dirs));
        }

        // 目录遍历回退场景下的 full-stat：所有文件直接走 OpenFileById 池化回填。
        // （历史上还会先尝试顺序读 $MFT，已确认用户态 ACCESS_DENIED，删之。）
        let vol_path = volume_path(root);
        let all_indices: Vec<usize> = (0..files.len()).collect();
        if !all_indices.is_empty() {
            findx2_core::progress!(
                "目录遍历回退：OpenFileById 全量回填 {} 个文件 …",
                all_indices.len()
            );
            fill_files_metadata_open_by_indices(&vol_path, &mut files, &all_indices);
        }
        Ok((files, dirs))
    }

    /// 对大小写不敏感的 Windows 路径做稳定 64 位 FNV-1a 哈希。
    ///
    /// 仅用于无 FRN 的 FAT/exFAT 卷；同一完整路径在多次扫描间得到同一 ID，
    /// 父子关系由父路径哈希重建。重命名/移动会产生新 ID，这是无 USN 卷的已知边界。
    fn stable_path_id(path: &Path) -> u64 {
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;
        let mut hash = OFFSET;
        for unit in path.as_os_str().encode_wide() {
            let unit = if unit < 128 {
                (unit as u8).to_ascii_uppercase() as u16
            } else {
                unit
            };
            hash ^= unit as u64;
            hash = hash.wrapping_mul(PRIME);
        }
        // 0 保留给“无父节点”，与 USN/FRN 路径中的 parent_id=0 语义对齐。
        if hash == 0 { u64::MAX } else { hash }
    }

    fn volume_to_folder_root(vol: &str) -> String {
        let v = vol.trim().trim_end_matches('\\');
        if v.len() == 1
            && v.chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
        {
            format!("{}:\\", v.to_ascii_uppercase())
        } else if v.len() >= 2 && v.as_bytes()[1] == b':' {
            format!("{}\\", v.trim_end_matches('\\'))
        } else {
            format!("{}\\", v)
        }
    }

    fn file_id_from_path(path: &Path) -> Option<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()?;
        if h.is_invalid() {
            let _ = unsafe { CloseHandle(h) };
            return None;
        }
        let mut bh = BY_HANDLE_FILE_INFORMATION::default();
        let r = unsafe { GetFileInformationByHandle(h, &mut bh) };
        let _ = unsafe { CloseHandle(h) };
        if r.is_err() {
            return None;
        }
        Some(((bh.nFileIndexHigh as u64) << 32) | bh.nFileIndexLow as u64)
    }

    /// 对所有 reparse point 目录用 WalkDir 补抓子树，弥补 FSCTL_ENUM_USN_DATA 漏掉的
    /// OneDrive Cloud Files 占位项。仅采集与本卷同盘符的子项，避免 junction 跨卷重复。
    fn supplement_reparse_subtrees(
        volume_root: &str,
        files: &mut Vec<RawEntry>,
        dirs: &mut Vec<RawEntry>,
        fast: bool,
    ) {
        let reparse_dirs: Vec<(u64, Option<[u8; 16]>)> = dirs
            .iter()
            .filter(|d| (d.attrs & 0x400) != 0)
            .map(|d| (d.file_id, d.file_id_128))
            .collect();
        if reparse_dirs.is_empty() {
            return;
        }
        findx2_core::progress!(
            "reparse 子树补抓：发现 {} 个 reparse 目录（含 OneDrive 云占位等），开始 WalkDir 扫描 …",
            reparse_dirs.len()
        );

        let mut known: HashSet<u64> = files
            .iter()
            .map(|f| f.file_id)
            .chain(dirs.iter().map(|d| d.file_id))
            .collect();

        let vol_path_dev = volume_path(volume_root);
        let wide_vol: Vec<u16> = vol_path_dev.encode_utf16().chain(Some(0)).collect();
        let vol_h_res = unsafe {
            CreateFileW(
                PCWSTR(wide_vol.as_ptr()),
                0, // 仅 metadata：不要 GENERIC_READ，避免 WalkDir 期间 share 冲突
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        let vol_h = match vol_h_res {
            Ok(h) if !h.is_invalid() => h,
            _ => {
                findx2_core::progress!("reparse 子树补抓：打开卷句柄失败，跳过。");
                return;
            }
        };

        let drive_letter = volume_drive_letter(volume_root)
            .map(|b| b as char)
            .unwrap_or('?')
            .to_ascii_uppercase();

        let mut scanned_dirs = 0u64;
        let mut added_files = 0u64;
        let mut added_dirs = 0u64;

        for (frn, id128) in reparse_dirs {
            let Some(reparse_path) = (unsafe { resolve_path_by_id(vol_h, frn, id128) }) else {
                continue;
            };
            // 路径必须以本卷盘符开头，且不是卷根本身（卷根 reparse 没意义）
            let s = reparse_path.to_string_lossy();
            let bytes = s.as_bytes();
            if bytes.len() < 3
                || (bytes[0].to_ascii_uppercase() != drive_letter as u8)
                || bytes[1] != b':'
            {
                continue;
            }
            scanned_dirs += 1;

            for ent in WalkDir::new(&reparse_path)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                let path = ent.path();
                if path == reparse_path.as_path() {
                    continue;
                }
                let is_dir = ent.file_type().is_dir();
                let name = match path.file_name().and_then(|s| s.to_str()) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => continue,
                };
                let Some((file_id, parent_id, attr_u32, size, mtime, ctime)) =
                    open_file_info_by_path(path)
                else {
                    continue;
                };
                if !known.insert(file_id) {
                    continue;
                }
                let entry = RawEntry {
                    file_id,
                    file_id_128: None,
                    parent_id,
                    name,
                    size: if fast { 0 } else { size },
allocated: 0,
                    mtime: if fast { 0 } else { mtime },
                    ctime: if fast { 0 } else { ctime },
                    attrs: attr_u32,
                    is_dir,
                };
                if is_dir {
                    dirs.push(entry);
                    added_dirs += 1;
                } else {
                    files.push(entry);
                    added_files += 1;
                }
            }
        }
        let _ = unsafe { CloseHandle(vol_h) };
        findx2_core::progress!(
            "reparse 子树补抓完成：扫描 {} 个目录，新增 文件 {} 目录 {}。",
            scanned_dirs,
            added_files,
            added_dirs
        );
    }

    /// 用 OpenFileById 打开 reparse 节点本体（不跟随），再 GetFinalPathNameByHandleW 拿绝对路径。
    unsafe fn resolve_path_by_id(
        vol: HANDLE,
        frn: u64,
        id128: Option<[u8; 16]>,
    ) -> Option<PathBuf> {
        let mut desc = FILE_ID_DESCRIPTOR::default();
        desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
        desc.Type = FileIdType;
        desc.Anonymous.FileId = frn as i64;
        let h = match OpenFileById(
            vol,
            &desc,
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        ) {
            Ok(h) if !h.is_invalid() => h,
            _ => {
                let id128 = id128?;
                let mut d2 = FILE_ID_DESCRIPTOR::default();
                d2.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
                d2.Type = ExtendedFileIdType;
                d2.Anonymous.ExtendedFileId = FILE_ID_128 { Identifier: id128 };
                let h2 = OpenFileById(
                    vol,
                    &d2,
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                )
                .ok()?;
                if h2.is_invalid() {
                    return None;
                }
                h2
            }
        };
        let mut buf = [0u16; 1024];
        let n = GetFinalPathNameByHandleW(h, &mut buf, FILE_NAME_NORMALIZED);
        let _ = CloseHandle(h);
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        let mut s: String = OsString::from_wide(&buf[..n as usize])
            .to_string_lossy()
            .into_owned();
        // 去掉前缀 \\?\ ；保留 UNC 路径不动
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            if !stripped.starts_with("UNC\\") {
                s = stripped.to_string();
            }
        }
        Some(PathBuf::from(s))
    }

    /// 跟随 reparse 打开路径上的实际文件 / 占位文件，拿 (FRN, parent FRN, attrs, size, mtime, ctime)。
    fn open_file_info_by_path(path: &Path) -> Option<(u64, u64, u32, u64, u64, u64)> {
        use windows::Win32::Foundation::FILETIME;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // 不带 OPEN_REPARSE_POINT：让 OneDrive 占位以"目标"形式打开（仅读 attrs，不会触发 hydration）
        let h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()?;
        if h.is_invalid() {
            let _ = unsafe { CloseHandle(h) };
            return None;
        }
        let mut bh = BY_HANDLE_FILE_INFORMATION::default();
        let r = unsafe { GetFileInformationByHandle(h, &mut bh) };
        let _ = unsafe { CloseHandle(h) };
        if r.is_err() {
            return None;
        }
        let frn = ((bh.nFileIndexHigh as u64) << 32) | bh.nFileIndexLow as u64;
        let parent = path.parent().and_then(file_id_from_path).unwrap_or(0);
        let size = ((bh.nFileSizeHigh as u64) << 32) | bh.nFileSizeLow as u64;
        let to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        Some((
            frn,
            parent,
            bh.dwFileAttributes,
            size,
            to_u64(bh.ftLastWriteTime),
            to_u64(bh.ftCreationTime),
        ))
    }

    fn volume_path(volume: &str) -> String {
        let v = volume.trim().trim_end_matches('\\');
        if v.len() == 1
            && v.chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
        {
            format!(r"\\.\{}:", v.to_ascii_uppercase())
        } else if v.ends_with(':') && v.len() == 2 {
            format!(r"\\.\{}", v.to_ascii_uppercase())
        } else if v.starts_with(r"\\.\") {
            v.to_string()
        } else {
            format!(r"\\.\{}", v)
        }
    }

    fn u16_slice(bytes: &[u8]) -> &[u16] {
        let len = bytes.len() / 2;
        unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, len) }
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
use findx2_core::{Error, RawEntry, Result, VolumeScanner, WatchCursor};

#[cfg(not(windows))]
pub static SCAN_LIVE_ENTRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(windows))]
pub struct MftScanner;

#[cfg(not(windows))]
impl VolumeScanner for MftScanner {
    fn scan_into(
        &self,
        _volume: &str,
        _out: &mut dyn FnMut(RawEntry) -> Result<()>,
    ) -> Result<WatchCursor> {
        Err(Error::Platform("findx2-windows 仅在 Windows 上可用".into()))
    }
}

#[cfg(not(windows))]
pub fn scan_volume(_root: &str) -> Result<(Vec<RawEntry>, Vec<RawEntry>)> {
    Err(Error::Platform("findx2-windows 仅在 Windows 上可用".into()))
}

#[cfg(not(windows))]
pub fn scan_volume_fast(_root: &str) -> Result<(Vec<RawEntry>, Vec<RawEntry>)> {
    Err(Error::Platform("findx2-windows 仅在 Windows 上可用".into()))
}

#[cfg(not(windows))]
pub fn scan_volume_from_frn(
    _root: &str,
    _start_frn: u64,
) -> Result<(Vec<RawEntry>, Vec<RawEntry>)> {
    Err(Error::Platform("findx2-windows 仅在 Windows 上可用".into()))
}
