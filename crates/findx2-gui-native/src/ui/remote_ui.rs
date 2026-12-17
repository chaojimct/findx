//! 网络位置（SFTP/FTP/FTPS）、虚拟文件夹的侧栏、对话框与面板导航。
use super::*;
use crate::remote::{
    self, RemoteConnection, RemoteEntry, RemoteProtocol, RemoteUrl, VirtualFolder,
    VirtualFolderSource,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use super::workspace::HOME_PATH;

pub(super) struct RemoteDialog {
    pub(super) address: Entity<InputState>,
    pub(super) secret: Entity<InputState>,
    pub(super) key_path: Entity<InputState>,
    pub(super) s3_endpoint: Entity<InputState>,
    pub(super) s3_region: Entity<InputState>,
    pub(super) access_key: Entity<InputState>,
    pub(super) session_token: Entity<InputState>,
    pub(super) path_style: bool,
    pub(super) s3_mode: bool,
    pub(super) edit_id: Option<String>,
    pub(super) use_key: bool,
    pub(super) status: String,
    pub(super) busy: bool,
}

impl MainWindow {
    pub(super) fn location_readonly_kind(&self) -> Option<&'static str> {
        let text = super::workspace::display_path(&self.workspace.location);
        if remote::is_remote_path(&text) {
            Some("网络位置（只读）")
        } else if remote::is_virtual_path(&text) {
            Some("虚拟文件夹（只读集合）")
        } else {
            None
        }
    }

    /// 只读位置内的顶部搜索：仅对当前列表做名称包含筛选，绝不发往本地全局索引。
    pub(super) fn filter_readonly_rows(&mut self, query: &str, cx: &mut Context<Self>) {
        if self.location_readonly_kind().is_none() || self.workspace.mode != ViewMode::Directory {
            return;
        }
        let needle = query.trim().to_lowercase();
        let rows: Vec<SearchHitDto> = if needle.is_empty() {
            self.readonly_filter_base.clone()
        } else {
            self.readonly_filter_base
                .iter()
                .filter(|hit| hit.name.to_lowercase().contains(&needle))
                .cloned()
                .collect()
        };
        let count = rows.len();
        let focus = self.active_workspace_hit().map(|hit| hit.path);
        self.set_workspace_rows(rows, focus, false, cx);
        self.workspace.status = if needle.is_empty() {
            format!("{count} 项 · 当前只读位置")
        } else {
            format!("{count} 项 · 当前只读位置筛选「{}」", query.trim())
        };
        cx.notify();
    }

    pub(super) fn open_remote_file(&mut self, hit: SearchHitDto, cx: &mut Context<Self>) {
        let name = hit.name.clone();
        let path = hit.path.clone();
        self.workspace.status = format!("正在下载远端文件：{name}…");
        let connections = self.session.read(cx).prefs.remote_connections.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let secrets = remote::system_secret_store();
                    let local = remote::download_to_cache(
                        &path,
                        &connections,
                        secrets.as_ref(),
                        256 * 1024 * 1024,
                        Some(60_000),
                    )?;
                    crate::open_path::open_path(&local.to_string_lossy())
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.workspace.status = format!("已下载远端文件并交给系统打开：{name}");
                        this.transient_file_notice(
                            "远端文件已下载到临时缓存并交给系统打开".into(),
                            cx,
                        );
                    }
                    Err(error) => {
                        this.workspace.status = format!("打开远端文件失败：{error}");
                        this.transient_file_notice(format!("打开远端文件失败：{error}"), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn remote_url_of_location(&self) -> Option<RemoteUrl> {
        let text = super::workspace::display_path(&self.workspace.location);
        if !remote::is_remote_path(&text) {
            return None;
        }
        RemoteUrl::parse(&text).ok()
    }

    pub(super) fn virtual_id_of_location(&self) -> Option<String> {
        remote::parse_virtual_location(&super::workspace::display_path(
            &self.workspace.location,
        ))
    }

    pub(super) fn open_remote_dialog(
        &mut self,
        edit: Option<RemoteConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (addr_text, key_text, use_key, edit_id, status, endpoint_text, region_text, access_text, token_text, path_style, s3_mode) = match edit {
            Some(conn) => {
                let is_s3 = conn.protocol == RemoteProtocol::S3;
                let use_key = conn.auth == crate::remote::RemoteAuthMethod::PrivateKey;
                let token = if is_s3 {
                    remote::system_secret_store()
                        .get(&conn.session_token_key())
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                (
                    conn.home_url().to_url_string(),
                    conn.key_path.clone().unwrap_or_default(),
                    use_key,
                    Some(conn.id),
                    String::new(),
                    conn.s3_endpoint.clone().unwrap_or_default(),
                    conn.s3_region.clone().unwrap_or_default(),
                    if is_s3 { conn.username.clone() } else { String::new() },
                    token,
                    conn.s3_path_style,
                    is_s3,
                )
            }
            None => (
                "sftp://".to_string(),
                String::new(),
                false,
                None,
                "输入地址后填写凭据；地址形如 sftp://user@host:22/path、ftp://host/pub，或 S3 的 s3://bucket/prefix".to_string(),
                String::new(),
                "us-east-1".to_string(),
                String::new(),
                String::new(),
                false,
                false,
            ),
        };
        let address = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("sftp://user@host:22/path、ftp://host/path 或 s3://bucket/prefix")
        });
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("密码 / Secret Access Key（留空则保留已保存凭据）")
                .masked(true)
        });
        let key_path = cx.new(|cx| InputState::new(window, cx).placeholder("私钥文件路径（如 C:\\Users\\me\\.ssh\\id_ed25519）"));
        let s3_endpoint = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Endpoint（留空用 AWS；MinIO 如 http://127.0.0.1:9000）")
        });
        let s3_region = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Region（默认 us-east-1）")
        });
        let access_key = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Access Key ID")
        });
        let session_token = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Session Token（可选，临时凭据）")
                .masked(true)
        });
        address.update(cx, |i, cx| i.set_value(addr_text, window, cx));
        key_path.update(cx, |i, cx| i.set_value(key_text, window, cx));
        s3_endpoint.update(cx, |i, cx| i.set_value(endpoint_text, window, cx));
        s3_region.update(cx, |i, cx| i.set_value(region_text, window, cx));
        access_key.update(cx, |i, cx| i.set_value(access_text, window, cx));
        session_token.update(cx, |i, cx| i.set_value(token_text, window, cx));
        self.remote_dialog = Some(RemoteDialog {
            address,
            secret,
            key_path,
            s3_endpoint,
            s3_region,
            access_key,
            session_token,
            path_style,
            s3_mode,
            edit_id,
            use_key,
            status,
            busy: false,
        });
        cx.notify();
    }

    pub(super) fn close_remote_dialog(&mut self, cx: &mut Context<Self>) {
        self.remote_dialog = None;
        cx.notify();
    }

    fn draft_connection_from_dialog(&self, cx: &App) -> Result<RemoteConnection, String> {
        let Some(dialog) = self.remote_dialog.as_ref() else {
            return Err("对话框已关闭".into());
        };
        let address = dialog.address.read(cx).value().to_string();
        let address = address.trim();
        if address.is_empty() || address == "sftp://" || address == "ftp://" {
            return Err("请填写完整地址，例如 sftp://user@host:22/path 或 s3://bucket/prefix".into());
        }
        let url = RemoteUrl::parse(address)?;
        if dialog.s3_mode && url.protocol != RemoteProtocol::S3 {
            return Err("已选择 S3 模式：请把地址改为 s3://bucket/prefix".into());
        }
        let key_path = dialog.key_path.read(cx).value().trim().to_string();
        let id = dialog
            .edit_id
            .clone()
            .unwrap_or_else(remote::new_connection_id);
        if url.protocol == RemoteProtocol::S3 {
            let access_key = dialog.access_key.read(cx).value().trim().to_string();
            if access_key.is_empty() {
                return Err("请填写 S3 Access Key ID".into());
            }
            let endpoint = dialog.s3_endpoint.read(cx).value().trim().trim_end_matches('/').to_string();
            if !endpoint.is_empty()
                && !(endpoint.starts_with("http://") || endpoint.starts_with("https://"))
            {
                return Err("S3 Endpoint 需以 http:// 或 https:// 开头".into());
            }
            let region = dialog.s3_region.read(cx).value().trim().to_string();
            let host_label = if url.path == "/" {
                url.host.clone()
            } else {
                format!("{}{}", url.host, url.path)
            };
            return Ok(RemoteConnection {
                id,
                name: host_label,
                protocol: url.protocol,
                host: url.host,
                port: None,
                username: access_key,
                root: url.path,
                auth: crate::remote::RemoteAuthMethod::Password,
                key_path: None,
                s3_endpoint: (!endpoint.is_empty()).then_some(endpoint),
                s3_region: (!region.is_empty()).then_some(region),
                s3_path_style: dialog.path_style,
            });
        }
        let auth = if dialog.use_key {
            if url.protocol != RemoteProtocol::Sftp {
                return Err("私钥登录仅支持 SFTP".into());
            }
            if key_path.is_empty() {
                return Err("请填写私钥文件路径".into());
            }
            crate::remote::RemoteAuthMethod::PrivateKey
        } else {
            crate::remote::RemoteAuthMethod::Password
        };
        let host_label = if url.path == "/" {
            url.host.clone()
        } else {
            format!("{}{}", url.host, url.path)
        };
        let name = match &url.username {
            Some(user) => format!("{user}@{host_label}"),
            None => host_label,
        };
        Ok(RemoteConnection {
            id,
            name,
            protocol: url.protocol,
            host: url.host,
            port: url.port,
            username: url.username.unwrap_or_default(),
            root: url.path,
            auth,
            key_path: (!key_path.is_empty()).then_some(key_path),
            s3_endpoint: None,
            s3_region: None,
            s3_path_style: false,
        })
    }

    pub(super) fn test_remote_dialog(&mut self, cx: &mut Context<Self>) {
        let conn = match self.draft_connection_from_dialog(cx) {
            Ok(c) => c,
            Err(e) => {
                if let Some(dialog) = self.remote_dialog.as_mut() {
                    dialog.status = e;
                }
                cx.notify();
                return;
            }
        };
        let secret = self
            .remote_dialog
            .as_ref()
            .map(|d| d.secret.read(cx).value().to_string())
            .unwrap_or_default();
        let session_token = self
            .remote_dialog
            .as_ref()
            .map(|d| d.session_token.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if let Some(dialog) = self.remote_dialog.as_mut() {
            dialog.busy = true;
            dialog.status = format!("正在测试 {}…", conn.home_url().display());
        }
        cx.spawn(async move |this, cx| {
            let secret_for_bg = if secret.is_empty() {
                // 编辑已有连接且没重输密码：用已保存凭据测试。
                crate::remote::system_secret_store()
                    .get(&conn.credential_key())
                    .ok()
                    .flatten()
            } else {
                Some(secret)
            };
            let token_for_bg = (conn.protocol == RemoteProtocol::S3).then_some(session_token);
            let result = cx
                .background_spawn(async move {
                    remote::test_connection_with_token(
                        &conn,
                        secret_for_bg.as_deref(),
                        token_for_bg.as_deref().filter(|t| !t.is_empty()),
                        Some(8000),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(dialog) = this.remote_dialog.as_mut() {
                    dialog.busy = false;
                    dialog.status = match result {
                        Ok(entries) => format!("连接成功：根目录共 {} 项", entries.len()),
                        Err(e) => format!("连接失败：{e}"),
                    };
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn submit_remote_dialog(&mut self, cx: &mut Context<Self>) {
        let conn = match self.draft_connection_from_dialog(cx) {
            Ok(c) => c,
            Err(e) => {
                if let Some(dialog) = self.remote_dialog.as_mut() {
                    dialog.status = e;
                }
                cx.notify();
                return;
            }
        };
        let secret = self
            .remote_dialog
            .as_ref()
            .map(|d| d.secret.read(cx).value().to_string())
            .unwrap_or_default();
        let session_token = self
            .remote_dialog
            .as_ref()
            .map(|d| d.session_token.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let store = remote::system_secret_store();
        if conn.protocol == RemoteProtocol::S3 {
            if !secret.is_empty() {
                if let Err(e) = store.set(&conn.credential_key(), &secret) {
                    if let Some(dialog) = self.remote_dialog.as_mut() {
                        dialog.status = format!("保存 S3 Secret Access Key 失败：{e}");
                    }
                    cx.notify();
                    return;
                }
            } else if store
                .get(&conn.credential_key())
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .is_none()
            {
                if let Some(dialog) = self.remote_dialog.as_mut() {
                    dialog.status = "请填写 S3 Secret Access Key".into();
                }
                cx.notify();
                return;
            }
            let token_result = if session_token.is_empty() {
                store.delete(&conn.session_token_key())
            } else {
                store.set(&conn.session_token_key(), &session_token)
            };
            if let Err(e) = token_result {
                if let Some(dialog) = self.remote_dialog.as_mut() {
                    dialog.status = format!("保存 S3 Session Token 失败：{e}");
                }
                cx.notify();
                return;
            }
        } else if !secret.is_empty() {
            if let Err(e) = store.set(&conn.credential_key(), &secret) {
                if let Some(dialog) = self.remote_dialog.as_mut() {
                    dialog.status = format!("保存凭据失败：{e}");
                }
                cx.notify();
                return;
            }
        }
        let home_url = conn.home_url().to_url_string();
        self.session.update(cx, |session, cx| {
            if let Some(existing) = session
                .prefs
                .remote_connections
                .iter_mut()
                .find(|c| c.id == conn.id)
            {
                *existing = conn.clone();
            } else {
                session.prefs.remote_connections.push(conn.clone());
            }
            crate::session::persist_prefs(session.prefs.clone(), cx);
        });
        self.remote_dialog = None;
        self.workspace_navigate(PathBuf::from(home_url), ViewMode::Directory, None, true, cx);
        cx.notify();
    }

    pub(super) fn delete_remote_connection(&mut self, id: &str, cx: &mut Context<Self>) {
        let removed = {
            let mut removed = None;
            self.session.update(cx, |session, cx| {
                if let Some(ix) = session
                    .prefs
                    .remote_connections
                    .iter()
                    .position(|c| c.id == id)
                {
                    removed = Some(session.prefs.remote_connections.remove(ix));
                }
                crate::session::persist_prefs(session.prefs.clone(), cx);
            });
            removed
        };
        if let Some(ref conn) = removed {
            let store = remote::system_secret_store();
            let _ = store.delete(&conn.credential_key());
            let _ = store.delete(&conn.session_token_key());
        }
        let current_matches = self.remote_url_of_location().is_some_and(|url| {
            removed.as_ref().is_some_and(|c| {
                if c.protocol == RemoteProtocol::S3 {
                    return url.protocol == RemoteProtocol::S3
                        && c.host.eq_ignore_ascii_case(&url.host);
                }
                c.protocol == url.protocol
                    && c.host.eq_ignore_ascii_case(&url.host)
                    && c.effective_port() == url.effective_port()
                    && (c.username.is_empty()
                        || url
                            .username
                            .as_deref()
                            .is_some_and(|u| c.username.eq_ignore_ascii_case(u)))
            })
        });
        self.remote_dialog = None;
        if current_matches {
            self.workspace_navigate(PathBuf::from(HOME_PATH), ViewMode::Directory, None, true, cx);
        }
        cx.notify();
    }

    pub(super) fn workspace_navigate_remote(
        &mut self,
        url_text: String,
        focus: Option<String>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        let url = match RemoteUrl::parse(&url_text) {
            Ok(url) => url,
            Err(e) => {
                self.workspace.status = format!("远程地址无效：{e}");
                cx.notify();
                return;
            }
        };
        let url_text = url.to_url_string();
        self.workspace.usage_pending_history = None;
        self.workspace.usage_pending_direction = 0;
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        self.workspace.engine_cancel.store(true, Ordering::Release);
        self.workspace.engine_busy = false;
        if self.workspace.mode != ViewMode::Directory {
            self.workspace.suspend_preview = true;
            self.workspace_switch(ViewMode::Directory, cx);
            self.workspace.suspend_preview = false;
        }
        if remember {
            let route = self.current_route();
            self.workspace.history.push(route);
        }
        self.workspace.tag_flat_id = None;
        self.workspace.archive = None;
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.size_fill_cancel.store(true, Ordering::Release);
        self.workspace.size_fill_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        let generation = self.workspace.list_generation;
        self.workspace.watch_dirty = false;
        self.workspace.operation = None;
        self.workspace.inspector.cancel();
        self.cancel_path_edit(cx);
        self.dismiss_address_menu(cx);
        self.dismiss_file_menu(cx);
        self.workspace.show_actions = false;
        self.set_workspace_mode(ViewMode::Directory);
        self.workspace.pending_hit = None;
        self.workspace.location = PathBuf::from(&url_text);
        self.update_location_input(cx);
        self.sync_dir_watch();
        self.workspace.listing = true;
        self.workspace.status = format!(
            "{} · 正在连接 {}…",
            url.protocol.label(),
            url.display()
        );
        self.freeze_preview();
        self.set_workspace_rows(Vec::new(), None, false, cx);
        let connections = self.session.read(cx).prefs.remote_connections.clone();
        let url_for_bg = url.clone();
        let label = url.protocol.label();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let secrets = remote::system_secret_store();
                    remote::list_directory_cached(&url_for_bg.to_url_string(), &connections, secrets.as_ref(), Some(12_000))
                })
                .await;
            this.update(cx, |this, cx| {
                if this.workspace.list_generation != generation {
                    return;
                }
                this.workspace.listing = false;
                match result {
                    Ok(entries) => {
                        let rows: Vec<SearchHitDto> = entries
                            .iter()
                            .map(|entry| remote_hit(&url, entry))
                            .collect();
                        this.readonly_filter_base = rows.clone();
                        this.workspace.status =
                            format!("{} 项 · {} 远端（只读）", rows.len(), label);
                        this.set_workspace_rows(rows, focus.clone(), false, cx);
                        this.remember_directory(cx);
                    }
                    Err(error) => {
                        this.readonly_filter_base.clear();
                        this.workspace.status = format!("远程目录读取失败：{error}");
                        this.set_workspace_rows(Vec::new(), None, false, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn workspace_navigate_virtual(
        &mut self,
        location_text: String,
        focus: Option<String>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = remote::parse_virtual_location(&location_text) else {
            self.workspace.status = "虚拟文件夹地址无效".into();
            cx.notify();
            return;
        };
        let (folder, recent_paths, now) = {
            let session = self.session.read(cx);
            let folder = session
                .prefs
                .virtual_folders
                .iter()
                .find(|f| f.id == id)
                .cloned()
                .or_else(|| (id == "recent").then(remote::virtual_folders::builtin_recent_folder));
            let recent: Vec<String> = session
                .prefs
                .browser_recent
                .iter()
                .map(|e| e.path.clone())
                .collect();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            (folder, recent, now)
        };
        let Some(folder) = folder else {
            self.workspace.status = "虚拟文件夹不存在或已删除".into();
            cx.notify();
            return;
        };
        // 保存的查询 / 标签聚合直接路由到已有搜索页或标签平铺页。
        match &folder.source {
            VirtualFolderSource::SavedQuery { query } => {
                let query = query.clone();
                if self.location_readonly_kind().is_some() {
                    if remember {
                        let route = self.current_route();
                        self.workspace.history.push(route);
                    }
                    self.workspace.archive = None;
                    self.workspace.tag_flat_id = None;
                    self.workspace.location = PathBuf::from(HOME_PATH);
                    self.update_location_input(cx);
                }
                let search = self.search.clone();
                let _ = self.workspace.window.update(cx, move |_, window, cx| {
                    search.update(cx, |i, cx| i.set_value(query, window, cx));
                });
                self.workspace.status = format!("已载入虚拟文件夹「{}」的保存查询", folder.name);
                cx.notify();
                return;
            }
            VirtualFolderSource::Tag { .. } => {
                self.workspace.status =
                    format!("标签聚合请从侧栏点击虚拟文件夹「{}」打开", folder.name);
                cx.notify();
                return;
            }
            _ => {}
        }
        let paths = remote::resolve_paths(&folder, &recent_paths);
        let mut rows = Vec::new();
        for p in paths {
            let path = Path::new(&p);
            let meta = std::fs::metadata(path).ok();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.clone());
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            rows.push(SearchHitDto {
                entry_idx: 0,
                name,
                path: p,
                size: meta.as_ref().filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0),
                mtime,
                is_directory: meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                ..Default::default()
            });
        }
        let _ = now;
        self.workspace.usage_pending_history = None;
        self.workspace.usage_pending_direction = 0;
        self.workspace.filter_cancel.store(true, Ordering::Release);
        self.workspace.filter_generation = self.workspace.filter_generation.wrapping_add(1);
        if self.workspace.mode != ViewMode::Directory {
            self.workspace.suspend_preview = true;
            self.workspace_switch(ViewMode::Directory, cx);
            self.workspace.suspend_preview = false;
        }
        if remember {
            let route = self.current_route();
            self.workspace.history.push(route);
        }
        self.workspace.tag_flat_id = None;
        self.workspace.archive = None;
        self.workspace.list_cancel.store(true, Ordering::Release);
        self.workspace.list_cancel = Arc::new(AtomicBool::new(false));
        self.workspace.list_generation = self.workspace.list_generation.wrapping_add(1);
        self.workspace.listing = false;
        self.workspace.operation = None;
        self.cancel_path_edit(cx);
        self.workspace.show_actions = false;
        self.set_workspace_mode(ViewMode::Directory);
        self.workspace.location = PathBuf::from(remote::virtual_location(&folder.id));
        self.update_location_input(cx);
        self.sync_dir_watch();
        self.workspace.status = format!("{} 项 · 虚拟文件夹（只读）", rows.len());
        self.readonly_filter_base = rows.clone();
        self.set_workspace_rows(rows, focus, false, cx);
        cx.notify();
    }

    pub(super) fn save_current_dir_as_virtual_folder(&mut self, cx: &mut Context<Self>) {
        let current = super::workspace::display_path(&self.workspace.location);
        if remote::is_remote_path(&current)
            || remote::is_virtual_path(&current)
            || super::workspace::is_home_path(&self.workspace.location)
            || self.workspace.archive.is_some()
            || current.starts_with("标签：")
        {
            self.workspace.status = "只有本地目录可以保存为虚拟文件夹".into();
            cx.notify();
            return;
        }
        let name = Path::new(&current)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| current.clone());
        let mut name = name;
        self.session.update(cx, |session, cx| {
            let mut candidate = name.clone();
            let mut n = 2;
            while session.prefs.virtual_folders.iter().any(|f| f.name == candidate) {
                candidate = format!("{name} ({n})");
                n += 1;
            }
            name = candidate;
            session.prefs.virtual_folders.push(VirtualFolder {
                id: remote::new_connection_id(),
                name: name.clone(),
                source: VirtualFolderSource::Paths {
                    paths: vec![current.clone()],
                },
            });
            crate::session::persist_prefs(session.prefs.clone(), cx);
        });
        self.workspace.status = format!("已保存虚拟文件夹「{name}」");
        cx.notify();
    }

    pub(super) fn delete_virtual_folder(&mut self, id: &str, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.prefs.virtual_folders.retain(|f| f.id != id);
            crate::session::persist_prefs(session.prefs.clone(), cx);
        });
        if self.virtual_id_of_location().as_deref() == Some(id) {
            self.workspace_navigate(PathBuf::from(HOME_PATH), ViewMode::Directory, None, true, cx);
        }
        cx.notify();
    }

    pub(super) fn open_virtual_folder(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = {
            let session = self.session.read(cx);
            session
                .prefs
                .virtual_folders
                .iter()
                .find(|f| f.id == id)
                .cloned()
                .or_else(|| (id == "recent").then(remote::virtual_folders::builtin_recent_folder))
        };
        let Some(folder) = folder else {
            return;
        };
        match &folder.source {
            VirtualFolderSource::SavedQuery { query } => {
                let query = query.clone();
                if self.location_readonly_kind().is_some() {
                    let route = self.current_route();
                    self.workspace.history.push(route);
                    self.workspace.archive = None;
                    self.workspace.tag_flat_id = None;
                    self.workspace.location = PathBuf::from(HOME_PATH);
                    self.update_location_input(cx);
                }
                self.search
                    .update(cx, |i, cx| i.set_value(query, window, cx));
                window.focus(&self.search.read(cx).focus_handle(cx), cx);
            }
            VirtualFolderSource::Tag { tag_id } => {
                self.open_tag_flat_tab(tag_id.clone(), window, cx);
            }
            _ => {
                self.workspace_navigate(
                    PathBuf::from(remote::virtual_location(&folder.id)),
                    ViewMode::Directory,
                    None,
                    true,
                    cx,
                );
            }
        }
    }

    pub(super) fn render_remote_sidebar_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let connections = self.session.read(cx).prefs.remote_connections.clone();
        let active_remote = self.remote_url_of_location();
        let mut rows = v_flex().w_full().gap_1();
        for conn in &connections {
            let is_active = active_remote.as_ref().is_some_and(|url| {
                conn.protocol == url.protocol
                    && conn.host.eq_ignore_ascii_case(&url.host)
                    && conn.effective_port() == url.effective_port()
            });
            let home = conn.home_url().to_url_string();
            let edit_conn = conn.clone();
            let edit_conn2 = conn.clone();
            rows = rows.child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new(SharedString::from(format!("sidebar-remote-{}", conn.id)))
                            .ghost()
                            .flex_1()
                            .min_w_0()
                            .h(px(28.))
                            .px_1()
                            .selected(is_active)
                            .accessibility_label(conn.name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.workspace_navigate(
                                    PathBuf::from(home.clone()),
                                    ViewMode::Directory,
                                    None,
                                    true,
                                    cx,
                                );
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(tokens.accent)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .text_ellipsis()
                                            .child(conn.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(tokens.text_tertiary)
                                            .child(conn.protocol.label()),
                                    ),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("sidebar-remote-edit-{}", conn.id)))
                            .ghost()
                            .w(px(22.))
                            .h(px(24.))
                            .px_0()
                            .tooltip("编辑连接")
                            .child(div().text_xs().text_color(tokens.text_tertiary).child("⋯"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_remote_dialog(Some(edit_conn2.clone()), window, cx);
                            })),
                    ),
            );
            let _ = edit_conn;
        }
        if connections.is_empty() {
            rows = rows.child(
                div()
                    .px_1()
                    .py_1()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("未配置网络位置；支持 SFTP、FTP/FTPS 与 S3（只读）。"),
            );
        }
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div().w_full().px_2().pt_2().pb_1().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(tokens.text_secondary)
                                .child("网络位置"),
                        )
                        .child(
                            Button::new("sidebar-remote-add")
                                .ghost()
                                .h(px(22.))
                                .px_1()
                                .tooltip("添加网络位置")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_remote_dialog(None, window, cx);
                                }))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(tokens.text_tertiary)
                                        .child("＋"),
                                ),
                        ),
                ),
            )
            .child(rows)
            .into_any_element()
    }

    #[allow(dead_code)] // 侧栏虚拟文件夹入口暂隐藏，保留实现供后续重做。
    pub(super) fn render_virtual_folders_sidebar_section(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = Self::tokens(cx);
        let folders = self.session.read(cx).prefs.virtual_folders.clone();
        let active_id = self.virtual_id_of_location();
        let row_width = (self.actual_sidebar_width - 16.).max(88.);
        let make_row = |id: String,
                        name: String,
                        badge: &'static str,
                        deletable: bool,
                        cx: &mut Context<Self>| {
            let id_click = id.clone();
            let id_delete = id.clone();
            let on = active_id.as_deref() == Some(id.as_str());
            h_flex()
                .w_full()
                .gap_1()
                .items_center()
                .child(
                    Button::new(SharedString::from(format!("sidebar-virtual-{id}")))
                        .ghost()
                        .flex_1()
                        .min_w_0()
                        .h(px(28.))
                        .px_0()
                        .selected(on)
                        .child(
                            h_flex()
                                .w(px(row_width - if deletable { 26. } else { 0. }))
                                .h(px(28.))
                                .px_1()
                                .gap_2()
                                .items_center()
                                .rounded_md()
                                .cursor_pointer()
                                .when(on, |v| v.bg(tokens.row_selected))
                                .when(!on, |v| v.hover(|s| s.bg(tokens.row_selected.opacity(0.55))))
                                .child(
                                    div()
                                        .w(px(3.))
                                        .h(px(12.))
                                        .rounded_sm()
                                        .when(on, |v| v.bg(tokens.accent)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .text_ellipsis()
                                        .text_color(if on { tokens.accent } else { tokens.text_primary })
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(tokens.text_tertiary)
                                        .child(badge),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_virtual_folder(&id_click, window, cx);
                        })),
                )
                .when(deletable, |v| {
                    v.child(
                        Button::new(SharedString::from(format!("sidebar-virtual-del-{id_delete}")))
                            .ghost()
                            .w(px(22.))
                            .h(px(24.))
                            .px_0()
                            .tooltip("移除虚拟文件夹")
                            .child(div().text_xs().text_color(tokens.text_tertiary).child("×"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_virtual_folder(&id_delete, cx);
                            })),
                    )
                })
        };
        let mut list = v_flex().w_full().gap_1();
        list = list.child(make_row(
            "recent".into(),
            "最近访问".into(),
            "系统",
            false,
            cx,
        ));
        for folder in &folders {
            let badge = match &folder.source {
                VirtualFolderSource::Paths { .. } => "路径",
                VirtualFolderSource::Recent { .. } => "最近",
                VirtualFolderSource::Tag { .. } => "标签",
                VirtualFolderSource::SavedQuery { .. } => "查询",
            };
            list = list.child(make_row(
                folder.id.clone(),
                folder.name.clone(),
                badge,
                true,
                cx,
            ));
        }
        if folders.is_empty() {
            list = list.child(
                div()
                    .px_1()
                    .py_1()
                    .text_xs()
                    .text_color(tokens.text_tertiary)
                    .child("可把当前本地目录保存为固定路径集合。"),
            );
        }
        v_flex()
            .w_full()
            .gap_1()
            .child(
                div().w_full().px_2().pt_2().pb_1().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(tokens.text_secondary)
                                .child("虚拟文件夹"),
                        )
                        .child(
                            Button::new("sidebar-virtual-save-current")
                                .ghost()
                                .h(px(22.))
                                .px_1()
                                .tooltip("把当前本地目录保存为虚拟文件夹")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.save_current_dir_as_virtual_folder(cx);
                                }))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.text_tertiary)
                                        .child("＋保存当前"),
                                ),
                        ),
                ),
            )
            .child(list)
            .into_any_element()
    }

    pub(super) fn render_remote_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = Self::tokens(cx);
        let Some(dialog) = self.remote_dialog.as_ref() else {
            return div().into_any_element();
        };
        let title = if dialog.edit_id.is_some() {
            "编辑网络位置"
        } else {
            "添加网络位置"
        };
        let use_key = dialog.use_key;
        let is_s3 = dialog.s3_mode
            || dialog
                .address
                .read(cx)
                .value()
                .trim()
                .to_ascii_lowercase()
                .starts_with("s3://");
        let path_style = dialog.path_style;
        let status = dialog.status.clone();
        let busy = dialog.busy;
        let edit_id_delete = dialog.edit_id.clone();
        let address = dialog.address.clone();
        let secret = dialog.secret.clone();
        let key_path = dialog.key_path.clone();
        let s3_endpoint = dialog.s3_endpoint.clone();
        let s3_region = dialog.s3_region.clone();
        let access_key = dialog.access_key.clone();
        let session_token = dialog.session_token.clone();
        let overlay = div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000066))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .w(px(620.))
                    .max_w_full()
                    .m_4()
                    .p_4()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.surface_raised)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(div().text_sm().font_weight(FontWeight::BOLD).child(title))
                            .child(div().text_xs().text_color(tokens.text_tertiary).child("只读访问 · 凭据存入 Windows 凭据管理器")),
                    )
                    .child({
                        let address_for_sftp = address.clone();
                        let address_for_s3 = address.clone();
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("remote-mode-sftp")
                                    .ghost()
                                    .label("SFTP / FTP / FTPS")
                                    .selected(!is_s3)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let address = address_for_sftp.clone();
                                        if let Some(dialog) = this.remote_dialog.as_mut() {
                                            dialog.s3_mode = false;
                                            let current = dialog
                                                .address
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .to_ascii_lowercase();
                                            if current.starts_with("s3://") {
                                                address.update(cx, |i, cx| {
                                                    i.set_value("sftp://", window, cx)
                                                });
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("remote-mode-s3")
                                    .ghost()
                                    .label("S3 / 兼容对象存储")
                                    .selected(is_s3)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let address = address_for_s3.clone();
                                        if let Some(dialog) = this.remote_dialog.as_mut() {
                                            dialog.s3_mode = true;
                                            let current = dialog
                                                .address
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .to_ascii_lowercase();
                                            if current.is_empty()
                                                || current.starts_with("sftp://")
                                                || current.starts_with("ftp://")
                                                || current.starts_with("ftps://")
                                            {
                                                address.update(cx, |i, cx| {
                                                    i.set_value("s3://", window, cx)
                                                });
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(tokens.text_secondary).child("地址（S3 用 s3://bucket/prefix）"))
                            .child(Input::new(&address).w_full().h(px(30.))),
                    )
                    .when(is_s3, |v| {
                        v.child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1()
                                                .child(div().text_xs().text_color(tokens.text_secondary).child("Access Key ID"))
                                                .child(Input::new(&access_key).w_full().h(px(30.))),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1()
                                                .child(div().text_xs().text_color(tokens.text_secondary).child("Region"))
                                                .child(Input::new(&s3_region).w_full().h(px(30.))),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(div().text_xs().text_color(tokens.text_secondary).child("Secret Access Key"))
                                        .child(Input::new(&secret).w_full().h(px(30.))),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(div().text_xs().text_color(tokens.text_secondary).child("Session Token（可选，留空保存时清除）"))
                                        .child(Input::new(&session_token).w_full().h(px(30.))),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(div().text_xs().text_color(tokens.text_secondary).child("Endpoint（留空走 AWS 官方；MinIO/R2 填兼容地址）"))
                                        .child(Input::new(&s3_endpoint).w_full().h(px(30.))),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Button::new("remote-s3-path-style")
                                                .ghost()
                                                .label("Path-style 寻址（MinIO/R2 推荐）")
                                                .selected(path_style)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(dialog) = this.remote_dialog.as_mut() {
                                                        dialog.path_style = !dialog.path_style;
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                    })
                    .when(!is_s3, |v| {
                        v.child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new("remote-auth-password")
                                        .ghost()
                                        .label("密码")
                                        .selected(!use_key)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(dialog) = this.remote_dialog.as_mut() {
                                                dialog.use_key = false;
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("remote-auth-key")
                                        .ghost()
                                        .label("私钥（仅 SFTP）")
                                        .selected(use_key)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(dialog) = this.remote_dialog.as_mut() {
                                                dialog.use_key = true;
                                            }
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(!use_key, |v| {
                            v.child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_xs().text_color(tokens.text_secondary).child("密码"))
                                    .child(Input::new(&secret).w_full().h(px(30.))),
                            )
                        })
                        .when(use_key, |v| {
                            v.child(
                                v_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(div().text_xs().text_color(tokens.text_secondary).child("私钥文件"))
                                            .child(Input::new(&key_path).w_full().h(px(30.))),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(div().text_xs().text_color(tokens.text_secondary).child("私钥口令（无口令可留空）"))
                                            .child(Input::new(&secret).w_full().h(px(30.))),
                                    ),
                            )
                        })
                    })
                    .child(
                        div()
                            .w_full()
                            .min_h(px(18.))
                            .text_xs()
                            .text_color(tokens.text_secondary)
                            .child(status),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex().gap_2().when_some(edit_id_delete, |v, id| {
                                    v.child(
                                        Button::new("remote-dialog-delete")
                                            .ghost()
                                            .label("删除连接")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_remote_connection(&id, cx);
                                            })),
                                    )
                                }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("remote-dialog-cancel")
                                            .label("取消")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_remote_dialog(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("remote-dialog-test")
                                            .label(if busy { "测试中…" } else { "测试连接" })
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.test_remote_dialog(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("remote-dialog-save")
                                            .primary()
                                            .label("保存并打开")
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_remote_dialog(cx);
                                            })),
                                    ),
                            ),
                    ),
            );
        overlay.into_any_element()
    }
}

pub(super) fn remote_hit(url: &RemoteUrl, entry: &RemoteEntry) -> SearchHitDto {
    SearchHitDto {
        entry_idx: 0,
        name: entry.name.clone(),
        path: url.with_path(&entry.path).to_url_string(),
        size: entry.size,
        mtime: entry.mtime.max(0) as u64,
        is_directory: entry.is_directory,
        ..Default::default()
    }
}