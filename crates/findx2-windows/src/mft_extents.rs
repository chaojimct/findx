//! `$MFT` extent 直读全量扫描（P1-0 生产切流）。
//!
//! 路径：`OpenFileById(FRN=0)` 打开 `$MFT` → `FSCTL_GET_RETRIEVAL_POINTERS` 拿权威
//! extent 表 → 按 extent 顺序 raw 读 → rayon 按记录并行解析 → `(files, dirs)`。
//! 自带完整元数据（size/mtime/ctime），成功后无需任何 backfill。
//!
//! 打开失败（非 SYSTEM 上下文）即返回 `Err`，调用方走现有 ENUM 路径，零行为变化。

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStringExt;

    use findx2_core::{progress, RawEntry};
    use rayon::prelude::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdType, OpenFileById, ReadFile, SetFilePointerEx,
        OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_VOLUME_DATA_BUFFER,
        STARTING_VCN_INPUT_BUFFER,
    };

    const READ_BUF_SIZE: usize = 64 * 1024 * 1024;
    const MIN_RECORD_SIZE: usize = 512;
    const MAX_RECORD_SIZE: usize = 4096;

    fn volume_path(volume: &str) -> String {
        let v = volume.trim().trim_end_matches(['\\', ':']);
        if v.len() == 1 && v.chars().all(|c| c.is_ascii_alphabetic()) {
            format!(r"\\.\{}:", v.to_ascii_uppercase())
        } else {
            format!(r"\\.\{}", v.trim_start_matches(r"\\.\"))
        }
    }

    fn open_volume(volume: &str) -> findx2_core::Result<HANDLE> {
        let path = volume_path(volume);
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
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
        };
        match h {
            Ok(handle) if !handle.is_invalid() => Ok(handle),
            _ => Err(findx2_core::Error::Platform(format!(
                "extent 扫描：无法打开卷 {path}"
            ))),
        }
    }

    /// 打开 `$MFT` 本体。按顺序尝试：
    /// 1) 路径打开 `\\.\X:\$MFT`（备份软件路线，需 BACKUP_SEMANTICS）；
    /// 2) `OpenFileById(FRN=0)`（与 open_by_id.rs 工作调用同 flags）。
    /// 用户态（哪怕提权）大概率全灭——这是 Listary 跑 SYSTEM service 的原因。
    fn open_mft(vol_h: HANDLE, volume: &str) -> findx2_core::Result<HANDLE> {
        // -- 路径 1：备份软件路线
        let v = volume.trim().trim_end_matches(['\\', ':']);
        let drive = if v.len() == 1 && v.chars().all(|c| c.is_ascii_alphabetic()) {
            format!("{}\\", v.to_ascii_uppercase())
        } else {
            format!("{}\\", v.trim_start_matches(r"\\.\"))
        };
        let p: Vec<u16> = format!(r"\\.\{drive}$MFT")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let r = unsafe {
            CreateFileW(
                PCWSTR(p.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        match r {
            Ok(h) if !h.is_invalid() => {
                progress!("$MFT 打开成功（路径 $MFT + BACKUP_SEMANTICS）");
                return Ok(h);
            }
            Ok(h) => {
                let _ = unsafe { CloseHandle(h) };
            }
            Err(e) => {
                progress!(
                    "$MFT 路径打开失败（{e} {:#x}），试 OpenFileById(FRN=0)…",
                    e.code().0 as u32
                );
            }
        }
        // -- 路径 2：按 ID 打开
        let mut desc = FILE_ID_DESCRIPTOR::default();
        desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
        desc.Type = FileIdType;
        // Anonymous union：FileId = 0（MFT 自身）
        desc.Anonymous.FileId = 0;
        let r = unsafe {
            OpenFileById(
                vol_h,
                &desc,
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                // 与 open_by_id.rs 的工作调用完全一致：BACKUP_SEMANTICS + OPEN_REPARSE_POINT。
                // 之前用 FILE_ATTRIBUTE_NORMAL 会报 0x57（ERROR_INVALID_PARAMETER）。
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        match r {
            Ok(h) if !h.is_invalid() => Ok(h),
            Ok(_) => Err(findx2_core::Error::Platform(
                "$MFT 打开返回无效句柄".to_string(),
            )),
            Err(e) => Err(findx2_core::Error::Platform(format!(
                "$MFT 打开失败（需要 SYSTEM service 上下文）：{e} code={:#x}",
                e.code().0 as u32
            ))),
        }
    }

    /// 用 RETRIEVAL_POINTERS 拿全 extent 表 → `Vec<(start_vcn, lcn, len_clusters)>`，按 vcn 排序。
    fn retrieval_extents(mft_h: HANDLE) -> findx2_core::Result<Vec<(u64, u64, u64)>> {
        let mut extents: Vec<(u64, u64, u64)> = Vec::new();
        let mut start_vcn: i64 = 0;
        let mut ext_buf: Vec<u8> = vec![0u8; 1024 * 1024];
        loop {
            let input = STARTING_VCN_INPUT_BUFFER {
                StartingVcn: start_vcn,
            };
            let mut returned: u32 = 0;
            let r = unsafe {
                DeviceIoControl(
                    mft_h,
                    FSCTL_GET_RETRIEVAL_POINTERS,
                    Some(&input as *const _ as _),
                    size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                    Some(ext_buf.as_mut_ptr() as _),
                    ext_buf.len() as u32,
                    Some(&mut returned),
                    None,
                )
            };
            // ERROR_MORE_DATA (234) 也带回有效数据，照常解析后再续传。
            enum Step {
                Done,
                More,
            }
            let step = match &r {
                Ok(_) => Step::Done,
                Err(e) => {
                    let code = e.code().0 as u32;
                    if code == 234 || code == 0x8007_00EA {
                        Step::More
                    } else if code == 38 {
                        break;
                    } else {
                        return Err(findx2_core::Error::Platform(format!(
                            "FSCTL_GET_RETRIEVAL_POINTERS 失败: {e}"
                        )));
                    }
                }
            };
            if returned as usize <= 16 {
                if matches!(step, Step::Done) {
                    break;
                }
                // 有更多数据但本批为空：游标已推到末尾则结束，避免空转。
                break;
            }
            let extent_count = u32::from_le_bytes(ext_buf[0..4].try_into().unwrap()) as usize;
            if extent_count == 0 {
                break;
            }
            let mut prev_vcn = start_vcn;
            for i in 0..extent_count {
                let base = 16 + i * 16;
                if base + 16 > returned as usize {
                    break;
                }
                let next_vcn = i64::from_le_bytes(ext_buf[base..base + 8].try_into().unwrap());
                let lcn = i64::from_le_bytes(ext_buf[base + 8..base + 16].try_into().unwrap());
                let len = (next_vcn - prev_vcn).max(0) as u64;
                // LCN -1 = 稀疏洞：无处可读，跳过（VCN 照旧推进，序号映射不断）。
                if lcn >= 0 && len > 0 {
                    extents.push((prev_vcn.max(0) as u64, lcn as u64, len));
                }
                prev_vcn = next_vcn;
                start_vcn = next_vcn;
            }
            if matches!(step, Step::Done) {
                break;
            }
        }
        if extents.is_empty() {
            return Err(findx2_core::Error::Platform("extent 表为空".to_string()));
        }
        Ok(extents)
    }

    /// 从一条 MFT 记录提取完整 RawEntry（语义与 ENUM 路径对齐）。
    /// `ordinal` 为全局 MFT 记录号（VCN 推导），用于 corroboration。
    /// 返回 `None` 表示跳过（BAAD/未分配/seq0/无可用名/`.`/`..`）。
    fn parse_mft_record_full(record: &[u8], ordinal: u64) -> Option<RawEntry> {
        if record.len() < 48 || &record[0..4] != b"FILE" || ordinal == 0 {
            return None;
        }
        let seq = u16::from_le_bytes(record[16..18].try_into().ok()?);
        let flags = u16::from_le_bytes(record[22..24].try_into().ok()?);
        let header_no = u32::from_le_bytes(record[44..48].try_into().ok()?);
        // corroborated identity：沿用 mft_read.rs 的规则（seq!=0、在用、header==ordinal）。
        if seq == 0 || (flags & 1) == 0 || header_no != ordinal as u32 {
            return None;
        }
        let file_id = ((seq as u64) << 48) | ordinal;
        let first_attr = u16::from_le_bytes(record[0x14..0x16].try_into().ok()?) as usize;
        let rec_end = record.len();

        let mut size: u64 = 0;
        let mut mtime: u64 = 0;
        let mut ctime: u64 = 0;
        let mut attrs: u32 = 0;
        let mut found_si = false;
        // (parent_ref, name, namespace)
        let mut names: Vec<(u64, Vec<u16>, u8)> = Vec::new();

        let mut off = first_attr;
        while off + 8 <= rec_end {
            let atype = u32::from_le_bytes(record[off..off + 4].try_into().ok()?);
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(record[off + 4..off + 8].try_into().ok()?) as usize;
            if alen < 24 || off + alen > rec_end {
                break;
            }
            let non_res = record[off + 8];
            match atype {
                0x10 if non_res == 0 => {
                    let csize =
                        u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?) as usize;
                    let coff =
                        u16::from_le_bytes(record[off + 20..off + 22].try_into().ok()?) as usize;
                    if csize >= 48 && coff + 48 <= alen {
                        let base = off + coff;
                        // SI 布局：creation(0) modified(8) mft_modified(16) accessed(24) … attrs(32)
                        ctime = u64::from_le_bytes(record[base..base + 8].try_into().ok()?);
                        mtime = u64::from_le_bytes(record[base + 8..base + 16].try_into().ok()?);
                        attrs = u32::from_le_bytes(record[base + 32..base + 36].try_into().ok()?);
                        found_si = true;
                    }
                }
                0x30 if non_res == 0 => {
                    let csize =
                        u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?) as usize;
                    let coff =
                        u16::from_le_bytes(record[off + 20..off + 22].try_into().ok()?) as usize;
                    // $FILE_NAME 最小 66 字节（不含名）
                    if csize >= 66 && coff + 66 <= alen {
                        let base = off + coff;
                        let parent = u64::from_le_bytes(record[base..base + 8].try_into().ok()?);
                        let name_len = record[base + 64] as usize;
                        let ns = record[base + 65];
                        let end = base + 66 + name_len * 2;
                        if end <= off + alen && name_len > 0 && name_len <= 255 {
                            let mut w = Vec::with_capacity(name_len);
                            for i in 0..name_len {
                                w.push(u16::from_le_bytes(
                                    record[base + 66 + i * 2..base + 68 + i * 2].try_into().ok()?,
                                ));
                            }
                            names.push((parent, w, ns));
                        }
                    }
                }
                0x80 => {
                    // 未命名 $DATA：常驻取内容长，非驻留取 real size；具名流（ADS）忽略。
                    let name_len = record[off + 9] as usize;
                    if name_len == 0 {
                        if non_res == 0 {
                            let csize =
                                u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?)
                                    as u64;
                            size = csize;
                        } else if alen >= 0x38 {
                            // 非驻留头：real size 在 +0x30（与 mft_read.rs MftMeta 同源）
                            size =
                                u64::from_le_bytes(record[off + 0x30..off + 0x38].try_into().ok()?);
                        }
                    }
                }
                _ => {}
            }
            off += alen;
        }
        if !found_si || names.is_empty() {
            return None;
        }
        // Win32 可见名优先（1=Win32，3=Win32&DOS），回退其它；与 ENUM 的 NTFS 可见名对齐。
        names.sort_by_key(|&(_, _, ns)| match ns {
            1 | 3 => 0,
            _ => 1,
        });
        let (parent_id, wname, _) = names.into_iter().next()?;
        let name = OsString::from_wide(&wname).to_string_lossy().into_owned();
        if name == "." || name == ".." || name.is_empty() {
            return None;
        }
        let is_dir = (attrs & 0x10) != 0;
        Some(RawEntry {
            file_id,
            file_id_128: None,
            parent_id,
            // record 5（卷根，名 "."）已被上条过滤；根注入由调用方统一逻辑补回空名根。
            name,
            size: if is_dir { 0 } else { size },
            mtime,
            ctime,
            attrs,
            is_dir,
        })
    }

    /// windows-rs 错误 → 平台错误（`?` 不能直接转，缺 From 实现）。
    fn w2e(action: &'static str) -> impl FnOnce(windows::core::Error) -> findx2_core::Error {
        move |e| findx2_core::Error::Platform(format!("{action} 失败: {e}"))
    }

    /// 读 record 0 的 $DATA 头 end_vcn（覆盖自检用；纯扇区读，无需 $MFT 句柄）。
    /// 返回文件总 VCN 数 - 1。解析失败返回 Err（调用方跳过自检）。
    fn read_mft_data_end_vcn(vol_h: HANDLE, mft_offset: u64) -> findx2_core::Result<u64> {
        let mut rec = vec![0u8; 4096];
        unsafe {
            let mut new_pos: i64 = 0;
            SetFilePointerEx(vol_h, mft_offset as i64, Some(&mut new_pos), FILE_BEGIN)
                .map_err(w2e("end_vcn seek"))?;
            let mut got: u32 = 0;
            ReadFile(vol_h, Some(rec.as_mut_slice()), Some(&mut got), None)
                .map_err(w2e("end_vcn 读"))?;
        }
        if rec.len() < 48 || &rec[0..4] != b"FILE" {
            return Err(findx2_core::Error::Platform(
                "record 0 非 MFT 记录".to_string(),
            ));
        }
        let rec_size = u32::from_le_bytes(rec[0x1C..0x20].try_into().unwrap()) as usize;
        if !(MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&rec_size) {
            return Err(findx2_core::Error::Platform(
                "record 0 大小非法".to_string(),
            ));
        }
        let mut off = u16::from_le_bytes(rec[0x14..0x16].try_into().unwrap()) as usize;
        while off + 8 <= rec_size {
            let atype = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
            if alen < 24 || off + alen > rec_size {
                break;
            }
            // 未命名非驻留 $DATA：start_vcn(+16)/end_vcn(+24)。
            if atype == 0x80 && rec[off + 8] == 1 && rec[off + 9] == 0 {
                let end_vcn = u64::from_le_bytes(rec[off + 24..off + 32].try_into().unwrap());
                return Ok(end_vcn);
            }
            off += alen;
        }
        Err(findx2_core::Error::Platform(
            "$DATA end_vcn 未找到".to_string(),
        ))
    }

    /// extent 直读全量扫描。成功则自带完整元数据；任何失败返回 Err（调用方回退 ENUM）。
    ///
    /// 成功路径：OpenFileById(FRN=0) + RETRIEVAL_POINTERS（驱动权威 extent 表）。
    /// 失败路径：直接 Err → 调用方走全量 ENUM（现状）。record-0 runlist + ENUM 补尾
    /// 留作备用（bench 已验证 83%，见 T121），仅当 SYSTEM 下 OpenFileById 也失败时再接入
    /// （`scan_volume_from_frn` 已备好做补尾用）。
    /// 成功后做覆盖自检：$DATA 头 end_vcn vs extent 总和，不一致则告警（继续用权威表）。
    pub fn scan_volume_extents(
        root: &str,
    ) -> findx2_core::Result<(Vec<RawEntry>, Vec<RawEntry>)> {
        let vol_h = open_volume(root)?;
        // 卷信息：簇大小（VCN→字节换算）+ record size 探测 + MFT 起始偏移（覆盖自检用）。
        let (bytes_per_cluster, record_size, mft_offset) = unsafe {
            let mut buf = vec![0u8; size_of::<NTFS_VOLUME_DATA_BUFFER>() + 256];
            let mut ret: u32 = 0;
            let r = DeviceIoControl(
                vol_h,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some(buf.as_mut_ptr() as _),
                buf.len() as u32,
                Some(&mut ret),
                None,
            );
            if r.is_err() {
                let _ = CloseHandle(vol_h);
                return Err(findx2_core::Error::Platform(
                    "FSCTL_GET_NTFS_VOLUME_DATA 失败".to_string(),
                ));
            }
            let vd = &*(buf.as_ptr() as *const NTFS_VOLUME_DATA_BUFFER);
            let bps = vd.BytesPerCluster as u64;
            // record size 探测：读首个记录的 0x1C（与 bench 一致，钳制 512..4096）
            let probe_off = vd.MftStartLcn as u64 * bps;
            let mut new_pos: i64 = 0;
            SetFilePointerEx(vol_h, probe_off as i64, Some(&mut new_pos), FILE_BEGIN)
                .map_err(w2e("record_size 探测 seek"))?;
            let mut probe = vec![0u8; 4096];
            let mut got: u32 = 0;
            ReadFile(vol_h, Some(probe.as_mut_slice()), Some(&mut got), None)
                .map_err(w2e("record_size 探测读"))?;
            let rec_alloc = u32::from_le_bytes(probe[0x1C..0x20].try_into().unwrap()) as usize;
            let rs = if (MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&rec_alloc) {
                rec_alloc
            } else {
                1024
            };
            (bps, rs, probe_off)
        };

        let mft_h = open_mft(vol_h, root)?;
        let extents = retrieval_extents(mft_h)?;
        unsafe {
            let _ = CloseHandle(mft_h);
        }
        let total_bytes: u64 = extents.iter().map(|&(_, _, n)| n * bytes_per_cluster).sum();
        // 覆盖自检：读 record 0 的 $DATA 头 end_vcn，与 extent 总和对照。
        // 若权威表反而更短（理论上不应发生），告警但继续（RETRIEVAL 是驱动权威值）。
        match read_mft_data_end_vcn(vol_h, mft_offset) {
            Ok(end_vcn) => {
                let covered_clusters: u64 = extents.iter().map(|&(_, _, n)| n).sum();
                progress!(
                    "MFT extent 覆盖自检：extent 共 {} 簇，$DATA end_vcn={}（{}簇）。",
                    covered_clusters,
                    end_vcn,
                    end_vcn + 1
                );
                if covered_clusters + 1 < end_vcn + 1 {
                    progress!(
                        "警告：extent 覆盖少于 $DATA end_vcn（缺 {} 簇），可能漏记录；本次仍以权威表为准。",
                        (end_vcn + 1).saturating_sub(covered_clusters)
                    );
                }
            }
            Err(e) => {
                progress!("覆盖自检跳过（record 0 不可读：{e}），继续用权威表。");
            }
        }
        progress!(
            "MFT extent 直读：{} 个 extent，共 {}MB，record_size={} …",
            extents.len(),
            total_bytes / (1024 * 1024),
            record_size
        );

        let records_per_cluster = bytes_per_cluster as usize / record_size;
        let mut files: Vec<RawEntry> = Vec::new();
        let mut dirs: Vec<RawEntry> = Vec::new();

        for &(start_vcn, lcn, len_clusters) in &extents {
            let ext_offset = lcn * bytes_per_cluster;
            let mut remaining = len_clusters * bytes_per_cluster;
            unsafe {
                let mut new_pos: i64 = 0;
                SetFilePointerEx(vol_h, ext_offset as i64, Some(&mut new_pos), FILE_BEGIN)
                    .map_err(w2e("extent seek"))?;
            }
            // extent 内 VCN 起点 → 记录号起点（extent 即连续 VCN 段，序号精确）。
            let mut vcn = start_vcn;
            let mut buf = vec![0u8; READ_BUF_SIZE];
            while remaining > 0 {
                let to_read = std::cmp::min(buf.len() as u64, remaining) as usize;
                if to_read == 0 {
                    break;
                }
                if buf.len() != to_read {
                    buf.resize(to_read, 0);
                }
                let mut got: u32 = 0;
                unsafe {
                    ReadFile(vol_h, Some(buf.as_mut_slice()), Some(&mut got), None)
                        .map_err(w2e("extent 读"))?;
                }
                let got = got as usize;
                remaining -= got as u64;
                if got < record_size {
                    break;
                }
                let usable = got / record_size * record_size;
                let base_rec_no = vcn * records_per_cluster as u64;
                // 并行解析：纯函数，记录间无依赖。
                let mut parsed: Vec<RawEntry> = buf[..usable]
                    .par_chunks_exact(record_size)
                    .enumerate()
                    .filter_map(|(i, rec)| parse_mft_record_full(rec, base_rec_no + i as u64))
                    .collect();
                let n = parsed.len() as u64;
                for e in parsed.drain(..) {
                    if e.is_dir {
                        dirs.push(e);
                    } else {
                        files.push(e);
                    }
                }
                if n > 0 {
                    crate::SCAN_LIVE_ENTRIES.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                }
                vcn += (usable / record_size / records_per_cluster.max(1)) as u64;
                if got < to_read {
                    break;
                }
            }
        }

        unsafe {
            let _ = CloseHandle(vol_h);
        }
        progress!(
            "MFT extent 直读完成：文件 {}，目录 {}。",
            files.len(),
            dirs.len()
        );
        Ok((files, dirs))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 构造一条最小合法 MFT 记录：SI + 一个 $FILE_NAME + 未命名 $DATA（常驻）。
        fn synthetic_record(
            ordinal: u32,
            seq: u16,
            in_use: bool,
            name: &str,
            ns: u8,
            parent_frn: u64,
            is_dir: bool,
            size: u64,
        ) -> Vec<u8> {
            let mut b = vec![0u8; 1024];
            b[0..4].copy_from_slice(b"FILE");
            b[16..18].copy_from_slice(&seq.to_le_bytes());
            b[22..24].copy_from_slice(&(if in_use { 1u16 } else { 0u16 }).to_le_bytes());
            b[44..48].copy_from_slice(&ordinal.to_le_bytes());
            let mut off = 48usize;
            // 0x10 $STANDARD_INFORMATION（常驻，内容 48B）
            let wname: Vec<u16> = name.encode_utf16().collect();
            b[off..off + 4].copy_from_slice(&0x10u32.to_le_bytes());
            b[off + 4..off + 8].copy_from_slice(&96u32.to_le_bytes());
            b[off + 8] = 0;
            b[off + 9] = 0;
            b[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
            let c = off + 24;
            b[c..c + 8].copy_from_slice(&132_000_000_000_000_000u64.to_le_bytes()); // ctime
            b[c + 8..c + 16].copy_from_slice(&133_000_000_000_000_000u64.to_le_bytes()); // mtime
            b[c + 32..c + 36]
                .copy_from_slice(&(if is_dir { 0x10u32 } else { 0x20u32 }).to_le_bytes());
            // content_size 48 @ +16
            b[off + 16..off + 20].copy_from_slice(&48u32.to_le_bytes());
            off += 96;
            // 0x30 $FILE_NAME（常驻）
            b[off..off + 4].copy_from_slice(&0x30u32.to_le_bytes());
            b[off + 8] = 0;
            b[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
            let fc = off + 24;
            b[fc..fc + 8].copy_from_slice(&parent_frn.to_le_bytes());
            b[fc + 56..fc + 60].copy_from_slice(&0u32.to_le_bytes()); // flags（沿用 attrs 判定，不用它）
            b[fc + 64] = wname.len() as u8;
            b[fc + 65] = ns;
            for (i, w) in wname.iter().enumerate() {
                b[fc + 66 + i * 2..fc + 68 + i * 2].copy_from_slice(&w.to_le_bytes());
            }
            let fn_len = 24 + 66 + wname.len() * 2;
            b[off + 16..off + 20].copy_from_slice(&(fn_len as u32).to_le_bytes());
            b[off + 4..off + 8].copy_from_slice(&(fn_len as u32).to_le_bytes());
            off += fn_len;
            // 0x80 未命名 $DATA（常驻）
            b[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
            b[off + 8] = 0;
            b[off + 9] = 0; // 无名
            b[off + 20..off + 22].copy_from_slice(&24u16.to_le_bytes());
            b[off + 16..off + 20].copy_from_slice(&(size as u32).to_le_bytes());
            let dl = 24 + size as usize;
            b[off + 4..off + 8].copy_from_slice(&(dl as u32).to_le_bytes());
            off += dl;
            // 结束标记
            b[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            // first_attr @0x14
            b[0x14..0x16].copy_from_slice(&48u16.to_le_bytes());
            // record alloc size @0x1C
            b[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
            b
        }

        #[test]
        fn full_record_parses_all_fields() {
            let parent = ((7u64) << 48) | 30;
            let rec = synthetic_record(42, 7, true, "hello.txt", 1, parent, false, 100);
            let e = parse_mft_record_full(&rec, 42).expect("应解析");
            assert_eq!(e.file_id, ((7u64) << 48) | 42);
            assert_eq!(e.parent_id, parent);
            assert_eq!(e.name, "hello.txt");
            assert_eq!(e.size, 100);
            assert_eq!(e.mtime, 133_000_000_000_000_000);
            assert_eq!(e.ctime, 132_000_000_000_000_000);
            assert_eq!(e.attrs, 0x20);
            assert!(!e.is_dir);
            assert!(e.file_id_128.is_none());
        }

        #[test]
        fn win32_namespace_wins_over_dos() {
            // 同一记录两个 $FILE_NAME：DOS 短名 + Win32 长名，取 Win32。
            let mut rec = synthetic_record(43, 3, true, "HELLO~1.TXT", 2, 5, false, 10);
            // 在 $DATA 前插入第二个 $FILE_NAME（Win32 长名）
            // 简化：直接改第一条为 DOS，再追加 Win32 条（重建一条更稳）
            let _ = &mut rec;
            let mut rec2 = synthetic_record(43, 3, true, "longname.txt", 1, 5, false, 10);
            // 把 DOS 短名条拼到 Win32 条前面：构造含两条 $FILE_NAME 的记录
            let mut both = synthetic_record(43, 3, true, "HELLO~1.TXT", 2, 5, false, 10);
            // 找到第一条 FN 结束位置（SI(96) 之后）
            let fn1_end = 48 + 96;
            let fn1_len =
                u32::from_le_bytes(both[fn1_end + 4..fn1_end + 8].try_into().unwrap()) as usize;
            let mut extra = synthetic_record(44, 3, true, "longname.txt", 1, 5, false, 10);
            let x1 = 48 + 96;
            let xlen =
                u32::from_le_bytes(extra[x1 + 4..x1 + 8].try_into().unwrap()) as usize;
            let tail = both[fn1_end + fn1_len..].to_vec();
            let mut merged = both[..fn1_end + fn1_len].to_vec();
            merged.extend_from_slice(&extra[x1..x1 + xlen]);
            merged.extend_from_slice(&tail);
            merged.resize(1024, 0);
            let e = parse_mft_record_full(&merged, 43).expect("应解析");
            assert_eq!(e.name, "longname.txt");
            let _ = rec2;
        }

        #[test]
        fn dot_names_skipped_and_root_detectable() {
            let rec = synthetic_record(5, 9, true, ".", 3, 5, true, 0);
            assert!(parse_mft_record_full(&rec, 5).is_none());
            // 非根的 "." 同样跳过（与 ENUM 一致）
            let rec2 = synthetic_record(99, 2, true, ".", 3, 5, false, 0);
            assert!(parse_mft_record_full(&rec2, 99).is_none());
            let rec3 = synthetic_record(100, 2, true, "..", 3, 5, false, 0);
            assert!(parse_mft_record_full(&rec3, 100).is_none());
        }

        #[test]
        fn bad_magic_unused_zero_seq_rejected() {
            let mut rec = synthetic_record(42, 7, true, "a.txt", 1, 5, false, 1);
            assert!(parse_mft_record_full(&rec, 42).is_some());
            rec[0..4].copy_from_slice(b"BAAD");
            assert!(parse_mft_record_full(&rec, 42).is_none());
            let mut rec = synthetic_record(42, 7, true, "a.txt", 1, 5, false, 1);
            rec[22] = 0;
            assert!(parse_mft_record_full(&rec, 42).is_none());
            let mut rec = synthetic_record(42, 7, true, "a.txt", 1, 5, false, 1);
            rec[16] = 0;
            rec[17] = 0;
            assert!(parse_mft_record_full(&rec, 42).is_none());
            // header 记录号与 ordinal 不一致 → 拒绝（防旧 incarnation 串扰）
            let rec = synthetic_record(43, 7, true, "a.txt", 1, 5, false, 1);
            assert!(parse_mft_record_full(&rec, 42).is_none());
        }

        #[test]
        fn nonresident_data_uses_real_size_and_dirs_size_zero() {
            // 非驻留 $DATA：real size 在 +0x30
            let mut rec = synthetic_record(77, 4, true, "big.bin", 1, 5, false, 0);
            // 把 $DATA 改成非驻留：找到 0x80 attr
            let mut off = 48usize;
            loop {
                let at = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
                if at == 0x80 {
                    break;
                }
                let al = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
                off += al;
            }
            rec[off + 8] = 1; // non-resident
            // 扩展 attr 到 0x38+8，run_off 指向 +0x40，run：len=8簇
            rec[off + 32..off + 34].copy_from_slice(&0x40u16.to_le_bytes());
            rec[off + 0x40] = 0x11;
            rec[off + 0x41] = 0x08;
            rec[off + 0x42] = 0x05;
            rec[off + 0x30..off + 0x38].copy_from_slice(&999_999u64.to_le_bytes());
            rec[off + 4..off + 8].copy_from_slice(&0x50u32.to_le_bytes());
            let e = parse_mft_record_full(&rec, 77).expect("应解析");
            assert_eq!(e.size, 999_999);
            // 目录 size 恒 0（与 ENUM/full-stat 回填语义一致）
            let d = synthetic_record(78, 4, true, "mydir", 1, 5, true, 0);
            let de = parse_mft_record_full(&d, 78).expect("应解析");
            assert!(de.is_dir && de.size == 0 && de.attrs == 0x10);
        }
    }
}

pub use imp::*;
