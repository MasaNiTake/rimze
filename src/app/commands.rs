//! UI コマンド・ドラッグ＆ドロップ・ナビゲーション入力の処理。
//!
//! UI（`view`）から発行された [`UiCommand`] の実行、ファイルの D&D 受付、
//! キーボード/ホイールによるページ送り入力の処理を担う。

use super::*;
use crate::content::{self, FileExtension, ImageExtension};
use crate::view::{Pane, UiCommand};
use std::{path::PathBuf, sync::Arc};
use tracing::debug;

impl MyApp {
    /// UIから発行されたコマンドを処理します。
    pub(super) fn handle_ui_command(&mut self, command: UiCommand) {
        match command {
            UiCommand::OpenFileDialog => {
                // ダイアログ構築に必要な情報を事前に取得（spawn クロージャは self にアクセス不可）
                let tx = self.update_tx.clone();
                let initial_dir = self
                    .ui_state
                    .last_open_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("/"));
                // 非同期タスク内で UI スレッドをブロックせずダイアログを表示する。
                // 選択結果は UiUpdateMsg::FilePicked メッセージで UI スレッドに通知する。
                let extensions: Vec<&'static str> = FileExtension::as_slice()
                    .iter()
                    .map(|ext| ext.as_str())
                    .collect();
                spawn_tracked(&self.tokio_rt, async move {
                    let file_handle = rfd::AsyncFileDialog::new()
                        .add_filter("Image Files", &extensions)
                        .set_directory(&initial_dir)
                        .pick_file()
                        .await;
                    if let Some(handle) = file_handle {
                        let path: PathBuf = handle.path().to_path_buf();
                        let _ = tx.try_send(UiUpdateMsg::FilePicked(path));
                    }
                });
            }
            UiCommand::OpenFile(path) => {
                self.load_and_open_path(path, InitialPage::First);
            }
            UiCommand::CloseFile => {
                self.content_file = None;
                self.current_image_handle = None;
                self.directory = None;
                self.parent_directory = None;
            }
            UiCommand::SetSortAndOrder(sort_type, sort_order) => {
                self.sort_files = sort_type;
                self.sort_order = sort_order;
                self.update_and_save_settings();
                if let Some(path) = self.current_directory_path.clone() {
                    self.load_directory_content(path, false);
                }
            }
            UiCommand::ChangePage(new_page) => {
                if self.current_page_index != new_page {
                    self.current_page_index = new_page;
                    self.load_image_for_display();
                }
            }
            UiCommand::SetMaxMemory(bytes) => {
                self.max_load_use_memory = bytes;
                // UI スレッドから呼ばれるため try_lock を使用。
                // ロック取得失敗時はデバッグログを出力し、次フレーム以降で再試行の余地を残す。
                match self.image_cache.try_lock() {
                    Ok(mut cache) => cache.set_max_memory_usage(bytes),
                    Err(e) => debug!(
                        "image_cache の try_lock に失敗したため set_max_memory_usage をスキップします: {}",
                        e
                    ),
                }
                self.update_and_save_settings();
            }
            UiCommand::SetLanguage(lang) => {
                self.app_settings.language = lang;
                self.update_and_save_settings();
            }
            UiCommand::ToggleTag(tag_key) => {
                // 選択中なら解除、未選択なら追加(選択順を維持する)
                if let Some(pos) = self.selected_tags.iter().position(|t| *t == tag_key) {
                    self.selected_tags.remove(pos);
                } else {
                    self.selected_tags.push(tag_key);
                }
                self.rebuild_query_from_selection();
            }
            UiCommand::SelectTag(tag_key) => {
                // 未選択なら追加する(選択済みなら何もしない)
                if !self.selected_tags.contains(&tag_key) {
                    self.selected_tags.push(tag_key);
                    self.rebuild_query_from_selection();
                }
            }
            UiCommand::SetQueryMode(mode) => {
                if self.query_mode != mode {
                    self.query_mode = mode;
                    self.rebuild_query_from_selection();
                }
            }
            UiCommand::ApplyQueryText => {
                // SQL ライク記述をパースし、成功なら GUI の選択状態へ同期する。
                // 失敗時はエラーを表示し、直前の有効なクエリを維持する。
                match crate::metadata::query::parse_sql_like(&self.query_text) {
                    Ok(expr) => {
                        let mut tags = Vec::new();
                        expr.collect_tags(&mut tags);
                        self.selected_tags = tags;
                        self.query_expr = Some(expr);
                        self.query_error = None;
                        self.recompute_query_result();
                    }
                    Err(e) => self.query_error = Some(e.to_string()),
                }
            }
            UiCommand::ClearQuery => self.clear_query(),
            UiCommand::SetPaneExpanded(pane, expanded) => {
                match pane {
                    Pane::FileList => self.app_settings.file_list_pane_expanded = expanded,
                    Pane::Tags => self.app_settings.tag_pane_expanded = expanded,
                }
                self.update_and_save_settings();
            }
        }
    }

    /// ファイルのドラッグ＆ドロップUIを処理します。
    pub(super) fn ui_file_drag_and_drop(&mut self, ctx: &egui::Context) {
        use egui::{Align2, Color32, Id, LayerId, Order, TextStyle};

        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let text = ctx.input(|i| {
                let mut text = "Dropping files:\n".to_owned();
                for file in &i.raw.hovered_files {
                    if let Some(path) = &file.path {
                        use std::fmt::Write as _;
                        write!(text, "\n{}", path.display()).ok();
                    } else if !file.mime.is_empty() {
                        text += &file.mime;
                    } else {
                        text += "\n???";
                    }
                }
                text
            });
            let painter =
                ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("file_drop_target")));
            let screen_rect = ctx.viewport_rect();
            painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(192));
            painter.text(
                screen_rect.center(),
                Align2::CENTER_CENTER,
                text,
                TextStyle::Heading.resolve(&ctx.global_style()),
                Color32::WHITE,
            );
        }
        if !ctx.input(|i| i.raw.dropped_files.is_empty()) {
            self.dropped_files = ctx.input(|i| i.raw.dropped_files.clone());
            if let Some(file) = self.dropped_files.first() {
                if let Some(path) = &file.path {
                    if path.is_dir() {
                        debug!("Dropped directory: {:?}", path);
                        self.current_directory_path = Some(path.clone());

                        // ディレクトリを読み込んで自動オープンをトリガーするタスクを生成します。
                        let comic_loader = self.comic_loader.clone();
                        let tx = self.update_tx.clone();
                        let sort_type = self.sort_files.clone();
                        let sort_order = self.sort_order.clone();
                        let path_clone = path.clone();
                        spawn_tracked(&self.tokio_rt, async move {
                            match comic_loader
                                .list_directory_paths(&path_clone, &sort_type, &sort_order)
                                .await
                            {
                                Ok(paths) => {
                                    let file_count = paths.len();
                                    let dir = content::Directory {
                                        path: path_clone,
                                        files: Arc::new(paths),
                                        file_entries: Arc::new(vec![Vec::new(); file_count]),
                                    };
                                    // このアクションに対応する特定のメッセージを送信します。
                                    let _ = tx.try_send(UiUpdateMsg::DirectoryChangedFromDrop(dir));
                                }
                                Err(e) => {
                                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                                }
                            }
                        });
                    } else {
                        // 画像ファイルの場合は直接開く
                        let ext = path
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_lowercase();
                        if ImageExtension::from_str(&ext).is_some() {
                            debug!("Dropped image file: {:?}", path);
                            self.open_new_file(path.clone());
                        } else if FileExtension::from_str(&ext)
                            .is_some_and(|ext| ext == FileExtension::Zip)
                        {
                            // ZIPファイルは直接開く
                            debug!("Dropped zip file: {:?}", path);
                            self.open_new_file(path.clone());
                        } else {
                            debug!("Dropped unsupported file: {:?}", path);
                        }
                    }
                }
            }
        }
    }

    /// キーボード（←/→）とホイールによるページ送り入力を処理します。
    pub(super) fn handle_image_navigation(&mut self, ctx: &egui::Context) {
        let scroll_delta: f32 = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| {
                    if let egui::Event::MouseWheel { delta, .. } = e {
                        Some(delta.y)
                    } else {
                        None
                    }
                })
                .sum()
        });
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight))
            || (self.is_pointer_over_central_panel && scroll_delta < 0.0)
        {
            self.show_next_content();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft))
            || (self.is_pointer_over_central_panel && scroll_delta > 0.0)
        {
            self.show_previous_content();
        }
    }
}
