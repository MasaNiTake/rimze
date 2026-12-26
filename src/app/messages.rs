//! UI 更新メッセージ（[`UiUpdateMsg`]）の処理。
//!
//! 非同期タスクから送信されたメッセージを UI スレッドで受信し、状態を更新して
//! 後続の読込・プリフェッチを起動する。

use super::*;
use crate::content::ImageExtension;
use tracing::debug;

impl MyApp {
    /// 受信済みの UI 更新メッセージをすべて処理します。
    ///
    /// UI スレッドは毎フレーム `try_recv` で受信する。表示中のエラーは
    /// `last_error` に保持され、UI のトースト表示に使われる。
    pub(super) fn handle_update_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.update_rx.try_recv() {
            match msg {
                UiUpdateMsg::ComicFileLoaded(comic_file, initial_page) => {
                    debug!("Comic file loaded: {:?}", comic_file.path);
                    self.last_error = None;
                    self.open_comic_file(comic_file, initial_page);
                }
                UiUpdateMsg::DirectoryLoaded(directory) => {
                    debug!("Directory loaded: {:?}", directory.path);
                    self.directory = Some(directory);
                    // ディレクトリが変わったのでタグ一覧を再集計し、未取得コンテナの
                    // メタデータ抽出をバックグラウンドで開始する。
                    self.tag_summary_dirty = true;
                    self.ensure_directory_metadata();
                    // 現在のディレクトリが変わったので兄弟ディレクトリキャッシュをクリアする。
                    self.sibling_directories.clear();
                    // ディレクトリ一覧の再取得後、サムネイル生成のフォーカスを現在開いている
                    // ファイル位置へ再設定する（new_list はフォーカスを先頭にリセットするため、
                    // 新規 D&D 時にも現在位置中心の生成順に並べ替える）。
                    self.update_thumbnail_focus();
                    // 兄弟ディレクトリの読み込みを試みる（親ディレクトリが既にあれば即開始）。
                    self.try_load_sibling_directories();
                    // ディレクトリ一覧取得完了後、現在のページの隣接画像をプリフェッチする。
                    if let Some(key) = self.current_cache_key() {
                        self.update_cache_and_prefetch(&key);
                    }
                }
                UiUpdateMsg::ParentDirectoryLoaded(directory) => {
                    debug!("Parent directory loaded: {:?}", directory.path);
                    self.parent_directory = Some(directory);
                    // 親ディレクトリ取得完了後、兄弟ディレクトリの読み込みを開始する。
                    self.try_load_sibling_directories();
                }
                UiUpdateMsg::ImageLoaded(color_image) => {
                    self.last_error = None;
                    self.current_image_handle = Some(ctx.load_texture(
                        "current_image",
                        color_image,
                        egui::TextureOptions::default(),
                    ));
                    // D&D/オープン直後の最初の1ページ表示完了後、ライブラリ一覧取得と
                    // 隣接ページのプリフェッチを遅延起動する（最初の1ページ表示を最優先）。
                    if let Some((container_path, needs_reload)) =
                        self.pending_initial_display.take()
                    {
                        debug!(
                            "最初の1ページ表示完了。ライブラリ一覧取得とプリフェッチを開始: {:?}",
                            container_path
                        );
                        if needs_reload {
                            self.load_directory_content(container_path.clone(), false);
                            if let Some(parent_path) = container_path.parent() {
                                self.load_directory_content(parent_path.to_path_buf(), true);
                            } else {
                                self.parent_directory = None;
                            }
                        }
                        // 隣接ページのプリフェッチ（現在のページを起点に計算）
                        if let Some(key) = self.current_cache_key() {
                            self.update_cache_and_prefetch(&key);
                        }
                        // 選択ファイルの表示が完了したため、一時停止していたサムネイル生成を
                        // 再開する（サムネイルが未生成のファイルでも表示が最優先される）。
                        self.thumbnail_worker.resume();
                    }
                }
                UiUpdateMsg::DirectoryChanged(directory) => {
                    debug!("Directory changed: {:?}", directory.path);
                    self.directory = Some(directory);
                    self.tag_summary_dirty = true;
                }
                UiUpdateMsg::DirectoryChangedFromDrop(directory) => {
                    debug!("Directory changed from drop: {:?}", directory.path);
                    self.directory = Some(directory);
                    self.tag_summary_dirty = true;
                    self.ensure_directory_metadata();
                    if let Some(dir) = &self.directory {
                        if let Some(first_file) = dir.files.iter().find(|path| {
                            let ext = path
                                .extension()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_lowercase();
                            ImageExtension::from_str(&ext).is_some()
                        }) {
                            debug!("Auto-opening first file in new directory: {:?}", first_file);
                            self.open_new_file(first_file.clone());
                        } else {
                            debug!("No image or zip files found in directory");
                        }
                    }
                }
                UiUpdateMsg::FileEntriesUpdated(dir_path, file_entries) => {
                    debug!("File entries updated: {:?}", dir_path);
                    let mut updated = false;
                    // 現在のディレクトリ
                    if let Some(dir) = &mut self.directory {
                        if dir.path == dir_path {
                            dir.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // 親ディレクトリ
                    if let Some(dir) = &mut self.parent_directory {
                        if dir.path == dir_path {
                            dir.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // 兄弟ディレクトリ
                    for sibling in self.sibling_directories.values_mut() {
                        if sibling.path == dir_path {
                            sibling.file_entries = file_entries.clone();
                            updated = true;
                        }
                    }
                    // file_entries 更新後にプリフェッチを再トリガー
                    // （取得前は別 ZIP のエントリ名が分からずスキップされていたため）。
                    if updated {
                        if let Some(key) = self.current_cache_key() {
                            self.update_cache_and_prefetch(&key);
                        }
                    }
                }
                UiUpdateMsg::SiblingDirectoryLoaded(directory) => {
                    debug!("Sibling directory loaded: {:?}", directory.path);
                    self.sibling_directories
                        .insert(directory.path.clone(), directory);
                    // 兄弟ディレクトリの内容が取得できたらプリフェッチを再トリガー。
                    if let Some(key) = self.current_cache_key() {
                        self.update_cache_and_prefetch(&key);
                    }
                }
                UiUpdateMsg::MetadataUpdated { docs, scanned } => {
                    debug!(
                        "Metadata updated: ドキュメント {} 件 / スキャン {} 件",
                        docs.len(),
                        scanned.len()
                    );
                    self.apply_metadata_update(docs, scanned);
                }
                UiUpdateMsg::FilePicked(path) => {
                    debug!("File picked: {:?}", path);
                    // 選択されたファイルの親ディレクトリを次回の初期表示先として記憶
                    self.ui_state.last_open_dir = path.parent().map(|p| p.to_path_buf());
                    // last_open_dir の更新を設定ファイルへ永続化
                    self.update_and_save_settings();
                    // ファイルを開く（同期 OpenFileDialog 時の処理順序を再現）
                    self.open_new_file(path);
                }
                UiUpdateMsg::Error(err_msg) => {
                    eprintln!("Error: {}", err_msg);
                    self.last_error = Some(err_msg);
                }
            }
        }
    }
}
