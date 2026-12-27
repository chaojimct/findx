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
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, ReadFile, SetFilePointerEx,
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

    /// 在当前进程显式启用备份/恢复特权（UAC 提权默认不启用；SYSTEM 下默认启用但显式无害）。
    /// 返回是否成功启用（失败不致命，调用方按打开结果判定）。
    fn enable_backup_privilege() -> bool {
        use windows::Win32::Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
            TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .is_err()
            {
                return false;
            }
            let mut ok = true;
            for name in ["SeBackupPrivilege\0", "SeRestorePrivilege\0"] {
                let w: Vec<u16> = name.encode_utf16().collect();
                let mut luid = Default::default();
                if LookupPrivilegeValueW(None, PCWSTR(w.as_ptr()), &mut luid).is_err() {
                    ok = false;
                    continue;
                }
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                if AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_err() {
                    ok = false;
                }
            }
            let _ = CloseHandle(token);
            ok
        }
    }

    /// 打开 `$MFT` 本体（Listary 同款：`C:\X:\$MFT` 路径 + FILE_READ_ATTRIBUTES）。
    /// 禁区清单（实测）：
    /// - `\\.\C:\$MFT` 形式 → 0x03（命名空间根本无此路径）；
    /// - GENERIC_READ（任何 $MFT 路径）→ 0x5（拒绝访问）；
    /// - OpenFileById(FRN=0)（任何上下文，含 SYSTEM）→ 0x57（元文件保护）。
    /// 正确姿势（handle.exe 实证：Listary.exe 非提权进程直接握着两个 `C:\$MFT` 句柄）：
    /// `CreateFileW("C:\$MFT", FILE_READ_ATTRIBUTES, share-all, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)`，
    /// admin 上下文一次成功；非提权上下文由 SYSTEM 服务代开后 DuplicateHandle（P3-1 既定架构）。
    /// 由 volume（"C:" / "C" / "\\.\C:" / "\\.\C"）拼出 `X:\$MFT` 路径。
    /// 冒号必须保留：`C\$MFT`（无冒号）是盘符相对路径，CreateFileW 报 0x03。
    fn mft_path_for_volume(volume: &str) -> String {
        let v = volume.trim().trim_end_matches(['\\', '/']);
        let drive = if v.len() == 1 && v.chars().all(|c| c.is_ascii_alphabetic()) {
            v.to_ascii_uppercase()
        } else {
            let t = v.trim_start_matches("\\\\.\\");
            t.trim_end_matches(':').to_ascii_uppercase()
        };
        format!("{}:\\$MFT", drive)
    }

    fn open_mft(_vol_h: HANDLE, volume: &str) -> findx2_core::Result<HANDLE> {
        const BUILD_TAG: &str = "PATHOPENv3";
        // 教训（2026-11-25）：trim_end_matches(['\\', ':']) 吃掉盘符冒号，
        // 把 "\\.\C:" 变成 "C"，拼出 "C\$MFT"（相对路径）→ 0x03 PATH_NOT_FOUND。
        // 探针 PATH-BYTES 实证：必须 `C : \ $`（43 00 3a 00 5c 00 24）。
        let s = mft_path_for_volume(volume);
        let raw: Vec<u16> = {
            progress!("open_mft 路径=[{}] ({})", s, BUILD_TAG);
            s.encode_utf16().chain(Some(0)).collect()
        };
        let r = unsafe {
            CreateFileW(
                PCWSTR(raw.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        };
        match r {
            Ok(h) if !h.is_invalid() => {
                progress!("$MFT 打开成功（路径 + FILE_READ_ATTRIBUTES）");
                Ok(h)
            }
            Ok(h) => {
                let _ = unsafe { CloseHandle(h) };
                Err(findx2_core::Error::Platform(
                    "$MFT 打开返回无效句柄".to_string(),
                ))
            }
            Err(e) => Err(findx2_core::Error::Platform(format!(
                "$MFT 路径打开失败: {e} code={:#x}",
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

    /// 解析丢弃原因计数（A/B gap 归因用；Relaxed 原子，热路径可忽略）。
    struct DropStats {
        bad_magic: std::sync::atomic::AtomicU64,
        not_in_use: std::sync::atomic::AtomicU64,
        zero_seq: std::sync::atomic::AtomicU64,
        header_mismatch: std::sync::atomic::AtomicU64,
        bad_fixup: std::sync::atomic::AtomicU64,
        no_si_with_fn: std::sync::atomic::AtomicU64,
        no_fn: std::sync::atomic::AtomicU64,
        empty_name: std::sync::atomic::AtomicU64,
        dot_name: std::sync::atomic::AtomicU64,
    }
    static DROP_STATS: DropStats = DropStats {
        bad_magic: std::sync::atomic::AtomicU64::new(0),
        not_in_use: std::sync::atomic::AtomicU64::new(0),
        zero_seq: std::sync::atomic::AtomicU64::new(0),
        header_mismatch: std::sync::atomic::AtomicU64::new(0),
        bad_fixup: std::sync::atomic::AtomicU64::new(0),
        no_si_with_fn: std::sync::atomic::AtomicU64::new(0),
        no_fn: std::sync::atomic::AtomicU64::new(0),
        empty_name: std::sync::atomic::AtomicU64::new(0),
        dot_name: std::sync::atomic::AtomicU64::new(0),
    };
    macro_rules! drop_count {
        ($f:ident) => {
            DROP_STATS.$f.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        };
    }

    /// 应用 NTFS 更新序列数组（update sequence array / fixup）。
    ///
    /// 每条 MFT 记录末尾 2 字节被 USN 覆盖，原值保存在记录头 USA 里。不还原时，
    /// 任何跨 512 字节扇区尾的属性字段都会读到 USN 而不是数据——`$DATA` 的
    /// real size 一旦跨扇区尾，高 16 位会变成 USN（几十 PiB 的来源）。
    pub fn apply_fixups(record: &mut [u8]) -> bool {
        if record.len() < 0x30 {
            return false;
        }
        let usa_off = u16::from_le_bytes([record[4], record[5]]) as usize;
        let usa_count = u16::from_le_bytes([record[6], record[7]]) as usize;
        if usa_count < 2 || usa_off < 0x30 || usa_off + usa_count * 2 > record.len() {
            return false;
        }
        let sectors = usa_count - 1;
        if sectors == 0 || record.len() % sectors != 0 {
            return false;
        }
        let sector_size = record.len() / sectors;
        if sector_size != 512 && sector_size != 4096 {
            return false;
        }
        let usn = [record[usa_off], record[usa_off + 1]];
        // 先全部校验，再统一还原，避免坏记录被部分修改。
        for i in 1..usa_count {
            let end = i * sector_size;
            if end > record.len() || record[end - 2] != usn[0] || record[end - 1] != usn[1] {
                return false;
            }
        }
        for i in 1..usa_count {
            let end = i * sector_size;
            let src = usa_off + i * 2;
            record[end - 2] = record[src];
            record[end - 1] = record[src + 1];
        }
        true
    }

    /// 从一条 MFT 记录提取完整 RawEntry（语义与 ENUM 路径对齐）。
    /// `ordinal` 为全局 MFT 记录号（VCN 推导），用于 corroboration。
    /// 返回 `None` 表示跳过（BAAD/未分配/seq0/无可用名/`.`/`..`）。
    fn parse_mft_record_full(record: &[u8], ordinal: u64) -> Option<RawEntry> {
        if record.len() < 48 || &record[0..4] != b"FILE" {
            drop_count!(bad_magic);
            return None;
        }
        let seq = u16::from_le_bytes(record[16..18].try_into().ok()?);
        let flags = u16::from_le_bytes(record[22..24].try_into().ok()?);
        let header_no = u32::from_le_bytes(record[44..48].try_into().ok()?);
        // corroborated identity：沿用 mft_read.rs 的规则（seq!=0、在用、header==ordinal）。
        if seq == 0 {
            drop_count!(zero_seq);
            return None;
        }
        if (flags & 1) == 0 {
            drop_count!(not_in_use);
            return None;
        }
        if header_no != ordinal as u32 {
            drop_count!(header_mismatch);
            return None;
        }
        let file_id = ((seq as u64) << 48) | ordinal;
        let first_attr = u16::from_le_bytes(record[0x14..0x16].try_into().ok()?) as usize;
        let rec_end = record.len();

        let mut size: u64 = 0;
        // `$DATA` 的 AllocatedSize（簇对齐的物理占用）。0 = 未取到。
        let mut allocated: u64 = 0;
        let mut mtime: u64 = 0;
        let mut ctime: u64 = 0;
        let mut attrs: u32 = 0;
        let mut found_si = false;
        // $FILE_NAME 回退字段已并入 names 元组（mtime/ctime/flags），此处无需独立变量。
        // $INDEX_ROOT 存在即目录（SI FileAttributes 在真实卷上可能缺 DIRECTORY 位，
        // 实测 C:\ 根目录 SI attrs=0x6，但记录头 flags=0x3 含目录位）。
        let mut has_index_root = false;
        // (parent_ref, name, namespace, mtime, ctime, flags)
        let mut names: Vec<(u64, Vec<u16>, u8, u64, u64, u32)> = Vec::new();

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
                        // FN 时间戳与 flags（SI 缺失时的回退源；flags 0x10 同样是目录证据）。
                        let f_ctime =
                            u64::from_le_bytes(record[base + 8..base + 16].try_into().ok()?);
                        let f_mtime =
                            u64::from_le_bytes(record[base + 16..base + 24].try_into().ok()?);
                        let f_flags =
                            u32::from_le_bytes(record[base + 56..base + 60].try_into().ok()?);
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
                            names.push((parent, w, ns, f_mtime, f_ctime, f_flags));
                        }
                    }
                }
                0x90 => {
                    // $INDEX_ROOT 存在即目录（三信号之一，见 is_dir 判定）。
                    has_index_root = true;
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
                            // 驻留：内容就在 MFT 记录里，没有独立簇。
                            // 用内容长度近似（调用方按簇对齐）。
                            allocated = csize;
                        } else if alen >= 0x38 {
                            // 非驻留 $DATA 属性头（NTFS 3.1）：
                            //   +0x28 AllocatedSize（簇对齐的物理占用，含稀疏洞）
                            //   +0x30 DataSize（逻辑长度）
                            //   +0x38 InitializedSize
                            // 以前只读 +0x30，物理占用只能靠事后逐文件
                            // `GetCompressedFileSizeW` 现算——那是磁盘清理建议的原始诉求。
                            allocated =
                                u64::from_le_bytes(record[off + 0x28..off + 0x30].try_into().ok()?);
                            size =
                                u64::from_le_bytes(record[off + 0x30..off + 0x38].try_into().ok()?);
                        }
                    }
                }
                _ => {}
            }
            off += alen;
        }
        if names.is_empty() {
            drop_count!(no_fn);
            return None;
        }
        // Win32 可见名优先（1=Win32，3=Win32&DOS），回退其它；与 ENUM 的 NTFS 可见名对齐。
        names.sort_by_key(|&(_, _, ns, _, _, _)| match ns {
            1 | 3 => 0,
            _ => 1,
        });
        let (parent_id, wname, _, f_mtime, f_ctime, f_flags) = names.into_iter().next()?;
        if !found_si {
            // SI 缺失：用所选 $FILE_NAME 的时间戳/flags 兜底（扩展记录外的极少数真实记录）。
            drop_count!(no_si_with_fn);
            mtime = f_mtime;
            ctime = f_ctime;
            attrs = f_flags;
        }
        let name = OsString::from_wide(&wname).to_string_lossy().into_owned();
        if name == "." || name == ".." {
            drop_count!(dot_name);
            return None;
        }
        if name.is_empty() {
            drop_count!(empty_name);
            return None;
        }
        // 目录判定三信号（任一即是）：
        // 1) 记录头 flags 目录位（最根本；实测根目录 flags=0x3）；
        // 2) $INDEX_ROOT 存在；
        // 3) SI FileAttributes DIRECTORY 位。
        // 注意不能只看 SI：真实卷上大量目录 SI attrs 缺 0x10（如根目录 attrs=0x6），
        // 会导致数十万目录被误判为文件（2026-11-24 实测）。
        let rec_flags = u16::from_le_bytes(record[22..24].try_into().unwrap_or([0, 0]));
        // 四信号任一即目录：记录头目录位 / $INDEX_ROOT / SI 位 / 所选 $FILE_NAME flags 位。
        // （USN 侧的 attrs 语义最接近 $FILE_NAME flags。）
        let is_dir =
            (rec_flags & 0x2) != 0 || has_index_root || (attrs & 0x10) != 0 || (f_flags & 0x10) != 0;
        Some(RawEntry {
            file_id,
            file_id_128: None,
            parent_id,
            // record 5（卷根，名 "."）已被上条过滤；根注入由调用方统一逻辑补回空名根。
            name,
            size: if is_dir { 0 } else { size },
             allocated: if is_dir { 0 } else { allocated },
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
        if !apply_fixups(&mut rec[..rec_size]) {
            return Err(findx2_core::Error::Platform(
                "record 0 fixup 非法".to_string(),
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
    /// record0 回退：raw 读 record 0，解析未命名 $DATA runlist → Vec<(vcn, lcn, len)>。
    /// OpenFileById 被拒时的用户态路径（bench 已验证 83% 覆盖）。
    /// 不完整也不要紧：调用方用 end_vcn 自检 + ENUM 补尾兜底。
    fn read_extents_record0(
        vol_h: HANDLE,
        mft_offset: u64,
        bytes_per_cluster: u64,
    ) -> findx2_core::Result<Vec<(u64, u64, u64)>> {
        let mut rec = vec![0u8; 4096];
        unsafe {
            let mut new_pos: i64 = 0;
            SetFilePointerEx(vol_h, mft_offset as i64, Some(&mut new_pos), FILE_BEGIN)
                .map_err(w2e("record0 seek"))?;
            let mut got: u32 = 0;
            ReadFile(vol_h, Some(rec.as_mut_slice()), Some(&mut got), None)
                .map_err(w2e("record0 读"))?;
        }
        if rec.len() < 48 || &rec[0..4] != b"FILE" {
            return Err(findx2_core::Error::Platform("record0 非 MFT 记录".to_string()));
        }
        let rec_size = u32::from_le_bytes(rec[0x1C..0x20].try_into().unwrap()) as usize;
        if !(MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&rec_size) || rec.len() < rec_size {
            return Err(findx2_core::Error::Platform("record0 大小非法".to_string()));
        }
        if !apply_fixups(&mut rec[..rec_size]) {
            return Err(findx2_core::Error::Platform("record0 fixup 非法".to_string()));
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
            if atype == 0x80 && rec[off + 8] == 1 && rec[off + 9] == 0 {
                let run_off =
                    u16::from_le_bytes(rec[off + 32..off + 34].try_into().unwrap()) as usize;
                if run_off < alen {
                    let attr = &rec[off..off + alen];
                    let mut runs = Vec::new();
                    let mut p = run_off;
                    let mut vcn: u64 = 0;
                    let mut prev: i64 = 0;
                    while p < attr.len() {
                        let h = attr[p];
                        if h == 0 {
                            break;
                        }
                        let ll = (h & 0xF) as usize;
                        let ol = ((h >> 4) & 0xF) as usize;
                        p += 1;
                        if ll == 0 || ll > 8 || ol > 8 || p + ll + ol > attr.len() {
                            break;
                        }
                        let mut len: u64 = 0;
                        for i in 0..ll {
                            len |= (attr[p + i] as u64) << (8 * i);
                        }
                        p += ll;
                        if ol == 0 {
                            vcn += len;
                            continue;
                        }
                        let mut d: i64 = 0;
                        for i in 0..ol {
                            d |= (attr[p + i] as i64) << (8 * i);
                        }
                        let sh = 64 - ol * 8;
                        d = (d << sh) >> sh;
                        p += ol;
                        prev += d;
                        if prev >= 0 && len > 0 {
                            runs.push((vcn, prev as u64, len));
                        }
                        vcn += len;
                    }
                    if !runs.is_empty() {
                        progress!("record0 runlist：{} runs（回退路径）", runs.len());
                        return Ok(runs);
                    }
                }
            }
            off += alen;
        }
        Err(findx2_core::Error::Platform(
            "record0 未找到可用 $DATA runlist".to_string(),
        ))
    }

    /// 按 VCN 找第一个缺口：返回缺口起始 VCN（无缺口则返回覆盖末端的下一 VCN）。
    /// runs 需按 vcn 排序（RETRIEVAL/record0 天然有序）。
    /// 已通过 validate_runs 的 runs 可直接用；未校验的 runs 建议先 validate
    ///（坏 LCN 会静默漏段，2026-11-24 FRN diff 实证）。
    /// 逐 run 校验：读每个 run 的首/中/尾记录，任一通过完整解析即视为有效 run；
    /// 否则该 VCN 段判为缺口（由尾部 ENUM 补齐）。
    /// 背景：实测某卷 runs 14/15 的 LCN 读出全零（坏 magic 20 万），VCN 链本身连续，
    /// 说明 runlist 条目可能过期/损坏；不校验就会静默漏掉整个段（2026-11-24 FRN diff 实证）。
    /// 代价：每 run 3 次 4KB 读，可忽略。
    /// run 内 head/mid/tail 三个采样点的 (记录号, 卷字节偏移)。
    /// kk 单位是簇：记录号 = (vcn+kk)*每簇记录数；偏移 = lcn*簇字节 + kk*簇字节（读该簇首记录）。
    /// 教训（2026-11-25 法医）：曾误写成 `(kk % records_per_cluster) * record_size`，
    /// 中/尾采样点全落在 run 头部 4K 内——头部的已删记录小片区直接判死整个 200MB run。
    /// 法医铁证：vcn=818048/1151297 的头记录 magic+ordinal 全对（seq=23/3），
    /// 挂在 not-in-use/无 FN 上；三个采样点实为相邻 3 记录，无 spread 可言。
    fn sample_points(
        vcn: u64,
        lcn: u64,
        len_clusters: u64,
        records_per_cluster: u64,
        bytes_per_cluster: u64,
    ) -> [(u64, u64); 3] {
        let mut out = [(0u64, 0u64); 3];
        for (i, kk) in [0, len_clusters / 2, len_clusters.saturating_sub(1)]
            .iter()
            .enumerate()
        {
            let k = (*kk).min(len_clusters.saturating_sub(1));
            out[i] = (
                (vcn + k) * records_per_cluster,
                lcn * bytes_per_cluster + k * bytes_per_cluster,
            );
        }
        out
    }

    fn validate_runs(
        vol_h: HANDLE,
        runs: &[(u64, u64, u64)],
        record_size: usize,
        records_per_cluster: u64,
        bytes_per_cluster: u64,
    ) -> Vec<(u64, u64, u64)> {
        let mut good = Vec::with_capacity(runs.len());
        let mut probe = vec![0u8; 4096];
        for &(vcn, lcn, len) in runs {
            let mut ok = false;
            // 采样点：首簇、中间簇、末簇的首记录（VCN 算记录号，全程 corroborated 校验）。
            for &(rec_no, byte_off) in &sample_points(
                vcn,
                lcn,
                len,
                records_per_cluster,
                bytes_per_cluster,
            ) {
                let r = unsafe {
                    let mut new_pos: i64 = 0;
                    SetFilePointerEx(vol_h, byte_off as i64, Some(&mut new_pos), FILE_BEGIN)
                        .and_then(|_| {
                            let mut got: u32 = 0;
                            ReadFile(vol_h, Some(&mut probe[..record_size]), Some(&mut got), None)
                                .map(|_| got)
                        })
                };
                if r.map(|got| (got as usize) >= record_size).unwrap_or(false) {
                    let rec = &mut probe[..record_size];
                    if apply_fixups(rec) && parse_mft_record_full(rec, rec_no).is_some() {
                        ok = true;
                        break;
                    }
                }
            }
            if ok {
                good.push((vcn, lcn, len));
            } else {
                progress!(
                    "extent 校验失败（3 采样点均未通过 corroboration），判为缺口：vcn={} len={}簇",
                    vcn,
                    len
                );
            }
        }
        good
    }

    fn first_uncovered_vcn(runs: &[(u64, u64, u64)]) -> u64 {
        let mut expected: u64 = 0;
        for &(v, _, n) in runs {
            if v > expected {
                break;
            }
            expected = expected.max(v + n);
        }
        expected
    }

    /// extent 直读全量扫描（P1-0 混合路线）。
    /// 1) RETRIEVAL 拿权威表；失败则 record0-runlist 回退（纯扇区读，用户态可用）；
    /// 2) end_vcn 自检 + 缺口扫描，不足部分用 ENUM 从缺口 FRN 补尾（天然断点续扫）；
    /// 3) bulk 与 tail 按 VCN/FRN 天然不交（corroborated 身份过滤兜底），无需去重；
    /// 4) 返回 (files, dirs, tail_file_idx, tail_dir_idx)：tail 条目 size=0/fast 时间戳，
    ///    由调用方 selective backfill，bulk 条目自带完整元数据。
    /// 按 FRN 顺序号随机读取一条 MFT 记录（通过 extent 映射），并做 USA 还原。
    fn read_mft_record_by_ordinal(
        vol_h: HANDLE,
        extents: &[(u64, u64, u64)],
        bytes_per_cluster: u64,
        record_size: usize,
        ordinal: u64,
    ) -> Option<Vec<u8>> {
        let rec_size = record_size as u64;
        let byte_off = ordinal.checked_mul(rec_size)?;
        let vcn = byte_off / bytes_per_cluster;
        let within = byte_off % bytes_per_cluster;
        let &(start_vcn, lcn, len) = extents
            .iter()
            .find(|(s, _, l)| vcn >= *s && vcn < s.saturating_add(*l))?;
        let off = (lcn + (vcn - start_vcn))
            .checked_mul(bytes_per_cluster)?
            .checked_add(within)?;
        let mut buf = vec![0u8; record_size];
        let mut got: u32 = 0;
        unsafe {
            SetFilePointerEx(vol_h, off as i64, None, FILE_BEGIN).ok()?;
            ReadFile(vol_h, Some(buf.as_mut_slice()), Some(&mut got), None).ok()?;
        }
        if got as usize != record_size {
            return None;
        }
        if !apply_fixups(&mut buf) {
            return None;
        }
        Some(buf)
    }

    /// 解析常驻 `$ATTRIBUTE_LIST` 中指向未命名 `$DATA` 的扩展记录 FRN。
    fn resident_attribute_list_data_refs(record: &[u8]) -> Vec<u64> {
        let mut out = Vec::new();
        if record.len() < 0x30 {
            return out;
        }
        let first = u16::from_le_bytes(record[0x14..0x16].try_into().unwrap()) as usize;
        let mut off = first;
        while off + 8 <= record.len() {
            let atype = u32::from_le_bytes(record[off..off + 4].try_into().unwrap());
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(record[off + 4..off + 8].try_into().unwrap()) as usize;
            if alen < 24 || off + alen > record.len() {
                break;
            }
            let non_res = record[off + 8];
            if atype == 0x20 && non_res == 0 {
                let csize =
                    u32::from_le_bytes(record[off + 16..off + 20].try_into().unwrap()) as usize;
                let coff =
                    u16::from_le_bytes(record[off + 20..off + 22].try_into().unwrap()) as usize;
                let base = off + coff;
                if csize >= 26 && base + csize <= record.len() {
                    let data = &record[base..base + csize];
                    let mut p = 0usize;
                    while p + 26 <= data.len() {
                        let typ = u32::from_le_bytes(data[p..p + 4].try_into().unwrap());
                        let len =
                            u16::from_le_bytes(data[p + 4..p + 6].try_into().unwrap()) as usize;
                        let name_len = data[p + 6];
                        let lowest_vcn =
                            u64::from_le_bytes(data[p + 8..p + 16].try_into().unwrap());
                        let fref = u64::from_le_bytes(data[p + 16..p + 24].try_into().unwrap());
                        if typ == 0x80 && name_len == 0 && lowest_vcn == 0 {
                            out.push(fref);
                        }
                        if len < 26 {
                            break;
                        }
                        p += len;
                    }
                }
            }
            off += alen;
        }
        out
    }

    /// 从一条 MFT 记录里取未命名 `$DATA` 的 (logical size, allocated)。
    fn unnamed_data_size(record: &[u8]) -> Option<(u64, u64)> {
        if record.len() < 0x30 || &record[0..4] != b"FILE" {
            return None;
        }
        let first = u16::from_le_bytes(record[0x14..0x16].try_into().ok()?) as usize;
        let mut off = first;
        while off + 8 <= record.len() {
            let atype = u32::from_le_bytes(record[off..off + 4].try_into().ok()?);
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(record[off + 4..off + 8].try_into().ok()?) as usize;
            if alen < 24 || off + alen > record.len() {
                break;
            }
            let non_res = record[off + 8];
            if atype == 0x80 && record[off + 9] == 0 {
                if non_res == 0 {
                    let csize =
                        u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?) as u64;
                    return Some((csize, csize));
                }
                if alen >= 0x38 {
                    let allocated =
                        u64::from_le_bytes(record[off + 0x28..off + 0x30].try_into().ok()?);
                    let size = u64::from_le_bytes(record[off + 0x30..off + 0x38].try_into().ok()?);
                    return Some((size, allocated));
                }
            }
            off += alen;
        }
        None
    }

    fn extension_record_matches(record: &[u8], ordinal: u64, sequence: u16) -> bool {
        record.len() >= 48
            && &record[0..4] == b"FILE"
            && u16::from_le_bytes(record[16..18].try_into().unwrap_or([0, 0])) == sequence
            && u16::from_le_bytes(record[22..24].try_into().unwrap_or([0, 0])) & 1 != 0
            && u32::from_le_bytes(record[44..48].try_into().unwrap_or([0, 0, 0, 0])) == ordinal as u32
    }

    /// 第二遍：只对 size=0 且有常驻 `$ATTRIBUTE_LIST` 的文件，按 $DATA 扩展记录补 size。
    /// 非驻留属性表或解析失败的保留 0，由 service 的 OpenFileById 兜底。
    fn resolve_attribute_list_sizes(
        vol_h: HANDLE,
        extents: &[(u64, u64, u64)],
        bytes_per_cluster: u64,
        record_size: usize,
        files: &mut [RawEntry],
    ) {
        let mut resolved = 0usize;
        for e in files.iter_mut() {
            if e.size != 0 || e.is_dir {
                continue;
            }
            let ordinal = e.file_id & 0x0000_FFFF_FFFF_FFFF;
            let Some(rec) = read_mft_record_by_ordinal(
                vol_h,
                extents,
                bytes_per_cluster,
                record_size,
                ordinal,
            ) else {
                continue;
            };
            let refs = resident_attribute_list_data_refs(&rec);
            if refs.is_empty() {
                continue;
            }
            for fref in refs {
                let ext_ord = fref & 0x0000_FFFF_FFFF_FFFF;
                let seq = (fref >> 48) as u16;
                let Some(ext) = read_mft_record_by_ordinal(
                    vol_h,
                    extents,
                    bytes_per_cluster,
                    record_size,
                    ext_ord,
                ) else {
                    continue;
                };
                if !extension_record_matches(&ext, ext_ord, seq) {
                    continue;
                }
                if let Some((size, allocated)) = unnamed_data_size(&ext) {
                    e.size = size;
                    e.allocated = allocated;
                    resolved += 1;
                    break;
                }
            }
        }
        if resolved > 0 {
            findx2_core::progress!("ATTRIBUTE_LIST 解析：补全 {} 个文件大小", resolved);
        }
    }

    /// 建一张「文件引用号 → 未命名 `$DATA` 的首个物理簇（LCN）」表。
    ///
    /// 用途：内容索引构建时按**物理顺序**读源文件。机械盘上同一目录相邻的文件
    /// 在 LCN 上未必相邻，按路径序只能拿到一半的顺序读收益；按 LCN 排才是真正的
    /// 顺序读（实测 E: 随机序 55 MB/s、路径序 85 MB/s、纯顺序可达 177 MB/s）。
    ///
    /// 代价：整卷 `$MFT` 顺序读一遍（每记录 1KB，百万级记录 = 1–2GB），只解析
    /// `$DATA` 的 runlist 首项，不碰文件名/时间戳，因此比全量扫描便宜。
    /// 需要卷句柄（管理员/SYSTEM）；用户态调用会 `拒绝访问`。
    pub fn file_lcn_map(root: &str) -> findx2_core::Result<Vec<(u64, u64)>> {
        let vol_h = open_volume(root)?;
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
            let mft_off = vd.MftStartLcn as u64 * bps;
            // record_size 探测：读首记录的 0x1C（分配大小），钳制到 512..4096。
            let mut np: i64 = 0;
            SetFilePointerEx(vol_h, mft_off as i64, Some(&mut np), FILE_BEGIN)
                .map_err(w2e("lcn 建表 record_size seek"))?;
            let mut probe = vec![0u8; 4096];
            let mut got: u32 = 0;
            ReadFile(vol_h, Some(probe.as_mut_slice()), Some(&mut got), None)
                .map_err(w2e("lcn 建表 record_size 读"))?;
            let alloc = u32::from_le_bytes(probe[0x1C..0x20].try_into().unwrap()) as usize;
            let rs = if (MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&alloc) {
                alloc
            } else {
                1024
            };
            (bps, rs, mft_off)
        };
        let records_per_cluster = (bytes_per_cluster / record_size as u64).max(1);

        let (extents, via) = match open_mft(vol_h, root) {
            Ok(mft_h) => {
                let e = retrieval_extents(mft_h)?;
                unsafe {
                    let _ = CloseHandle(mft_h);
                }
                (e, "retrieval")
            }
            Err(e) => {
                progress!("$MFT 句柄不可用（{e}），改用 record0 runlist 解析…");
                (
                    read_extents_record0(vol_h, mft_offset, bytes_per_cluster)?,
                    "record0",
                )
            }
        };
        let mut extents = extents;
        extents.sort_by_key(|r| r.0);
        let total_bytes: u64 = extents.iter().map(|&(_, _, n)| n * bytes_per_cluster).sum();
        progress!(
            "LCN 建表（{via}）：{} 个 extent，共 {}MB，record_size={} …",
            extents.len(),
            total_bytes / (1024 * 1024),
            record_size
        );

        let mut out: Vec<(u64, u64)> = Vec::new();
        // `extents` 已按 start_vcn 排序，二分即可把「记录号 → 物理簇」换算出来。
        let mut mft_extents = extents.clone();
        mft_extents.sort_by_key(|r| r.0);
        let mut buf = vec![0u8; READ_BUF_SIZE];
        for &(start_vcn, lcn, len_clusters) in &extents {
            let ext_offset = lcn * bytes_per_cluster;
            let mut remaining = len_clusters * bytes_per_cluster;
            unsafe {
                let mut np: i64 = 0;
                SetFilePointerEx(vol_h, ext_offset as i64, Some(&mut np), FILE_BEGIN)
                    .map_err(w2e("lcn 建表 extent seek"))?;
            }
            let mut vcn = start_vcn;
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
                        .map_err(w2e("lcn 建表 extent 读"))?;
                }
                let got = got as usize;
                remaining -= got as u64;
                if got < record_size {
                    break;
                }
                let usable = got / record_size * record_size;
                let base = vcn * records_per_cluster;
                // 并行解析：记录间无依赖，纯 CPU（实测串行时 C: 236 万条要 260s，
                // 瓶颈是逐记录解析而不是读盘）。每块返回自己的小 Vec 再由主线程拼接，
                // 避免共享 Vec 加锁。
                let parts: Vec<Vec<(u64, u64)>> = buf[..usable]
                    .par_chunks_exact_mut(record_size)
                    .enumerate()
                    .map(|(i, rec)| {
                        let ord = base + i as u64;
                        if ord == 0 {
                            return Vec::new();
                        }
                        // 跨扇区记录必须先还原 USA，否则属性里的 LCN 会被 USN 污染。
                        if !apply_fixups(rec) {
                            return Vec::new();
                        }
                        let loc = record_lcn(
                            rec,
                            ord,
                            record_size as u64,
                            bytes_per_cluster,
                            &mft_extents,
                        );
                        match loc {
                            Some(l) => {
                                let seq = u16::from_le_bytes([rec[0x10], rec[0x11]]) as u64;
                                vec![(ord | (seq << 48), l)]
                            }
                            None => Vec::new(),
                        }
                    })
                    .collect();
                for mut p in parts {
                    out.append(&mut p);
                }
                vcn += usable as u64 / bytes_per_cluster.max(1);
                if got < to_read {
                    break;
                }
            }
        }
        unsafe {
            let _ = CloseHandle(vol_h);
        }
        out.sort_unstable();
        out.dedup_by_key(|e| e.0);
        progress!("LCN 建表完成：{} 个文件有物理位置", out.len());
        Ok(out)
    }

    // ── $MFT 记录级 `$DATA` runlist 缓存（P2-4 raw extent 直读）──────────────
    //
    // 背景：非管理员 FileId 模式逐文件 OpenFileById 在冷盘上仍有元数据/ACL
    // 随机读；即使 LCN 100% 命中、数据只有 0.3MB，1000 个微文件单线程也要
    // 5.6s（约 5.5ms/篇）。要冲击全量 ≤3 分钟，必须像 WinShun 一样绕过
    // 逐文件打开：整卷扫一遍 $MFT，把候选文件的常驻数据或非驻留 runlist
    // 固化成 compact 缓存，构建时直接对卷句柄 raw 读。
    //
    // 安全边界：缓存只保存“无属性列表、未压缩、未加密、非稀疏、未分片
    // （lowest_vcn=0）、VDL 完整”的未命名 $DATA；其余记录带 reason code
    // 保留，由调用方回退旧句柄路径。缓存头记录 USN journal id 与 NextUsn，
    // 加载时与当前卷比对，任何变更都会让整份缓存失效（宁可回退，不读旧数据）。

    pub const MFT_DATA_CACHE_MAGIC: &[u8; 8] = b"FXDMAP01";
    const MFT_DATA_CACHE_VERSION: u32 = 1;
    const MFT_DATA_HEADER_LEN: usize = 64;
    const MFT_DATA_ENTRY_LEN: usize = 48;
    pub const MFT_DATA_FLAG_RESIDENT: u8 = 1;
    pub const MFT_DATA_FLAG_UNSUPPORTED: u8 = 2;

    pub fn mft_data_reason_str(code: u8) -> &'static str {
        match code {
            0 => "ok",
            1 => "no_data",
            2 => "directory",
            3 => "attribute_list",
            4 => "duplicate_data",
            5 => "compressed",
            6 => "encrypted",
            7 => "sparse",
            8 => "multi_extent",
            9 => "vdl_incomplete",
            10 => "run_length_mismatch",
            11 => "bad_runlist",
            12 => "reparse",
            13 => "truncated",
            _ => "unsupported",
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MftDataRecord {
        pub file_id: u64,
        pub size: u64,
        pub mtime_ft: u64,
        pub attrs: u32,
        /// 常驻未命名 `$DATA`（小文件，数据就在 MFT 记录体内）。
        pub resident: Option<Vec<u8>>,
        /// 非驻留未命名 `$DATA` 的物理 run：`(lcn, len_clusters)`，VCN 从 0 连续。
        pub runs: Vec<(u64, u64)>,
        pub reason_code: u8,
    }

    impl MftDataRecord {
        pub fn reason(&self) -> &'static str {
            mft_data_reason_str(self.reason_code)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct MftDataEntry {
        pub frn: u64,
        pub size: u64,
        pub mtime_ft: u64,
        pub attrs: u32,
        pub flags: u8,
        pub reason: u8,
        pub run_off: u32,
        pub run_len: u32,
        pub res_off: u32,
        pub res_len: u32,
    }

    impl MftDataEntry {
        pub fn is_resident(&self) -> bool {
            self.flags & MFT_DATA_FLAG_RESIDENT != 0
        }
        pub fn is_unsupported(&self) -> bool {
            self.flags & MFT_DATA_FLAG_UNSUPPORTED != 0
        }
        pub fn reason_code(&self) -> u8 {
            self.reason
        }
        pub fn reason(&self) -> &'static str {
            mft_data_reason_str(self.reason)
        }
    }

    /// `FXDMAP01` 的 64B 文件头（不含条目/游程/常驻池），用于不分配大 Vec 的快速
    /// 复用校验与诊断；完整解码见 [`decode_mft_data_cache`]。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MftDataCacheHeader {
        pub entries: usize,
        pub runs: usize,
        pub resident_len: usize,
        pub bytes_per_cluster: u64,
        pub usn_journal_id: u64,
        pub usn_next: u64,
    }

    impl MftDataCacheHeader {
        pub fn expected_len(&self) -> Option<usize> {
            MFT_DATA_HEADER_LEN
                .checked_add(self.entries.checked_mul(MFT_DATA_ENTRY_LEN)?)
                .and_then(|n| n.checked_add(self.runs.checked_mul(16)?))
                .and_then(|n| n.checked_add(self.resident_len))
        }
    }

    /// 只解析并校验 64B 头（magic/version/bpc）。服务端在决定是否跳过大缓存重建前
    /// 用它检查 USN 水位与文件长度，避免每个卷都把几十 MB 缓存完整解码成 Vec。
    pub fn decode_mft_data_cache_header(bytes: &[u8]) -> findx2_core::Result<MftDataCacheHeader> {
        let bad = |m: &str| findx2_core::Error::Platform(format!("MFT DATA 缓存无效：{m}"));
        if bytes.len() < MFT_DATA_HEADER_LEN || &bytes[0..8] != MFT_DATA_CACHE_MAGIC {
            return Err(bad("magic/长度"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != MFT_DATA_CACHE_VERSION {
            return Err(bad("version"));
        }
        let entries = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let runs = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
        let resident_len = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        let bytes_per_cluster = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
        let usn_journal_id = u64::from_le_bytes(bytes[48..56].try_into().unwrap());
        let usn_next = u64::from_le_bytes(bytes[56..64].try_into().unwrap());
        if bytes_per_cluster == 0 {
            return Err(bad("bpc=0"));
        }
        Ok(MftDataCacheHeader {
            entries,
            runs,
            resident_len,
            bytes_per_cluster,
            usn_journal_id,
            usn_next,
        })
    }

    /// 紧凑的 FRN → `$DATA` 记录缓存：固定 48B 条目 + run/resident 池，按 FRN 升序二分。
    pub struct MftDataCache {
        bytes_per_cluster: u64,
        usn_journal_id: u64,
        usn_next: u64,
        entries: Vec<MftDataEntry>,
        runs: Vec<(u64, u64)>,
        resident: Vec<u8>,
    }

    impl MftDataCache {
        pub fn len(&self) -> usize {
            self.entries.len()
        }
        pub fn is_empty(&self) -> bool {
            self.entries.is_empty()
        }
        pub fn bytes_per_cluster(&self) -> u64 {
            self.bytes_per_cluster
        }
        pub fn usn_watermark(&self) -> (u64, u64) {
            (self.usn_journal_id, self.usn_next)
        }
        pub fn entries(&self) -> &[MftDataEntry] {
            &self.entries
        }
        pub fn find(&self, frn: u64) -> Option<&MftDataEntry> {
            self.entries
                .binary_search_by_key(&frn, |e| e.frn)
                .ok()
                .map(|i| &self.entries[i])
        }
        pub fn resident_bytes(&self, e: &MftDataEntry) -> Option<&[u8]> {
            if !e.is_resident() || e.is_unsupported() {
                return None;
            }
            let start = e.res_off as usize;
            let end = start.checked_add(e.res_len as usize)?;
            self.resident.get(start..end)
        }
        pub fn runs_for(&self, e: &MftDataEntry) -> Option<&[(u64, u64)]> {
            if e.is_resident() || e.is_unsupported() {
                return None;
            }
            let start = e.run_off as usize;
            let end = start.checked_add(e.run_len as usize)?;
            self.runs.get(start..end)
        }
    }

    /// 解析一条已还原 USA 的 MFT 记录的未命名 `$DATA`。
    ///
    /// 返回 None 表示记录本身不是有效在用文件记录（坏 magic / 未使用 / seq0 /
    /// ordinal 不一致）；可解析但形状不安全（目录/属性列表/压缩/加密/稀疏/分片/
    /// VDL 不完整）的记录返回带 `reason_code` 的占位，调用方按原因回退。
    pub fn parse_mft_data_record(
        record: &[u8],
        ordinal: u64,
        bytes_per_cluster: u64,
    ) -> Option<MftDataRecord> {
        if record.len() < 48 || &record[0..4] != b"FILE" {
            return None;
        }
        let seq = u16::from_le_bytes(record[16..18].try_into().ok()?);
        let rec_flags = u16::from_le_bytes(record[22..24].try_into().ok()?);
        let header_no = u32::from_le_bytes(record[44..48].try_into().ok()?);
        if seq == 0 || (rec_flags & 1) == 0 || header_no != ordinal as u32 {
            return None;
        }
        let file_id = ((seq as u64) << 48) | ordinal;
        let first_attr = u16::from_le_bytes(record[0x14..0x16].try_into().ok()?) as usize;
        let mut off = first_attr;
        let mut reason: u8 = 0;
        let mut has_attr_list = false;
        let mut data_seen = false;
        let mut has_index_root = false;
        let mut is_dir = (rec_flags & 2) != 0;
        let mut size = 0u64;
        let mut allocated = 0u64;
        let mut initialized = 0u64;
        let mut mtime = 0u64;
        let mut fn_mtime = 0u64;
        let mut attrs = 0u32;
        let mut fn_attrs = 0u32;
        let mut found_si = false;
        let mut found_fn = false;
        let mut resident: Option<Vec<u8>> = None;
        let mut runs: Vec<(u64, u64)> = Vec::new();

        while off + 8 <= record.len() {
            let atype = u32::from_le_bytes(record[off..off + 4].try_into().ok()?);
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(record[off + 4..off + 8].try_into().ok()?) as usize;
            if alen < 24 || off + alen > record.len() {
                if reason == 0 {
                    reason = 13;
                }
                break;
            }
            let non_res = record[off + 8];
            let name_len = record[off + 9] as usize;
            match atype {
                0x10 if non_res == 0 => {
                    let csize =
                        u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?) as usize;
                    let coff =
                        u16::from_le_bytes(record[off + 20..off + 22].try_into().ok()?) as usize;
                    if csize >= 48 && coff + 48 <= alen {
                        let base = off + coff;
                        mtime = u64::from_le_bytes(record[base + 8..base + 16].try_into().ok()?);
                        attrs = u32::from_le_bytes(record[base + 32..base + 36].try_into().ok()?);
                        found_si = true;
                        if attrs & 0x10 != 0 {
                            is_dir = true;
                        }
                    }
                }
                0x30 if non_res == 0 => {
                    let csize =
                        u32::from_le_bytes(record[off + 16..off + 20].try_into().ok()?) as usize;
                    let coff =
                        u16::from_le_bytes(record[off + 20..off + 22].try_into().ok()?) as usize;
                    if csize >= 66 && coff + 66 <= alen {
                        let base = off + coff;
                        let f_mtime =
                            u64::from_le_bytes(record[base + 16..base + 24].try_into().ok()?);
                        let f_flags =
                            u32::from_le_bytes(record[base + 56..base + 60].try_into().ok()?);
                        if !found_fn {
                            fn_mtime = f_mtime;
                            fn_attrs = f_flags;
                            found_fn = true;
                        }
                        if f_flags & 0x10 != 0 {
                            is_dir = true;
                        }
                    }
                }
                0x20 => has_attr_list = true,
                0x90 => has_index_root = true,
                0xC0 => {
                    if reason == 0 {
                        reason = 12;
                    }
                }
                0x80 if name_len == 0 => {
                    if data_seen {
                        if reason == 0 {
                            reason = 4;
                        }
                    } else {
                        data_seen = true;
                        let attr_flags =
                            u16::from_le_bytes(record[off + 12..off + 14].try_into().ok()?);
                        if attr_flags & 0x0001 != 0 {
                            reason = 5;
                        } else if attr_flags & 0x4000 != 0 {
                            reason = 6;
                        } else if attr_flags & 0x8000 != 0 {
                            reason = 7;
                        }
                        if non_res == 0 {
                            let csize = u32::from_le_bytes(
                                record[off + 16..off + 20].try_into().ok()?,
                            ) as usize;
                            let coff = u16::from_le_bytes(
                                record[off + 20..off + 22].try_into().ok()?,
                            ) as usize;
                            let start = off.checked_add(coff);
                            let end = start.and_then(|s| s.checked_add(csize));
                            if let (Some(s), Some(e)) = (start, end) {
                                if e <= off + alen && e <= record.len() {
                                    size = csize as u64;
                                    allocated = size;
                                    initialized = size;
                                    resident = Some(record[s..e].to_vec());
                                } else if reason == 0 {
                                    reason = 13;
                                }
                            } else if reason == 0 {
                                reason = 13;
                            }
                        } else if non_res == 1 {
                            if alen < 0x40 {
                                if reason == 0 {
                                    reason = 13;
                                }
                            } else {
                                let lowest_vcn =
                                    u64::from_le_bytes(record[off + 0x10..off + 0x18].try_into().ok()?);
                                let highest_vcn =
                                    u64::from_le_bytes(record[off + 0x18..off + 0x20].try_into().ok()?);
                                let run_off = u16::from_le_bytes(
                                    record[off + 0x20..off + 0x22].try_into().ok()?,
                                ) as usize;
                                allocated = u64::from_le_bytes(
                                    record[off + 0x28..off + 0x30].try_into().ok()?,
                                );
                                size = u64::from_le_bytes(
                                    record[off + 0x30..off + 0x38].try_into().ok()?,
                                );
                                initialized = u64::from_le_bytes(
                                    record[off + 0x38..off + 0x40].try_into().ok()?,
                                );
                                if lowest_vcn != 0 || highest_vcn < lowest_vcn {
                                    if reason == 0 {
                                        reason = 8;
                                    }
                                } else if reason == 0 {
                                    if run_off >= alen {
                                        reason = 11;
                                    } else {
                                        let mut p = off + run_off;
                                        let attr_end = off + alen;
                                        let mut vcn = lowest_vcn;
                                        let mut prev_lcn: i64 = 0;
                                        let mut total_clusters: u64 = 0;
                                        while p < attr_end {
                                            let head = record[p];
                                            if head == 0 {
                                                break;
                                            }
                                            let ll = (head & 0x0F) as usize;
                                            let ol = ((head >> 4) & 0x0F) as usize;
                                            p += 1;
                                            if ll == 0
                                                || ll > 8
                                                || ol > 8
                                                || p + ll + ol > attr_end
                                            {
                                                reason = 11;
                                                break;
                                            }
                                            let mut len: u64 = 0;
                                            for i in 0..ll {
                                                len |= (record[p + i] as u64) << (8 * i);
                                            }
                                            p += ll;
                                            if ol == 0 {
                                                // 稀疏/空洞 run：raw 直读无有效字节。
                                                reason = 7;
                                                break;
                                            }
                                            let mut d: i64 = 0;
                                            for i in 0..ol {
                                                d |= (record[p + i] as i64) << (8 * i);
                                            }
                                            let sh = 64 - ol * 8;
                                            d = (d << sh) >> sh;
                                            p += ol;
                                            if len == 0 {
                                                reason = 11;
                                                break;
                                            }
                                            prev_lcn = match prev_lcn.checked_add(d) {
                                                Some(v) if v >= 0 => v,
                                                _ => {
                                                    reason = 11;
                                                    break;
                                                }
                                            };
                                            runs.push((prev_lcn as u64, len));
                                            total_clusters = total_clusters.saturating_add(len);
                                            vcn = vcn.saturating_add(len);
                                        }
                                        if reason == 0 {
                                            if vcn != highest_vcn.saturating_add(1) {
                                                reason = 10;
                                            } else if size == 0
                                                || allocated < size
                                                || initialized < size
                                                || total_clusters
                                                    .checked_mul(bytes_per_cluster)
                                                    .map(|b| b < size)
                                                    .unwrap_or(true)
                                            {
                                                reason = 9;
                                            }
                                        }
                                    }
                                }
                            }
                        } else if reason == 0 {
                            reason = 11;
                        }
                        if non_res != 0 && non_res != 1 && reason == 0 {
                            reason = 11;
                        }
                    }
                }
                _ => {}
            }
            off += alen;
        }

        if !found_si {
            mtime = fn_mtime;
            attrs = fn_attrs;
        }
        if is_dir || has_index_root {
            reason = 2;
        } else if !data_seen {
            if reason == 0 {
                reason = 1;
            }
        } else if has_attr_list && reason == 0 {
            reason = 3;
        } else if reason == 0 {
            if let Some(res) = &resident {
                if res.len() as u64 != size {
                    reason = 13;
                }
            } else if runs.is_empty() && size > 0 {
                reason = 10;
            }
        }
        if reason != 0 {
            // 不安全的记录不缓存正文/run，避免调用方误用。
            resident = None;
            runs.clear();
        }
        Some(MftDataRecord {
            file_id,
            size,
            mtime_ft: mtime,
            attrs,
            resident,
            runs,
            reason_code: reason,
        })
    }

    /// 序列化为 compact 二进制缓存（magic FXDMAP01）。
    pub fn encode_mft_data_cache(
        records: &[MftDataRecord],
        bytes_per_cluster: u64,
        usn_journal_id: u64,
        usn_next: u64,
    ) -> findx2_core::Result<Vec<u8>> {
        let mut sorted: Vec<&MftDataRecord> = records.iter().collect();
        sorted.sort_by_key(|r| r.file_id);
        sorted.dedup_by_key(|r| r.file_id);
        let mut entries: Vec<MftDataEntry> = Vec::with_capacity(sorted.len());
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let mut resident: Vec<u8> = Vec::new();
        for r in sorted {
            if r.reason_code != 0 {
                entries.push(MftDataEntry {
                    frn: r.file_id,
                    size: r.size,
                    mtime_ft: r.mtime_ft,
                    attrs: r.attrs,
                    flags: MFT_DATA_FLAG_UNSUPPORTED,
                    reason: r.reason_code,
                    run_off: 0,
                    run_len: 0,
                    res_off: 0,
                    res_len: 0,
                });
                continue;
            }
            if let Some(res) = &r.resident {
                let res_off = u32::try_from(resident.len()).map_err(|_| {
                    findx2_core::Error::Platform("MFT DATA 缓存常驻正文池超过 4GB".into())
                })?;
                let res_len = u32::try_from(res.len()).map_err(|_| {
                    findx2_core::Error::Platform("单条 MFT 常驻正文超过 4GB".into())
                })?;
                resident.extend_from_slice(res);
                entries.push(MftDataEntry {
                    frn: r.file_id,
                    size: r.size,
                    mtime_ft: r.mtime_ft,
                    attrs: r.attrs,
                    flags: MFT_DATA_FLAG_RESIDENT,
                    reason: 0,
                    run_off: 0,
                    run_len: 0,
                    res_off,
                    res_len,
                });
            } else {
                let run_off = u32::try_from(runs.len()).map_err(|_| {
                    findx2_core::Error::Platform("MFT DATA 缓存 run 池超过 4G 条".into())
                })?;
                let run_len = u32::try_from(r.runs.len()).map_err(|_| {
                    findx2_core::Error::Platform("单条 MFT run 列表超过 4G 条".into())
                })?;
                runs.extend_from_slice(&r.runs);
                entries.push(MftDataEntry {
                    frn: r.file_id,
                    size: r.size,
                    mtime_ft: r.mtime_ft,
                    attrs: r.attrs,
                    flags: 0,
                    reason: 0,
                    run_off,
                    run_len,
                    res_off: 0,
                    res_len: 0,
                });
            }
        }
        let total = MFT_DATA_HEADER_LEN
            .checked_add(entries.len().saturating_mul(MFT_DATA_ENTRY_LEN))
            .and_then(|n| n.checked_add(runs.len().saturating_mul(16)))
            .and_then(|n| n.checked_add(resident.len()))
            .ok_or_else(|| findx2_core::Error::Platform("MFT DATA 缓存大小溢出".into()))?;
        let mut out = vec![0u8; total];
        out[0..8].copy_from_slice(MFT_DATA_CACHE_MAGIC);
        out[8..12].copy_from_slice(&MFT_DATA_CACHE_VERSION.to_le_bytes());
        out[16..24].copy_from_slice(&(entries.len() as u64).to_le_bytes());
        out[24..32].copy_from_slice(&(runs.len() as u64).to_le_bytes());
        out[32..40].copy_from_slice(&(resident.len() as u64).to_le_bytes());
        out[40..48].copy_from_slice(&bytes_per_cluster.to_le_bytes());
        out[48..56].copy_from_slice(&usn_journal_id.to_le_bytes());
        out[56..64].copy_from_slice(&usn_next.to_le_bytes());
        let mut p = MFT_DATA_HEADER_LEN;
        for e in &entries {
            out[p..p + 8].copy_from_slice(&e.frn.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&e.size.to_le_bytes());
            out[p + 16..p + 24].copy_from_slice(&e.mtime_ft.to_le_bytes());
            out[p + 24..p + 28].copy_from_slice(&e.attrs.to_le_bytes());
            out[p + 28] = e.flags;
            out[p + 29] = e.reason;
            out[p + 32..p + 36].copy_from_slice(&e.run_off.to_le_bytes());
            out[p + 36..p + 40].copy_from_slice(&e.run_len.to_le_bytes());
            out[p + 40..p + 44].copy_from_slice(&e.res_off.to_le_bytes());
            out[p + 44..p + 48].copy_from_slice(&e.res_len.to_le_bytes());
            p += MFT_DATA_ENTRY_LEN;
        }
        for &(lcn, len) in &runs {
            out[p..p + 8].copy_from_slice(&lcn.to_le_bytes());
            out[p + 8..p + 16].copy_from_slice(&len.to_le_bytes());
            p += 16;
        }
        out[p..].copy_from_slice(&resident);
        Ok(out)
    }

    pub fn decode_mft_data_cache(bytes: &[u8]) -> findx2_core::Result<MftDataCache> {
        let bad = |m: &str| findx2_core::Error::Platform(format!("MFT DATA 缓存无效：{m}"));
        let header = decode_mft_data_cache_header(bytes)?;
        let expected = header.expected_len().ok_or_else(|| bad("size overflow"))?;
        if bytes.len() != expected {
            return Err(bad("文件长度与头不符"));
        }
        let count = header.entries;
        let runs_count = header.runs;
        let resident_len = header.resident_len;
        let bytes_per_cluster = header.bytes_per_cluster;
        let usn_journal_id = header.usn_journal_id;
        let usn_next = header.usn_next;
        let entries_end = MFT_DATA_HEADER_LEN + count * MFT_DATA_ENTRY_LEN;
        let runs_end = entries_end + runs_count * 16;
        let mut entries = Vec::with_capacity(count);
        let mut prev_frn: Option<u64> = None;
        for i in 0..count {
            let p = MFT_DATA_HEADER_LEN + i * MFT_DATA_ENTRY_LEN;
            let e = MftDataEntry {
                frn: u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap()),
                size: u64::from_le_bytes(bytes[p + 8..p + 16].try_into().unwrap()),
                mtime_ft: u64::from_le_bytes(bytes[p + 16..p + 24].try_into().unwrap()),
                attrs: u32::from_le_bytes(bytes[p + 24..p + 28].try_into().unwrap()),
                flags: bytes[p + 28],
                reason: bytes[p + 29],
                run_off: u32::from_le_bytes(bytes[p + 32..p + 36].try_into().unwrap()),
                run_len: u32::from_le_bytes(bytes[p + 36..p + 40].try_into().unwrap()),
                res_off: u32::from_le_bytes(bytes[p + 40..p + 44].try_into().unwrap()),
                res_len: u32::from_le_bytes(bytes[p + 44..p + 48].try_into().unwrap()),
            };
            if let Some(prev) = prev_frn {
                if e.frn <= prev {
                    return Err(bad("条目未按 FRN 严格递增"));
                }
            }
            prev_frn = Some(e.frn);
            if (e.run_off as usize).saturating_add(e.run_len as usize) > runs_count {
                return Err(bad("run 索引越界"));
            }
            if (e.res_off as usize).saturating_add(e.res_len as usize) > resident_len {
                return Err(bad("resident 索引越界"));
            }
            entries.push(e);
        }
        let mut runs = Vec::with_capacity(runs_count);
        for i in 0..runs_count {
            let p = entries_end + i * 16;
            runs.push((
                u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap()),
                u64::from_le_bytes(bytes[p + 8..p + 16].try_into().unwrap()),
            ));
        }
        let resident = bytes[runs_end..runs_end + resident_len].to_vec();
        Ok(MftDataCache {
            bytes_per_cluster,
            usn_journal_id,
            usn_next,
            entries,
            runs,
            resident,
        })
    }

    /// 从一块连续的 MFT 原始字节中挑出 wanted FRN 的 `$DATA` 记录：
    /// 按记录大小切分、逐条 apply_fixups、用 (seq, ordinal) 组成 FRN 过滤后解析。
    /// 纯内存函数，scan_mft_data_wanted 按 extent/64MB 块调用。
    fn parse_mft_buffer_wanted(
        buf: &mut [u8],
        base_ordinal: u64,
        record_size: usize,
        bytes_per_cluster: u64,
        wanted: &std::collections::HashSet<u64>,
    ) -> Vec<MftDataRecord> {
        if record_size == 0 || buf.len() < record_size {
            return Vec::new();
        }
        let usable = buf.len() / record_size * record_size;
        buf[..usable]
            .par_chunks_exact_mut(record_size)
            .enumerate()
            .filter_map(|(i, rec)| {
                let ord = base_ordinal + i as u64;
                if ord == 0 {
                    return None;
                }
                if !apply_fixups(rec) {
                    return None;
                }
                let seq = u16::from_le_bytes([rec[0x10], rec[0x11]]) as u64;
                let fid = (seq << 48) | ord;
                if !wanted.contains(&fid) {
                    return None;
                }
                parse_mft_data_record(rec, ord, bytes_per_cluster)
            })
            .collect()
    }

    /// 整卷扫一遍 `$MFT`，只为 `wanted` 中的 FRN 生成 `$DATA` 记录。
    /// 与 `file_lcn_map` 一样需要管理员/SYSTEM；失败返回 Err，调用方不启用缓存。
    pub fn scan_mft_data_wanted(
        root: &str,
        wanted: &std::collections::HashSet<u64>,
    ) -> findx2_core::Result<(Vec<MftDataRecord>, u64, u64)> {
        let (jid0, _, next0) = crate::query_journal_state(root).unwrap_or((0, 0, 0));
        if wanted.is_empty() {
            return Ok((Vec::new(), jid0, next0.max(0) as u64));
        }
        let vol_h = open_volume(root)?;
        let setup = (|| -> findx2_core::Result<(u64, usize, u64)> {
            unsafe {
                let mut buf = vec![0u8; size_of::<NTFS_VOLUME_DATA_BUFFER>() + 256];
                let mut ret: u32 = 0;
                DeviceIoControl(
                    vol_h,
                    FSCTL_GET_NTFS_VOLUME_DATA,
                    None,
                    0,
                    Some(buf.as_mut_ptr() as _),
                    buf.len() as u32,
                    Some(&mut ret),
                    None,
                )
                .map_err(w2e("MFT DATA 缓存读卷信息"))?;
                let vd = &*(buf.as_ptr() as *const NTFS_VOLUME_DATA_BUFFER);
                let bpc = vd.BytesPerCluster as u64;
                let mft_off = vd.MftStartLcn as u64 * bpc;
                let mut np: i64 = 0;
                SetFilePointerEx(vol_h, mft_off as i64, Some(&mut np), FILE_BEGIN)
                    .map_err(w2e("MFT DATA record_size seek"))?;
                let mut probe = vec![0u8; 4096];
                let mut got: u32 = 0;
                ReadFile(vol_h, Some(probe.as_mut_slice()), Some(&mut got), None)
                    .map_err(w2e("MFT DATA record_size 读"))?;
                let alloc = u32::from_le_bytes(probe[0x1C..0x20].try_into().unwrap()) as usize;
                let rs = if (MIN_RECORD_SIZE..=MAX_RECORD_SIZE).contains(&alloc) {
                    alloc
                } else {
                    1024
                };
                Ok((bpc, rs, mft_off))
            }
        })();
        let (bytes_per_cluster, record_size, mft_offset) = match setup {
            Ok(v) => v,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(vol_h);
                }
                return Err(e);
            }
        };
        let mut extents = match open_mft(vol_h, root) {
            Ok(mft_h) => {
                let e = retrieval_extents(mft_h);
                unsafe {
                    let _ = CloseHandle(mft_h);
                }
                e?
            }
            Err(_) => match read_extents_record0(vol_h, mft_offset, bytes_per_cluster) {
                Ok(e) => e,
                Err(e) => {
                    unsafe {
                        let _ = CloseHandle(vol_h);
                    }
                    return Err(e);
                }
            },
        };
        extents.sort_by_key(|r| r.0);
        let records_per_cluster = (bytes_per_cluster / record_size as u64).max(1);
        let mut out: Vec<MftDataRecord> = Vec::new();
        let mut buf = vec![0u8; READ_BUF_SIZE];
        for &(start_vcn, lcn, len_clusters) in &extents {
            let mut remaining = len_clusters * bytes_per_cluster;
            let ext_offset = lcn * bytes_per_cluster;
            let mut vcn = start_vcn;
            loop {
                if remaining == 0 {
                    break;
                }
                let to_read = std::cmp::min(buf.len() as u64, remaining) as usize;
                let mut got: u32 = 0;
                let ok_read = unsafe {
                    let mut np: i64 = 0;
                    SetFilePointerEx(vol_h, ext_offset as i64 + (len_clusters * bytes_per_cluster - remaining) as i64, Some(&mut np), FILE_BEGIN).is_ok()
                        && ReadFile(vol_h, Some(&mut buf[..to_read]), Some(&mut got), None).is_ok()
                };
                if !ok_read || got == 0 {
                    break;
                }
                let got = got as usize;
                remaining -= got as u64;
                if got < record_size {
                    break;
                }
                let usable = got / record_size * record_size;
                let base = vcn * records_per_cluster;
                let parts = parse_mft_buffer_wanted(
                    &mut buf[..usable],
                    base,
                    record_size,
                    bytes_per_cluster,
                    wanted,
                );
                out.extend(parts);
                vcn += usable as u64 / bytes_per_cluster.max(1);
                if got < to_read {
                    break;
                }
            }
        }
        unsafe {
            let _ = CloseHandle(vol_h);
        }
        let (jid1, _first1, next1) = crate::query_journal_state(root).unwrap_or((0, 0, 0));
        if jid0 == 0 || jid0 != jid1 {
            return Err(findx2_core::Error::Platform(
                "MFT DATA 缓存需要可用的 USN Journal".into(),
            ));
        }
        if next0 != next1 {
            // 扫描期间卷上有无关写入很正常（尤其 C:）；只把涉及 wanted 的 FRN
            // 从结果剔除，其余快照依然一致，缓存水位记到 next1 供加载时继续对账。
            let dirty = crate::read_usn_changed_frns(root, jid1, next0, next1)?;
            if !dirty.is_empty() {
                out.retain(|r| !dirty.contains(&r.file_id));
            }
        }
        out.sort_by_key(|r| r.file_id);
        out.dedup_by_key(|r| r.file_id);
        Ok((out, jid1, next1.max(0) as u64))
    }

    /// 扫描并原子写出 `mft-data-X.bin`；返回写入的条目数。
    pub fn write_mft_data_cache(
        root: &str,
        wanted: &std::collections::HashSet<u64>,
        path: &std::path::Path,
    ) -> findx2_core::Result<usize> {
        let (records, jid, next) = scan_mft_data_wanted(root, wanted)?;
        let bytes = encode_mft_data_cache(&records, bytes_per_cluster_of(root)?, jid, next)?;
        let tmp = path.with_extension("bin.tmp");
        std::fs::write(&tmp, &bytes).map_err(findx2_core::Error::Io)?;
        std::fs::rename(&tmp, path).map_err(findx2_core::Error::Io)?;
        Ok(records.len())
    }

    fn bytes_per_cluster_of(root: &str) -> findx2_core::Result<u64> {
        let h = open_volume(root)?;
        let r = unsafe {
            let mut buf = vec![0u8; size_of::<NTFS_VOLUME_DATA_BUFFER>() + 256];
            let mut ret: u32 = 0;
            DeviceIoControl(
                h,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some(buf.as_mut_ptr() as _),
                buf.len() as u32,
                Some(&mut ret),
                None,
            )
            .map_err(w2e("MFT DATA bpc 查询"))?;
            let vd = &*(buf.as_ptr() as *const NTFS_VOLUME_DATA_BUFFER);
            Ok(vd.BytesPerCluster as u64)
        };
        unsafe {
            let _ = CloseHandle(h);
        }
        r
    }

    /// 用 FRN 直接打开文件（`OpenFileById`），绕开整条目录树。
    ///
    /// 为什么值得：机械盘上冷 open 的耗时 98% 在路径解析——实测同一批 <4KB 文件，
    /// 跨目录 33.7ms/篇、同目录 5.2ms/篇（目录项进缓存后），而真正的数据读取只占
    /// 1–2%。每个路径组件都要在父目录的索引里查一次，而 FRN 早就在我们索引里，
    /// 直接交给卷就是一次定位。
    ///
    /// `hint` 可以是卷（`E:\`）或该卷上的目录：句柄只用来告诉系统「哪个卷」。
    pub fn open_file_by_id(hint: &str, frn: u64) -> findx2_core::Result<std::fs::File> {
        FileIdOpener::new(hint)?.open(frn)
    }

    /// 复用的 FRN 直读句柄。
    ///
    /// 每次调用都重开一次 hint 提示句柄的话，光是那次 open（卷/目录遍历）就要
    /// 几毫秒，直读反而比按路径 open 更慢——实测 10.1ms/篇 vs 0.15ms/篇。
    pub struct FileIdOpener {
        hint: HANDLE,
    }

    // 句柄本身可以在线程间传（内核对象带自己的引用计数，这里只读不写）。
    unsafe impl Send for FileIdOpener {}
    unsafe impl Sync for FileIdOpener {}

    impl FileIdOpener {
        pub fn new(hint_path: &str) -> findx2_core::Result<Self> {
            let wide: Vec<u16> = hint_path.encode_utf16().chain(Some(0)).collect();
            let h = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }
            .map_err(w2e("FRN 直读：打开卷/目录句柄"))?;
            if h.is_invalid() {
                return Err(findx2_core::Error::Platform(
                    "FRN 直读：hint 句柄为空".into(),
                ));
            }
            Ok(FileIdOpener { hint: h })
        }

        pub fn open(&self, frn: u64) -> findx2_core::Result<std::fs::File> {
            use std::os::windows::io::FromRawHandle;
            use windows::Win32::Storage::FileSystem::{
                FileIdType, OpenFileById, FILE_ID_DESCRIPTOR, FILE_FLAG_SEQUENTIAL_SCAN,
            };
            unsafe {
                let mut desc = FILE_ID_DESCRIPTOR::default();
                desc.dwSize = size_of::<FILE_ID_DESCRIPTOR>() as u32;
                desc.Type = FileIdType;
                desc.Anonymous.FileId = frn as i64;
                let h = OpenFileById(
                    self.hint,
                    &desc,
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    FILE_FLAG_SEQUENTIAL_SCAN,
                )
                .map_err(w2e("OpenFileById"))?;
                if h.is_invalid() {
                    return Err(findx2_core::Error::Platform(
                        "OpenFileById 返回空句柄".into(),
                    ));
                }
                Ok(std::fs::File::from_raw_handle(h.0 as _))
            }
        }
    }

    impl Drop for FileIdOpener {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.hint);
            }
        }
    }

    /// 一条（已还原 USA 的）MFT 记录里未命名 `$DATA` 的首个物理簇。
    ///
    /// - 常驻 `$DATA`（小文件）没有 LCN → `None`（这些文件本来就读得快）。
    /// - 首个 run 是稀疏/空洞（`offset_bytes == 0`）→ `None`（没有物理起点可排）。
    fn first_data_lcn(rec: &[u8]) -> Option<u64> {
        data_lcn_or_resident(rec).0
    }

    /// 首簇 + 「是否常驻」。
    ///
    /// 常驻 `$DATA`（典型 <700B，实测代码库里 4KB 以下约七成落在这里）没有
    /// runlist，`first_data_lcn` 只能返回 None，排序时就被甩到队尾按路径序读——
    /// 而这些恰恰是最该被搜到的小文件（配置、片段、短笔记）。它们的数据就存在
    /// MFT 记录体内，读取位置等于记录自身的物理簇，所以调用方可以用
    /// 「记录号 → VCN → LCN」把它也映射到卷内位序上。
    fn data_lcn_or_resident(rec: &[u8]) -> (Option<u64>, bool) {
        if rec.len() < 0x30 || &rec[0..4] != b"FILE" {
            return (None, false);
        }
        // 0x16: flags，bit0 = 记录在用。
        if u16::from_le_bytes(rec[0x16..0x18].try_into().unwrap()) & 1 == 0 {
            return (None, false);
        }
        let off = u16::from_le_bytes(rec[0x14..0x16].try_into().unwrap()) as usize;
        // 内部实现用 `?` 早退，外层统一折算成「没有物理起点」。
        fn scan(rec: &[u8], mut off: usize) -> Option<(Option<u64>, bool)> {
            while off + 8 <= rec.len() {
                let atype = u32::from_le_bytes(rec[off..off + 4].try_into().ok()?);
                if atype == 0 || atype == 0xFFFF_FFFF {
                    break;
                }
                let alen = u32::from_le_bytes(rec[off + 4..off + 8].try_into().ok()?) as usize;
                if alen < 24 || off + alen > rec.len() {
                    break;
                }
                // 0x80=$DATA，off+8=非驻留标志，off+9=名字长度（0=未命名主流）。
                if atype == 0x80 && rec[off + 9] == 0 {
                    // 常驻：数据就在记录体内，交给调用方按记录位置排序。
                    if rec[off + 8] == 0 {
                        return Some((None, true));
                    }
                    if rec[off + 8] != 1 {
                        return Some((None, false)); // 压缩/稀疏的非常规标志
                    }
                    return Some((first_run_lcn(rec, off, alen), false));
                }
                off += alen;
            }
            Some((None, false))
        }
        scan(rec, off).unwrap_or((None, false))
    }

    /// 非驻留属性 `off` 的首个 run 的物理簇（低 VCN 为 0 才算「文件起点」）。
    fn first_run_lcn(rec: &[u8], off: usize, alen: usize) -> Option<u64> {
        if alen < 0x40 {
            return None;
        }
        let lowest_vcn = u64::from_le_bytes(rec[off + 0x10..off + 0x18].try_into().ok()?);
        if lowest_vcn != 0 {
            return None;
        }
        let run_off = u16::from_le_bytes(rec[off + 0x20..off + 0x22].try_into().ok()?) as usize;
        let mut p = off + run_off;
        if p >= off + alen {
            return None;
        }
        let head = rec[p];
        let len_bytes = (head & 0x0F) as usize;
        let off_bytes = (head >> 4) as usize;
        if len_bytes == 0 || off_bytes == 0 || off_bytes > 8 {
            return None; // 空 run 或稀疏 run
        }
        p += 1 + len_bytes;
        if p + off_bytes > rec.len() {
            return None;
        }
        // 首个 run 的偏移是绝对值（相对 0），带符号小端。
        let mut v: i64 = 0;
        for k in 0..off_bytes {
            v |= (rec[p + k] as i64) << (8 * k);
        }
        if off_bytes < 8 && (rec[p + off_bytes - 1] & 0x80) != 0 {
            v |= !0i64 << (8 * off_bytes);
        }
        if v > 0 {
            Some(v as u64)
        } else {
            None
        }
    }

    /// 目录的索引分配位置（属性 `$INDEX_ALLOCATION`，0xA0）。
    ///
    /// 为什么目录也要位置：真正贵的不是读文件，是**打开目录**——实测跨目录冷 open
    /// 33.7ms/篇，同目录只要 5.2ms。要让目录项读取也变成顺序读，就得按目录自己在
    /// 卷上的位置排序，而不是按文件数据的位置。
    fn index_alloc_lcn(rec: &[u8]) -> Option<u64> {
        let mut off = u16::from_le_bytes(rec[0x14..0x16].try_into().ok()?) as usize;
        while off + 8 <= rec.len() {
            let atype = u32::from_le_bytes(rec[off..off + 4].try_into().ok()?);
            if atype == 0 || atype == 0xFFFF_FFFF {
                break;
            }
            let alen = u32::from_le_bytes(rec[off + 4..off + 8].try_into().ok()?) as usize;
            if alen < 24 || off + alen > rec.len() {
                break;
            }
            // 0xA0=$INDEX_ALLOCATION；只认未命名、非驻留的那份。
            if atype == 0xA0 && rec[off + 8] == 1 && rec[off + 9] == 0 {
                return first_run_lcn(rec, off, alen);
            }
            off += alen;
        }
        None
    }

    /// 记录号 → VCN → 物理簇（MFT 自身的 extent 表二分）。
    fn vcn_to_lcn(extents: &[(u64, u64, u64)], vcn: u64) -> Option<u64> {
        let i = extents.partition_point(|&(sv, _, _)| sv <= vcn);
        if i == 0 {
            return None;
        }
        let (sv, lcn, len) = extents[i - 1];
        if vcn < sv + len {
            Some(lcn + (vcn - sv))
        } else {
            None
        }
    }

    /// 一条记录在卷上的「读取位置」：文件看 `$DATA`，目录看 `$INDEX_ALLOCATION`，
    /// 拿不到独立位置（常驻/小目录）就退回记录自身所在的簇——三者同一坐标系，
    /// 可以直接混排。
    fn record_lcn(
        rec: &[u8],
        ord: u64,
        record_size: u64,
        bytes_per_cluster: u64,
        mft_extents: &[(u64, u64, u64)],
    ) -> Option<u64> {
        if rec.len() < 0x30 || &rec[0..4] != b"FILE" {
            return None;
        }
        let flags = u16::from_le_bytes(rec[0x16..0x18].try_into().ok()?);
        if flags & 1 == 0 {
            return None; // 已删除
        }
        let own = || {
            let vcn = ord * record_size / bytes_per_cluster.max(1);
            vcn_to_lcn(mft_extents, vcn)
        };
        if flags & 2 != 0 {
            // 目录：索引分配的物理位置；小目录的索引还在 $INDEX_ROOT（常驻）。
            return index_alloc_lcn(rec).or_else(own);
        }
        match data_lcn_or_resident(rec) {
            (Some(l), _) => Some(l),
            (None, true) => own(),
            (None, false) => None,
        }
    }

    pub fn scan_volume_extents(
        root: &str,
    ) -> findx2_core::Result<(
        Vec<RawEntry>,
        Vec<RawEntry>,
        Vec<usize>,
        Vec<usize>,
    )> {
        let vol_h = open_volume(root)?;
        // 卷信息：簇大小（VCN→字节换算）+ record size 探测 + MFT 起始偏移。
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
        let records_per_cluster = bytes_per_cluster as usize / record_size;
        if records_per_cluster == 0 {
            let _ = unsafe { CloseHandle(vol_h) };
            return Err(findx2_core::Error::Platform(
                "簇内记录数为 0，无法换算 VCN→记录号".to_string(),
            ));
        }

        // extent 来源：RETRIEVAL 优先（权威），失败则 record0 解析回退。
        let (extents, via) = match open_mft(vol_h, root) {
            Ok(mft_h) => {
                let e = retrieval_extents(mft_h)?;
                unsafe {
                    let _ = CloseHandle(mft_h);
                }
                (e, "retrieval")
            }
            Err(e) => {
                progress!("$MFT 句柄不可用（{e}），改用 record0 runlist 解析…");
                (read_extents_record0(vol_h, mft_offset, bytes_per_cluster)?, "record0")
            }
        };
        let mut extents = extents;
        extents.sort_by_key(|r| r.0);
        // LCN 去重：同一 LCN 只读一次。被跳过的 run 其 VCN 视为未覆盖，
        // 由下面的缺口扫描发现并用 ENUM 补尾（0x80 案：零位移 run 即属此类）。
        // 注意：必须在缺口扫描之前去重，否则幽灵 run 会掩盖缺口。
        {
            let mut seen = std::collections::HashSet::new();
            extents.retain(|&(_, lcn, _)| seen.insert(lcn));
        }
        // 逐 run 采样校验：LCN 指向全零/垃圾区的 run 直接判为缺口（2026-11-25 FRN diff 实证：
        // runs 14/15 段 200+MB 读出全零，VCN 链本身连续，runlist 条目不可信）。
        // 校验通过的 runs 才参与后续读取与缺口计算。
        let extents = validate_runs(
            vol_h,
            &extents,
            record_size,
            records_per_cluster as u64,
            bytes_per_cluster,
        );
        let total_bytes: u64 = extents.iter().map(|&(_, _, n)| n * bytes_per_cluster).sum();
        progress!(
            "MFT extent 直读（{via}）：{} 个 extent，共 {}MB，record_size={} …",
            extents.len(),
            total_bytes / (1024 * 1024),
            record_size
        );

        // end_vcn 自检 + 缺口扫描 → 尾部起点（记录号）。
        let tail_start_rec: Option<u64> = match read_mft_data_end_vcn(vol_h, mft_offset) {
            Ok(end_vcn) => {
                progress!("$DATA end_vcn={}（文件 {} 簇）", end_vcn, end_vcn + 1);
                let first_gap = first_uncovered_vcn(&extents);
                if first_gap <= end_vcn {
                    progress!(
                        "extent 覆盖到 VCN{}，缺口后（{} 条记录起）走 ENUM 补尾",
                        first_gap.saturating_sub(1),
                        first_gap * records_per_cluster as u64
                    );
                    Some(first_gap * records_per_cluster as u64)
                } else {
                    progress!("extent 覆盖完整，无需补尾");
                    None
                }
            }
            Err(e) => {
                progress!("end_vcn 自检跳过（{e}），按 extent 全量信任");
                None
            }
        };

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
                // 并行解析：纯函数，记录间无依赖。跳过 ordinal 0（$MFT 自身；ENUM 同样不含它）。
                let mut parsed: Vec<RawEntry> = buf[..usable]
                    .par_chunks_exact_mut(record_size)
                    .enumerate()
                    .filter_map(|(i, rec)| {
                        let ord = base_rec_no + i as u64;
                        if ord == 0 {
                            return None;
                        }
                        // 必须先还原 USA，否则跨扇区尾的 size/属性会被 USN 污染。
                        if !apply_fixups(rec) {
                            drop_count!(bad_fixup);
                            return None;
                        }
                        parse_mft_record_full(rec, ord)
                    })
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

        // 尾部补齐：从缺口 FRN 起 ENUM（天然断点续扫），size=0/fast 时间戳，调用方回填。
        // 去重：bulk 已含的 FRN 不再追加（覆盖段重叠时保 bulk：自带完整元数据）。
        // （正常情况二者按 VCN/FRN 天然不交；该集合只在重叠边界生效。）
        let mut tail_file_idx = Vec::new();
        let mut tail_dir_idx = Vec::new();
        if let Some(start_frn) = tail_start_rec {
            progress!("ENUM 补尾：从 FRN {start_frn} 起…");
            let (mut tfiles, mut tdirs) = crate::scan_volume_from_frn(root, start_frn)?;
            progress!(
                "ENUM 补尾完成：文件 {}，目录 {}。",
                tfiles.len(),
                tdirs.len()
            );
            let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
            for e in files.iter().chain(dirs.iter()) {
                seen.insert(e.file_id);
            }
            let f0 = files.len();
            files.extend(tfiles.into_iter().filter(|e| seen.insert(e.file_id)));
            for i in f0..files.len() {
                tail_file_idx.push(i);
            }
            let d0 = dirs.len();
            dirs.extend(tdirs.into_iter().filter(|e| seen.insert(e.file_id)));
            for i in d0..dirs.len() {
                tail_dir_idx.push(i);
            }
            progress!(
                "尾部去重后新增：文件 {}，目录 {}。",
                tail_file_idx.len(),
                tail_dir_idx.len()
            );
        }

        resolve_attribute_list_sizes(vol_h, &extents, bytes_per_cluster, record_size, &mut files);
        unsafe {
            let _ = CloseHandle(vol_h);
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            let g = |v: &std::sync::atomic::AtomicU64| v.load(Relaxed);
            progress!(
                "extent 解析丢弃统计：bad_magic={} zero_seq={} not_in_use={} header_mismatch={} no_si_with_fn={} no_fn={} empty_name={} dot_name={}",
                g(&DROP_STATS.bad_magic),
                g(&DROP_STATS.zero_seq),
                g(&DROP_STATS.not_in_use),
                g(&DROP_STATS.header_mismatch),
                g(&DROP_STATS.no_si_with_fn),
                g(&DROP_STATS.no_fn),
                g(&DROP_STATS.empty_name),
                g(&DROP_STATS.dot_name)
            );
        }
        progress!(
            "MFT extent 直读完成：文件 {}，目录 {}（尾部待回填文件 {}，目录 {}）。",
            files.len(),
            dirs.len(),
            tail_file_idx.len(),
            tail_dir_idx.len()
        );
        Ok((files, dirs, tail_file_idx, tail_dir_idx))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fixup_restores_size_crossing_sector_tail() {
            // 回归 2.5.14/15：$DATA 非驻留 real size（8B）跨 510..512 时，
            // 高 16 位会被扇区尾的 USN 覆盖，值变成几十 PiB。
            let mut rec = vec![0u8; 1024];
            rec[0..4].copy_from_slice(b"FILE");
            rec[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // USA offset
            rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // USN + 2 sectors
            rec[504..512].copy_from_slice(&3593u64.to_le_bytes());
            rec[0x30..0x32].copy_from_slice(&0x1234u16.to_le_bytes()); // USN
            rec[0x32..0x34].copy_from_slice(&0u16.to_le_bytes()); // saved 510..512
            rec[0x34..0x36].copy_from_slice(&0u16.to_le_bytes()); // saved 1022..1024

            // 模拟磁盘上的记录：两个扇区尾都写成 USN。
            rec[510..512].copy_from_slice(&0x1234u16.to_le_bytes());
            rec[1022..1024].copy_from_slice(&0x1234u16.to_le_bytes());
            assert!(
                u64::from_le_bytes(rec[504..512].try_into().unwrap()) > (1u64 << 50),
                "未还原 USA 时 size 应被 USN 污染成异常大"
            );

            assert!(apply_fixups(&mut rec));
            assert_eq!(
                u64::from_le_bytes(rec[504..512].try_into().unwrap()),
                3593
            );
        }

        #[test]
        fn fixup_rejects_wrong_sequence() {
            let mut rec = vec![0u8; 1024];
            rec[0..4].copy_from_slice(b"FILE");
            rec[4..6].copy_from_slice(&0x30u16.to_le_bytes());
            rec[6..8].copy_from_slice(&3u16.to_le_bytes());
            rec[0x30..0x32].copy_from_slice(&7u16.to_le_bytes());
            rec[510..512].copy_from_slice(&8u16.to_le_bytes()); // mismatch
            rec[1022..1024].copy_from_slice(&7u16.to_le_bytes());
            assert!(!apply_fixups(&mut rec));
        }

        #[test]
        fn mft_path_keeps_drive_colon() {
            // 回归：冒号丢失会拼出 "C\$MFT"（盘符相对路径）→ CreateFileW 0x03。
            for v in ["C:", "C", "c:", "\\\\.\\C:", "\\\\.\\C", "C:\\"] {
                assert_eq!(mft_path_for_volume(v), "C:\\$MFT", "input={v}");
            }
            assert_eq!(mft_path_for_volume("D:"), "D:\\$MFT");
        }

        #[test]
        fn sample_points_spread_across_run() {
            // 回归：采样点必须 spread 到 run 的首/中/尾簇（曾全挤在头部 4K 内）。
            // 法医向量：vcn=818048 lcn=210652292 len=51228簇，rpc=4，bpc=4096。
            let pts = sample_points(818048, 210652292, 51228, 4, 4096);
            assert_eq!(pts[0], (3272192, 862831788032)); // head
            assert_eq!(pts[1], ((818048 + 25614) * 4, 862831788032 + 25614 * 4096)); // mid
            assert_eq!(pts[2], ((818048 + 51227) * 4, 862831788032 + 51227 * 4096)); // tail
            // 退化 run（len=1）：三点重合，不越界。
            let one = sample_points(1151297, 202521239, 1, 4, 4096);
            assert_eq!(one[0], one[1]);
            assert_eq!(one[1], one[2]);
        }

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
            // 记录头 flags：bit0 在用，bit1 目录（与真实 NTFS 一致；SI attrs 可能缺 DIRECTORY 位）
            let rec_flags: u16 = if !in_use {
                0
            } else if is_dir {
                0x03
            } else {
                0x01
            };
            b[22..24].copy_from_slice(&rec_flags.to_le_bytes());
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
        fn first_gap_found_and_tail_start() {
            // 连续覆盖 → 缺口在末尾之后
            assert_eq!(first_uncovered_vcn(&[(0, 10, 100), (100, 20, 50)]), 150);
            // 中间空洞 → 缺口在空洞起点
            assert_eq!(first_uncovered_vcn(&[(0, 10, 100), (200, 30, 50)]), 100);
            // 空表 → 从 0 开始（全量 ENUM）
            assert_eq!(first_uncovered_vcn(&[]), 0);
            // 重叠 run 不影响缺口判定（取 max 推进）
            assert_eq!(first_uncovered_vcn(&[(0, 10, 100), (50, 11, 100)]), 150);
        }

        #[test]
        fn fn_fallback_recovers_record_without_si() {
            // 无 SI 但有 $FILE_NAME：用 FN 时间戳/flags 兜底，不丢弃。
            let mut rec = synthetic_record(300, 9, true, "nofile.txt", 1, 5, false, 42);
            // 把 SI 的 type 改掉（模拟缺失），保留 FN。
            rec[48..52].copy_from_slice(&0xB0u32.to_le_bytes());
            let e = parse_mft_record_full(&rec, 300).expect("FN 兜底应解析");
            assert_eq!(e.name, "nofile.txt");
            assert_eq!(e.size, 42);
            assert!(!e.is_dir);
        }

        #[test]
        fn dir_detected_without_si_directory_bit() {
            // 真实卷行为：大量目录 SI attrs 缺 0x10（如根目录 attrs=0x6），
            // 靠记录头目录位 + $INDEX_ROOT 识别。
            let mut rec = synthetic_record(200, 5, true, "realdir", 1, 5, false, 0);
            // 把它改成"目录但 SI 无 0x10、记录头有目录位"：
            rec[22..24].copy_from_slice(&0x03u16.to_le_bytes());
            // SI attrs 清掉 0x10（模拟真实卷）
            let mut off = 48usize;
            assert_eq!(u32::from_le_bytes(rec[off..off + 4].try_into().unwrap()), 0x10);
            rec[off + 24 + 32..off + 24 + 36].copy_from_slice(&0x06u32.to_le_bytes());
            // 再补一个最小 $INDEX_ROOT（type 0x90，常驻空内容）
            let mut end = off;
            while end + 8 <= 1024 {
                let at = u32::from_le_bytes(rec[end..end + 4].try_into().unwrap());
                if at == 0xFFFF_FFFF {
                    break;
                }
                let al = u32::from_le_bytes(rec[end + 4..end + 8].try_into().unwrap()) as usize;
                end += al.max(8);
            }
            if end + 24 <= 1024 {
                rec[end..end + 4].copy_from_slice(&0x90u32.to_le_bytes());
                rec[end + 4..end + 8].copy_from_slice(&24u32.to_le_bytes());
                // non-res/name_len/csize/coff 均为 0（vec 初始化即 0）：常驻、无名、空内容。
                rec[end + 16..end + 20].copy_from_slice(&0u32.to_le_bytes());
                rec[end + 20..end + 22].copy_from_slice(&24u16.to_le_bytes());
            }
            let e = parse_mft_record_full(&rec, 200).expect("目录应被识别");
            assert!(e.is_dir, "记录头目录位 + INDEX_ROOT 必须判为目录");
            // 只剩 INDEX_ROOT（清掉记录头目录位）也必须是目录
            rec[22..24].copy_from_slice(&0x01u16.to_le_bytes());
            let e2 = parse_mft_record_full(&rec, 200).expect("目录应被识别");
            assert!(e2.is_dir, "仅 INDEX_ROOT 也必须判为目录");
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

        fn attr_record_header(ord: u32, seq: u16) -> Vec<u8> {
            let mut b = vec![0u8; 1024];
            b[0..4].copy_from_slice(b"FILE");
            b[16..18].copy_from_slice(&seq.to_le_bytes());
            b[22..24].copy_from_slice(&1u16.to_le_bytes());
            b[44..48].copy_from_slice(&ord.to_le_bytes());
            b[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
            b
        }

        fn attr_list_record(fref: u64) -> Vec<u8> {
            let mut b = attr_record_header(10, 3);
            let off = 0x38usize;
            b[off..off + 4].copy_from_slice(&0x20u32.to_le_bytes());
            let alen = 0x18 + 0x20;
            b[off + 4..off + 6].copy_from_slice(&(alen as u16).to_le_bytes());
            b[off + 8] = 0;
            b[off + 16..off + 20].copy_from_slice(&0x20u32.to_le_bytes());
            b[off + 20..off + 22].copy_from_slice(&0x18u16.to_le_bytes());
            let c = off + 0x18;
            b[c..c + 4].copy_from_slice(&0x80u32.to_le_bytes());
            b[c + 4..c + 6].copy_from_slice(&0x20u16.to_le_bytes());
            b[c + 6] = 0;
            b[c + 8..c + 16].copy_from_slice(&0u64.to_le_bytes());
            b[c + 16..c + 24].copy_from_slice(&fref.to_le_bytes());
            b[off + alen..off + alen + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            b
        }

        fn data_ext_record(ord: u32, seq: u16, size: u64, allocated: u64) -> Vec<u8> {
            let mut b = attr_record_header(ord, seq);
            let off = 0x38usize;
            b[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
            b[off + 4..off + 6].copy_from_slice(&0x48u16.to_le_bytes());
            b[off + 8] = 1;
            b[off + 9] = 0;
            b[off + 0x28..off + 0x30].copy_from_slice(&allocated.to_le_bytes());
            b[off + 0x30..off + 0x38].copy_from_slice(&size.to_le_bytes());
            b[off + 0x48..off + 0x4C].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            b
        }

        #[test]
        fn mft_data_resident_nonresident_and_codec_roundtrip() {
            // 常驻：数据直接取自 MFT 记录，size/attrs/mtime 与元数据解析一致。
            let rec = synthetic_record(42, 7, true, "hello.txt", 1, 5, false, 12);
            let d = parse_mft_data_record(&rec, 42, 4096).expect("常驻应解析");
            assert_eq!(d.file_id, (7u64 << 48) | 42);
            assert_eq!(d.size, 12);
            assert_eq!(d.attrs, 0x20);
            assert_eq!(d.mtime_ft, 133_000_000_000_000_000);
            assert_eq!(d.reason_code, 0);
            assert_eq!(d.resident.as_ref().unwrap().len(), 12);
            assert!(d.runs.is_empty());

            // 非驻留：两段 run（3 簇 + 增量 +2 后的 2 簇），覆盖 VCN 0..=4。
            let mut nr = synthetic_record(77, 4, true, "big.txt", 1, 5, false, 0);
            let mut off = 48usize;
            loop {
                let at = u32::from_le_bytes(nr[off..off + 4].try_into().unwrap());
                if at == 0x80 {
                    break;
                }
                let al = u32::from_le_bytes(nr[off + 4..off + 8].try_into().unwrap()) as usize;
                off += al;
            }
            nr[off + 8] = 1;
            nr[off + 0x0c..off + 0x0e].copy_from_slice(&0u16.to_le_bytes());
            nr[off + 0x10..off + 0x18].copy_from_slice(&0u64.to_le_bytes()); // lowest_vcn
            nr[off + 0x18..off + 0x20].copy_from_slice(&4u64.to_le_bytes()); // highest_vcn
            nr[off + 0x20..off + 0x22].copy_from_slice(&0x40u16.to_le_bytes());
            let real: u64 = 5 * 4096 - 100;
            nr[off + 0x28..off + 0x30].copy_from_slice(&(5 * 4096u64).to_le_bytes());
            nr[off + 0x30..off + 0x38].copy_from_slice(&real.to_le_bytes());
            nr[off + 0x38..off + 0x40].copy_from_slice(&real.to_le_bytes());
            nr[off + 0x40..off + 0x46].copy_from_slice(&[0x11, 3, 5, 0x11, 2, 2]);
            nr[off + 4..off + 8].copy_from_slice(&0x46u32.to_le_bytes());
            let d2 = parse_mft_data_record(&nr, 77, 4096).expect("非驻留应解析");
            assert_eq!(d2.reason_code, 0, "reason={}", d2.reason());
            assert_eq!(d2.size, real);
            assert_eq!(d2.runs, vec![(5, 3), (7, 2)]);
            assert!(d2.resident.is_none());

            // 压缩/稀疏/分片：必须标记 unsupported 且不携带数据。
            let mut bad = nr.clone();
            bad[off + 0x0c..off + 0x0e].copy_from_slice(&1u16.to_le_bytes());
            let b = parse_mft_data_record(&bad, 77, 4096).unwrap();
            assert_eq!(b.reason_code, 5);
            assert!(b.runs.is_empty());
            let mut sparse = nr.clone();
            sparse[off + 0x40..off + 0x42].copy_from_slice(&[0x01, 3]);
            let s = parse_mft_data_record(&sparse, 77, 4096).unwrap();
            assert_eq!(s.reason_code, 7);
            let mut multi = nr.clone();
            multi[off + 0x10..off + 0x18].copy_from_slice(&1u64.to_le_bytes());
            let m = parse_mft_data_record(&multi, 77, 4096).unwrap();
            assert_eq!(m.reason_code, 8);

            // 编码/解码往返：FRN 升序、resident/run 池偏移与 reason 都保持。
            let unsupported = MftDataRecord {
                file_id: (9u64 << 48) | 99,
                size: 0,
                mtime_ft: 0,
                attrs: 0,
                resident: None,
                runs: vec![],
                reason_code: 3,
            };
            let blob = encode_mft_data_cache(&[d2.clone(), d.clone(), unsupported.clone()], 4096, 11, 222)
                .expect("encode");
            let cache = decode_mft_data_cache(&blob).expect("decode");
            assert_eq!(cache.len(), 3);
            assert_eq!(cache.usn_watermark(), (11, 222));
            assert_eq!(cache.bytes_per_cluster(), 4096);
            let header = decode_mft_data_cache_header(&blob).expect("header");
            assert_eq!(header.entries, 3);
            assert_eq!(header.bytes_per_cluster, 4096);
            assert_eq!((header.usn_journal_id, header.usn_next), (11, 222));
            assert_eq!(header.expected_len(), Some(blob.len()));
            assert!(decode_mft_data_cache_header(&blob[..63]).is_err());
            let mut badmagic = blob.clone();
            badmagic[0] = b'X';
            assert!(decode_mft_data_cache_header(&badmagic).is_err());
            let mut badversion = blob.clone();
            badversion[8] ^= 1;
            assert!(decode_mft_data_cache_header(&badversion).is_err());
            let mut zerobpc = blob.clone();
            zerobpc[40..48].fill(0);
            assert!(decode_mft_data_cache_header(&zerobpc).is_err());
            let e1 = cache.find(d.file_id).unwrap();
            assert!(e1.is_resident());
            assert_eq!(cache.resident_bytes(e1).unwrap().len(), 12);
            let e2 = cache.find(d2.file_id).unwrap();
            assert!(!e2.is_resident());
            assert_eq!(cache.runs_for(e2).unwrap(), &[(5, 3), (7, 2)]);
            let e3 = cache.find(unsupported.file_id).unwrap();
            assert!(e3.is_unsupported());
            assert_eq!(e3.reason(), "attribute_list");
            assert!(cache.find(12345).is_none());

            // 截断/坏 magic/乱序必须拒绝。
            assert!(decode_mft_data_cache(&blob[..blob.len() - 1]).is_err());
            assert!(decode_mft_data_cache(&badmagic).is_err());
        }

        /// 把 synthetic_record 改造成带合法 USA（512B×2 扇区）的磁盘原始记录。
        fn with_fixups(mut rec: Vec<u8>) -> Vec<u8> {
            assert_eq!(rec.len(), 1024);
            let mut shifted = vec![0u8; 1024];
            shifted[..48].copy_from_slice(&rec[..48]);
            shifted[56..1024].copy_from_slice(&rec[48..1016]);
            rec = shifted;
            rec[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
            rec[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // usa_off
            rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // usa_count
            let usn = [0x5Au8, 0xA5];
            rec[0x30..0x32].copy_from_slice(&usn);
            let end1 = rec[510..512].to_vec();
            let end2 = rec[1022..1024].to_vec();
            rec[0x32..0x34].copy_from_slice(&end1);
            rec[0x34..0x36].copy_from_slice(&end2);
            rec[510..512].copy_from_slice(&usn);
            rec[1022..1024].copy_from_slice(&usn);
            rec
        }

        #[test]
        fn mft_buffer_wanted_filters_by_frn_and_applies_fixups() {
            let mut buf = Vec::new();
            buf.extend_from_slice(&with_fixups(synthetic_record(
                40, 2, true, "skip.txt", 1, 5, false, 7,
            )));
            buf.extend_from_slice(&with_fixups(synthetic_record(
                41, 3, true, "keep.txt", 1, 5, false, 12,
            )));
            let mut broken = with_fixups(synthetic_record(
                42, 4, true, "badfix.txt", 1, 5, false, 5,
            ));
            broken[1023] ^= 0xFF; // 破坏末尾 USA 校验
            buf.extend_from_slice(&broken);
            let wanted: std::collections::HashSet<u64> = [
                (3u64 << 48) | 41,
                (4u64 << 48) | 42,
            ]
            .into_iter()
            .collect();
            let out = parse_mft_buffer_wanted(&mut buf, 40, 1024, 4096, &wanted);
            assert_eq!(out.len(), 1, "仅 ordinal 41 有效且被 wanted 命中");
            assert_eq!(out[0].file_id, (3u64 << 48) | 41);
            assert_eq!(out[0].size, 12);
            assert_eq!(out[0].reason_code, 0);
            assert_eq!(out[0].resident.as_ref().unwrap().len(), 12);
        }

        #[test]
        fn attribute_list_points_to_extension_data_size() {
            let fref = (7u64 << 48) | 42;
            let base = attr_list_record(fref);
            assert_eq!(resident_attribute_list_data_refs(&base), vec![fref]);
            let ext = data_ext_record(42, 7, 123_456, 4096);
            assert_eq!(unnamed_data_size(&ext), Some((123_456, 4096)));
            assert!(extension_record_matches(&ext, 42, 7));
            assert!(!extension_record_matches(&ext, 42, 8));
        }
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub fn file_lcn_map(_root: &str) -> findx2_core::Result<Vec<(u64, u64)>> {
    Err(findx2_core::Error::Platform(
        "findx2-windows 仅在 Windows 上可用".into(),
    ))
}

#[cfg(not(windows))]
pub fn scan_volume_extents(
    _root: &str,
) -> findx2_core::Result<(
    Vec<findx2_core::RawEntry>,
    Vec<findx2_core::RawEntry>,
    Vec<usize>,
    Vec<usize>,
)> {
    Err(findx2_core::Error::Platform(
        "findx2-windows 仅在 Windows 上可用".into(),
    ))
}

#[cfg(not(windows))]
pub fn open_file_by_id(_hint: &str, _frn: u64) -> findx2_core::Result<std::fs::File> {
    Err(findx2_core::Error::Platform(
        "findx2-windows 仅在 Windows 上可用".into(),
    ))
}

/// 非 Windows 占位：接口与 Windows 实现一致，构造即返回 Platform 错误。
#[cfg(not(windows))]
pub struct FileIdOpener;

#[cfg(not(windows))]
impl FileIdOpener {
    pub fn new(_hint_path: &str) -> findx2_core::Result<Self> {
        Err(findx2_core::Error::Platform(
            "findx2-windows 仅在 Windows 上可用".into(),
        ))
    }

    pub fn open(&self, _frn: u64) -> findx2_core::Result<std::fs::File> {
        Err(findx2_core::Error::Platform(
            "findx2-windows 仅在 Windows 上可用".into(),
        ))
    }
}
