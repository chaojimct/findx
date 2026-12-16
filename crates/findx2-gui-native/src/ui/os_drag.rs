//! 拖出到资源管理器：用 CF_HDROP（SHCreateDataObject）+ IDropSource 在后台 STA
//! 线程跑 DoDragDrop，允许效果固定为 COPY（拖出始终是复制语义，不改动原文件）。
//! 应用内拖拽（FileDragPayload）不受影响；失败静默回退内部拖拽。
use std::sync::atomic::{AtomicBool, Ordering};

static OS_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 尝试启动一次系统拖放（后台线程，非阻塞）。已在拖放中/空列表/归档虚拟路径时忽略。
pub fn begin_os_drag(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    if std::env::var_os("FINDX_DISABLE_OS_DRAG").is_some() {
        return;
    }
    // 只拖真实存在的本机路径（归档合成路径不参与）。
    let paths: Vec<String> = paths
        .into_iter()
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    if paths.is_empty() {
        return;
    }
    if OS_DRAG_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    std::thread::spawn(move || {
        let result = platform::drag_copy(paths);
        if let Err(error) = result {
            eprintln!("[findx-os-drag] {error}");
        }
        OS_DRAG_ACTIVE.store(false, Ordering::Release);
    });
}

#[cfg(windows)]
mod platform {
    use windows::core::{implement, BOOL, HRESULT};
    use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
    use windows::Win32::System::Ole::{
        DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize, DROPEFFECT,
        DROPEFFECT_COPY, DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        IShellFolder, SHBindToParent, SHCreateDataObject, SHParseDisplayName,
    };
    use windows::core::PCWSTR;

    const S_OK: HRESULT = HRESULT(0);
    const DRAGDROP_S_DROP: HRESULT = HRESULT(0x00040100);
    const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x00040101);
    const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = HRESULT(0x00040102);
    const MK_LBUTTON: u32 = 0x0001;

    #[implement(IDropSource)]
    struct DropSource;

    impl IDropSource_Impl for DropSource_Impl {
        fn QueryContinueDrag(
            &self,
            f_escape_pressed: BOOL,
            grf_key_state: MODIFIERKEYS_FLAGS,
        ) -> HRESULT {
            if f_escape_pressed.as_bool() {
                DRAGDROP_S_CANCEL
            } else if grf_key_state.0 & MK_LBUTTON == 0 {
                DRAGDROP_S_DROP
            } else {
                S_OK
            }
        }

        fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt as _;
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn parent_of(path: &str) -> Option<String> {
        std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn parse_pidl(path: &str) -> Result<*mut ITEMIDLIST, String> {
        let w = wide(path);
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        unsafe { SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None) }
            .map_err(|e| format!("解析路径失败：{e}"))?;
        Ok(pidl)
    }

    pub(super) fn drag_copy(paths: Vec<String>) -> Result<(), String> {
        // SHCreateDataObject 要求同一父目录下的子项；跨目录时只拖第一父目录下的项。
        let first_parent = parent_of(&paths[0]).ok_or_else(|| "无父目录".to_string())?;
        let same_parent: Vec<&String> = paths
            .iter()
            .filter(|p| parent_of(p).as_deref() == Some(first_parent.as_str()))
            .collect();
        unsafe {
            OleInitialize(None).map_err(|e| format!("OleInitialize 失败：{e}"))?;
            let result = (|| {
                let parent_pidl = parse_pidl(&first_parent)?;
                let mut child_pidls: Vec<*const ITEMIDLIST> = Vec::new();
                let mut child_abs: Vec<*mut ITEMIDLIST> = Vec::new();
                for path in &same_parent {
                    match parse_pidl(path) {
                        Ok(abs) => {
                            // PIDL 数组必须是父文件夹下的子项 PIDL（SHBindToParent 取最后一段）；
                            // 子 PIDL 指向 abs 内部，abs 释放前一直有效。
                            let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
                            let bound: Result<IShellFolder, _> =
                                SHBindToParent(abs, Some(&mut child));
                            if bound.is_ok() && !child.is_null() {
                                child_abs.push(abs);
                                child_pidls.push(child as *const ITEMIDLIST);
                            } else {
                                CoTaskMemFree(Some(abs as *const core::ffi::c_void));
                                eprintln!("[findx-os-drag] 跳过 {path}: 无法取子项 PIDL");
                            }
                        }
                        Err(error) => eprintln!("[findx-os-drag] 跳过 {path}: {error}"),
                    }
                }
                let created = if child_pidls.is_empty() {
                    Err("没有可拖出的文件".to_string())
                } else {
                    let data: Result<IDataObject, _> = SHCreateDataObject(
                        Some(parent_pidl as *const ITEMIDLIST),
                        Some(&child_pidls),
                        None::<&IDataObject>,
                    );
                    data.map_err(|e| format!("创建 IDataObject 失败：{e}"))
                };
                for pidl in child_abs {
                    CoTaskMemFree(Some(pidl as *const core::ffi::c_void));
                }
                CoTaskMemFree(Some(parent_pidl as *const core::ffi::c_void));
                let data = created?;
                let source: IDropSource = DropSource.into();
                let mut effect = DROPEFFECT_NONE;
                let hr = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
                if hr.is_err() {
                    eprintln!("[findx-os-drag] DoDragDrop 返回错误：{hr:?}");
                }
                if effect == DROPEFFECT_COPY {
                    eprintln!("[findx-os-drag] 已复制拖出 {} 项", child_pidls.len());
                }
                Ok(())
            })();
            OleUninitialize();
            result
        }
    }
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn drag_copy(_paths: Vec<String>) -> Result<(), String> {
        Err("当前系统不支持系统拖放".into())
    }
}