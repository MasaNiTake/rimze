//! ファイル・ディレクトリの読み込み（オープン・一覧取得・エントリ名解決）。
//!
//! 選択されたファイルを開く処理、ディレクトリ一覧と各 ZIP のエントリ名リストの
//! バックグラウンド取得、プリフェッチ用のキャッシュキー計算を担う。

use super::*;
use crate::content::{self, CacheKey, ComicFile, FileType, ImageExtension};
use std::{path::PathBuf, sync::Arc};
use tracing::{debug, warn};

impl MyApp {
    /// ドラッグ＆ドロップによって新しいファイルをオープンする処理を行います。
    pub(super) fn open_new_file(&mut self, path: PathBuf) {
        // UI スレッドから呼ばれるため try_lock を使用。
        // ロック取得失敗時はスキップ（新しいファイル読込時にキャッシュが再構築されるため実害は限定的）。
        if let Ok(mut cache) = self.image_cache.try_lock() {
            cache.clear();
        }
        self.content_file = None;
        self.directory = None;
        self.parent_directory = None;
        self.current_image_handle = None;
        self.load_and_open_path(path, InitialPage::First);
    }

    /// パスからファイルを読み込んで開く処理を共通化
    pub(super) fn load_and_open_path(&self, path: PathBuf, initial_page: InitialPage) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let sort_type = self.sort_files.clone();
        let sort_order = self.sort_order.clone();

        spawn_tracked(&self.tokio_rt, async move {
            let metadata_result = tokio::fs::metadata(&path).await;

            let is_dir = if let Ok(metadata) = metadata_result {
                metadata.is_dir()
            } else {
                let _ = tx.try_send(UiUpdateMsg::Error(format!(
                    "Failed to get metadata for {:?}",
                    path
                )));
                return;
            };

            if is_dir {
                // ディレクトリです。内容をリストアップし、最初または最後の画像ファイルを開きます。
                match comic_loader
                    .list_directory_paths(&path, &sort_type, &sort_order)
                    .await
                {
                    Ok(paths) => {
                        let file_to_open = match initial_page {
                            InitialPage::First => paths.iter().find(|p| {
                                ImageExtension::from_str(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or(""),
                                )
                                .is_some()
                            }),
                            InitialPage::Last => paths.iter().rfind(|p| {
                                ImageExtension::from_str(
                                    p.extension().and_then(|s| s.to_str()).unwrap_or(""),
                                )
                                .is_some()
                            }),
                        };

                        if let Some(p) = file_to_open {
                            // 画像ファイルが見つかりました。読み込みます。
                            match comic_loader.load_comic_file(p.clone()).await {
                                Ok(comic_file) => {
                                    let _ = tx.try_send(UiUpdateMsg::ComicFileLoaded(
                                        comic_file,
                                        initial_page,
                                    ));
                                }
                                Err(e) => {
                                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                                }
                            }
                        } else {
                            // ディレクトリ内に画像ファイルがありません。ディレクトリ自体を読み込みます。
                            let file_count = paths.len();
                            let dir = content::Directory {
                                path,
                                files: Arc::new(paths),
                                file_entries: Arc::new(vec![Vec::new(); file_count]),
                            };
                            let _ = tx.try_send(UiUpdateMsg::DirectoryLoaded(dir));
                        }
                    }
                    Err(e) => {
                        let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                    }
                }
            } else {
                // ファイルです。
                match comic_loader.load_comic_file(path).await {
                    Ok(comic_file) => {
                        let _ = tx.try_send(UiUpdateMsg::ComicFileLoaded(comic_file, initial_page));
                    }
                    Err(e) => {
                        let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                    }
                }
            }
        });
    }

    /// 指定されたComicFileを開き、表示の準備をします。
    pub(super) fn open_comic_file(&mut self, file: ComicFile, initial_page: InitialPage) {
        debug!("Opening comic file: {:?}", file.path);
        let path = file.path.clone();

        self.current_page_index = match initial_page {
            InitialPage::First => 0,
            InitialPage::Last => match &file.file_type {
                FileType::Zip(zip_file) => zip_file.entries.len().saturating_sub(1),
                _ => 0,
            },
        };
        self.content_file = Some(file);

        let container_path = if path.is_dir() {
            path.clone()
        } else {
            path.parent().unwrap_or(&path).to_path_buf()
        };

        let needs_reload = self
            .directory
            .as_ref()
            .map_or(true, |d| d.path != container_path);

        // 最初の1ページ表示を最優先するため、ライブラリ一覧取得（サムネイル生成含む）と
        // 隣接ページのプリフェッチを、最初の ImageLoaded 受信時まで遅延させる。
        // load_image_for_display 内の update_cache_and_prefetch も初回時はスキップされる。
        self.pending_initial_display = Some((container_path.clone(), needs_reload));
        // 選択したファイルの読込・表示をまっさきに行うため、最初の1ページ表示の完了まで
        // ThumbnailWorker のサムネイル生成も一時停止する（サムネイルが未生成のファイルを
        // 選んでも表示が遅れないようにする）。
        self.thumbnail_worker.pause();
        // さらに、投入済みのバックグラウンド重タスク（エントリ取得・プリフェッチ）の
        // 世代を上げて中断させる。これらは spawn_blocking プールとディスク I/O を占有し、
        // 選択ファイルの読込を遅らせるため、pause だけでは不十分。
        self.background_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if needs_reload {
            debug!(
                "Directory has changed to {:?}. Deferring file list load until first page is shown.",
                container_path
            );
            self.current_directory_path = Some(container_path.clone());
        } else {
            debug!(
                "Staying in the same directory ({:?}). No reload needed.",
                container_path
            );
            // 同じディレクトリの場合、サムネイルのフォーカスは即座に設定（軽い処理のため
            // 最初の1ページ表示に影響しない）。load_directory_content は不要。
            self.update_thumbnail_focus();
        }

        // 表示中ファイルのコンテナのメタデータが未取得なら、抽出をバックグラウンドで起動する
        // (最初の1ページ表示より後回しでよいため、遅延対象には含めない)。
        self.ensure_current_metadata();

        self.load_image_for_display();
    }

    /// 指定されたディレクトリの内容を非同期でロードします。
    pub(super) fn load_directory_content(&self, path: PathBuf, is_parent: bool) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let sort_type = self.sort_files.clone();
        let sort_order = self.sort_order.clone();

        let thumbnail_worker = self.thumbnail_worker.clone();
        let path_clone_outer = path.clone();

        // エントリ取得の中断判定ガードと同時実行制限セマフォ。
        // ユーザーが新しいファイルを選択したら残りの投入を打ち切り、
        // 打ち切り後の結果（長さが paths と一致しない）も反映しない。
        let file_entries_guard = content::TaskGuard::new(
            self.background_generation.clone(),
            self.background_generation
                .load(std::sync::atomic::Ordering::Acquire),
        );
        let file_entries_semaphore = self.file_entries_semaphore.clone();

        spawn_tracked(&self.tokio_rt, async move {
            match comic_loader
                .list_directory_paths(&path_clone_outer, &sort_type, &sort_order)
                .await
            {
                Ok(paths) => {
                    debug!("Loaded directory: {:?}", path_clone_outer);

                    // 親ディレクトリでない場合、サムネイル生成を開始します
                    if !is_parent {
                        thumbnail_worker.new_list(paths.clone());
                    }

                    // 即座に DirectoryLoaded を送信（file_entries は空）。
                    // UI 側でファイル一覧を即時表示できるようにするため、
                    // 各 ZIP のエントリ名リスト取得は後でバックグラウンドに行う。
                    let file_count = paths.len();
                    let dir = content::Directory {
                        path: path_clone_outer.clone(),
                        files: Arc::new(paths.clone()),
                        file_entries: Arc::new(vec![Vec::new(); file_count]),
                    };
                    let msg = if is_parent {
                        UiUpdateMsg::ParentDirectoryLoaded(dir)
                    } else {
                        UiUpdateMsg::DirectoryLoaded(dir)
                    };
                    let _ = tx.try_send(msg);

                    // 各 ZIP のエントリ名リストをバックグラウンドで取得し、
                    // 完了後に FileEntriesUpdated を送信する。
                    // 親ディレクトリも含めて取得する（兄弟ディレクトリプリフェッチで
                    // 親ディレクトリ内の ZIP エントリ名を解決するために必要）。
                    match comic_loader
                        .get_file_entries(
                            paths,
                            file_entries_guard.clone(),
                            file_entries_semaphore.clone(),
                        )
                        .await
                    {
                        Ok(file_entries) => {
                            // 新しいファイル選択で打ち切った後は長さが一致しないため
                            // 結果を反映しない（次回のロードで再取得される）。
                            if !file_entries_guard.is_cancelled() {
                                let _ = tx.try_send(UiUpdateMsg::FileEntriesUpdated(
                                    path_clone_outer,
                                    Arc::new(file_entries),
                                ));
                            }
                        }
                        Err(e) => {
                            warn!("file_entries 取得エラー: {e}");
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                }
            }
        });
    }

    /// 親ディレクトリ内の兄弟ディレクトリ（現在のディレクトリ以外のサブディレクトリ）
    /// の内容をバックグラウンドで読み込みます。
    ///
    /// `self.directory` と `self.parent_directory` が両方設定されている場合、
    /// 親ディレクトリのファイルリストから現在のディレクトリの前後 ±10 エントリ以内の
    /// ディレクトリを特定し、それぞれの内容を非同期で読み込みます。
    /// 読み込み完了後に [`UiUpdateMsg::SiblingDirectoryLoaded`] を送信します。
    pub(super) fn try_load_sibling_directories(&self) {
        const NEIGHBOR_PARENT: usize = 10;

        let Some(parent_dir) = &self.parent_directory else {
            return;
        };
        let Some(current_dir) = &self.directory else {
            return;
        };
        let Some(center_idx) = parent_dir.files.iter().position(|p| p == &current_dir.path) else {
            return;
        };

        let start = center_idx.saturating_sub(NEIGHBOR_PARENT);
        let end = (center_idx + NEIGHBOR_PARENT).min(parent_dir.files.len().saturating_sub(1));

        for i in start..=end {
            let p = &parent_dir.files[i];
            // 現在のディレクトリ自体はスキップ
            if p == &current_dir.path {
                continue;
            }
            // 既に読み込み済みならスキップ
            if self.sibling_directories.contains_key(p) {
                continue;
            }

            let path = p.clone();
            let comic_loader = self.comic_loader.clone();
            let tx = self.update_tx.clone();
            let sort_type = self.sort_files.clone();
            let sort_order = self.sort_order.clone();

            // エントリ取得の中断判定ガードと同時実行制限セマフォ
            // （load_directory_content と同様の制御を兄弟ディレクトリにも適用）。
            let file_entries_guard = content::TaskGuard::new(
                self.background_generation.clone(),
                self.background_generation
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            let file_entries_semaphore = self.file_entries_semaphore.clone();

            spawn_tracked(&self.tokio_rt, async move {
                // ディレクトリかどうか確認
                let metadata = match tokio::fs::metadata(&path).await {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if !metadata.is_dir() {
                    return;
                }

                // ディレクトリ内容を読み込み
                match comic_loader
                    .list_directory_paths(&path, &sort_type, &sort_order)
                    .await
                {
                    Ok(paths) => {
                        let file_count = paths.len();
                        // 即座に SiblingDirectoryLoaded を送信（file_entries は空）
                        let dir = content::Directory {
                            path: path.clone(),
                            files: Arc::new(paths.clone()),
                            file_entries: Arc::new(vec![Vec::new(); file_count]),
                        };
                        let _ = tx.try_send(UiUpdateMsg::SiblingDirectoryLoaded(dir));

                        // 各 ZIP のエントリ名リストをバックグラウンド取得
                        match comic_loader
                            .get_file_entries(
                                paths,
                                file_entries_guard.clone(),
                                file_entries_semaphore.clone(),
                            )
                            .await
                        {
                            Ok(file_entries) => {
                                // 新しいファイル選択で打ち切った後は長さが一致しないため
                                // 結果を反映しない（次回のロードで再取得される）。
                                if !file_entries_guard.is_cancelled() {
                                    let _ = tx.try_send(UiUpdateMsg::FileEntriesUpdated(
                                        path,
                                        Arc::new(file_entries),
                                    ));
                                }
                            }
                            Err(e) => {
                                warn!("sibling file_entries 取得エラー: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        warn!("sibling directory 読込エラー: {e}");
                    }
                }
            });
        }
    }

    /// 指定された ZIP パスのエントリ名リストを、全ディレクトリソースから検索して返します。
    ///
    /// 検索対象: `content_file`（現在開いている ZIP）→ `directory`（現在のディレクトリ）
    /// → `parent_directory`（親ディレクトリ）→ `sibling_directories`（兄弟ディレクトリ）。
    /// プリフェッチループで `CacheKey::ZipEntry` のエントリ名を正しく解決するために使用します。
    pub(super) fn resolve_zip_entries(&self, zip_path: &std::path::Path) -> Option<Vec<String>> {
        // 1. 現在開いているファイル
        if let Some(file) = &self.content_file {
            if file.path.as_path() == zip_path {
                if let FileType::Zip(zip_file) = &file.file_type {
                    return Some(zip_file.entries.clone());
                }
            }
        }
        // 2. 現在のディレクトリ
        if let Some(dir) = &self.directory {
            if let Some(idx) = dir.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = dir.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        // 3. 親ディレクトリ
        if let Some(dir) = &self.parent_directory {
            if let Some(idx) = dir.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = dir.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        // 4. 兄弟ディレクトリ
        for sibling in self.sibling_directories.values() {
            if let Some(idx) = sibling.files.iter().position(|p| p.as_path() == zip_path) {
                if let Some(entries) = sibling.file_entries.get(idx) {
                    if !entries.is_empty() {
                        return Some(entries.clone());
                    }
                }
            }
        }
        None
    }

    /// 現在の `content_file` と `current_page_index` からキャッシュキーを計算します。
    ///
    /// [`FileType::Image`] の場合はファイルパス、[`FileType::Zip`] の場合は
    /// `(パス, ページインデックス)` をキーとします。それ以外は `None` を返します。
    pub(super) fn current_cache_key(&self) -> Option<CacheKey> {
        let file = self.content_file.as_ref()?;
        match &file.file_type {
            FileType::Image(_) => Some(CacheKey::File(file.path.clone())),
            FileType::Zip(_) => Some(CacheKey::ZipEntry(
                file.path.clone(),
                self.current_page_index,
            )),
            _ => None,
        }
    }
}
