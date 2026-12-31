//! FindX 原生 GUI 的可测试逻辑与 IPC 客户端。
//! 窗口代码在同一 crate 的 `main` 里组装。
pub mod cli;
pub mod image_key;
pub mod approval_ui;
pub mod approval_preview;
pub mod notice_settings;
pub mod tags;
pub mod tag_ui;
pub mod ipc;
pub mod isolation;
pub mod keybindings;
pub mod mock_backend;
pub mod open_path;
pub mod prefs;
pub mod local_locations;
pub mod mcp_panel;
pub mod preview;
pub mod preview_panel;
pub mod search_logic;
pub mod session;
pub mod settings_logic;

pub mod settings_search;
pub mod status_logic;
pub mod theme;
pub mod ui;
pub mod update_logic;
pub mod wsl_watch_boot;

pub mod window_material;

pub mod document_preview;
pub mod drop_clipboard;

pub mod preview_worker;
pub mod pdf_pages;
pub mod pdf_text;

#[cfg(windows)]
pub mod office_host;
#[cfg(windows)]
pub mod audio_player;
#[cfg(windows)]
pub mod video_host;

pub mod id3;

pub mod address_commands;
pub mod bench;
pub mod drive_profile;
pub mod remote;
pub mod watcher;
pub mod autostart;
pub mod service_control;

pub mod browser;

pub mod disk_usage;

pub mod file_identity;

pub mod file_transfer;

pub mod navigation;

pub mod usage_view;

mod interaction_logic;
mod preview_visibility;

pub mod disktree;
pub mod usage_cache;
pub mod markdown_blocks;
pub mod docx_blocks;
pub mod xlsx_blocks;
pub mod csv_table;
pub mod archive_entry;
pub mod archive_tree;
pub mod pptx_blocks;

pub mod indexed_usage;

pub mod footer_status;

pub mod command_palette;

pub mod diagnostics_bundle;

pub mod directory_filter;
pub mod color_tags;
pub mod organizer;
pub mod shelf;
pub mod typeahead;
pub mod transfer_progress;
pub mod batch_rename;
pub mod property_columns;

#[cfg(windows)]
pub mod native_tray;
#[cfg(windows)]
pub mod native_hotkey;

pub mod indexed_depth;
pub mod indexed_siblings;
pub mod usage_inspector;

pub mod usage_volume;
pub mod usage_presentation;

pub mod usage_motion;
pub mod installer_health;
pub mod gui_quit;

pub mod legacy_compat;

pub mod screenshot_mode;
