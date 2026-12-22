//! 画像の表示（キャッシュ取得・デコード・サムネイル生成トリガ）。
//!
//! 現在の `content_file` / `current_page_index` に対応する画像をキャッシュから
//! 取得するかソースから読み込み、デコードして UI へ表示する。表示完了後の
//! サムネイル生成・プリフェッチの起動もここで制御する。

use super::*;
use crate::content::{self, CacheKey, ComicFile, FileType};
use crate::thumbnail;
use std::sync::Arc;
use tracing::debug;

impl MyApp {
    /// 現在の`content_file`と`current_page_index`に基づいて画像を表示します。
    pub(super) fn load_image_for_display(&mut self) {
        let file = match self.content_file.as_ref() {
            Some(f) => f.clone(),
            None => return,
        };
        let page_index = self.current_page_index;

        let key = match &file.file_type {
            FileType::Image(_) => CacheKey::File(file.path.clone()),
            FileType::Zip(_) => CacheKey::ZipEntry(file.path.clone(), page_index),
            _ => return,
        };

        // UI スレッド（同期コンテキスト）から呼ばれるため try_lock を使用。
        // ロック取得失敗時は「キャッシュミス扱いでソースから読み込む」に倒し、表示遅延を防ぐ。
        let cached = self
            .image_cache
            .try_lock()
            .ok()
            .and_then(|mut cache| cache.get(&key));

        if let Some(image_data) = cached {
            debug!("Cache hit for {:?}", key);
            // `image_data` は `Arc<Vec<u8>>`。デコードは `&[u8]` で借用し、フルコピーは発生しない。
            self.decode_and_display(image_data.as_slice());
            // サムネイル生成タスクへは `Arc` をムーブ（参照カウント増加以外のコストなし）。
            // 最初の1ページ表示待ちの間はサムネイル生成をスキップし、
            // 選択ファイルの内容表示を最優先する。
            if self.pending_initial_display.is_none() {
                // サムネイル生成タスクへは `Arc` をムーブ（参照カウント増加以外のコストなし）。
                self.try_trigger_thumbnail(file, page_index, image_data);
            }
        } else {
            debug!("Cache miss for {:?}. Loading from source.", key);
            self.load_from_source_and_display(file, page_index, key.clone());
        }

        // 最初の1ページ表示を最優先するため、初回オープン時（pending_initial_display
        // がセットされている間）は隣接ページのプリフェッチをスキップする。
        // プリフェッチは ImageLoaded 受信時に遅延起動される。
        if self.pending_initial_display.is_none() {
            self.update_cache_and_prefetch(&key);
        }
    }

    /// サムネイル生成をバックグラウンドで試行します。
    ///
    /// `image_data` は `Arc<Vec<u8>>` を受け取り、spawn タスクへそのままムーブする。
    /// `&[u8]` ではなく `Arc` で受け渡すことで、UI スレッドでのフルコピーを回避する
    /// （spawn タスクは `'static` な所有権データを必要とするため）。
    ///
    /// 画像デコード + 縮小 + WebP エンコードは CPU 重処理のため、`spawn_blocking` で
    /// 実行し、ランタイムワーカースレッド（非同期タスクの駆動に使用）を占有しない
    /// ようにする。これにより表示・ナビゲーションに関わる非同期タスクの遅延を防ぐ。
    fn try_trigger_thumbnail(&self, file: ComicFile, page_index: usize, image_data: Arc<Vec<u8>>) {
        // ZIPの場合は最初のページのみ、画像の場合はその画像のみ
        let should_generate = match &file.file_type {
            FileType::Image(_) => true,
            FileType::Zip(_) => page_index == 0,
            _ => false,
        };

        if should_generate {
            let path = file.path.clone();
            let handle = self.tokio_rt.spawn_blocking(move || {
                // ensure_thumbnail が Vec<u8> を取る現仕様のため、ワーカースレッド側で Vec 化する
                // （UI スレッドではないため、ここでのフルコピーは許容される）。
                thumbnail::ThumbnailManager::ensure_thumbnail(path, image_data.as_slice().to_vec());
            });
            // panic 監視は spawn_tracked と同様に watch タスクで行う。
            self.tokio_rt.spawn(async move {
                if let Err(join_err) = handle.await {
                    tracing::error!("サムネイル生成タスクがパニックしました: {join_err}");
                }
            });
        }
    }

    /// 現在開いているファイルの位置にサムネイル生成のフォーカスを設定します。
    ///
    /// [`thumbnail::ThumbnailWorker::new_list`] はフォーカスをリスト先頭（0）にリセットする
    /// ため、ディレクトリ一覧の再取得完了後（[`UiUpdateMsg::DirectoryLoaded`] 受信時）にも
    /// 呼び出すことで、サムネイル生成順をユーザーの現在位置中心に保つ。
    /// 現在位置周辺から生成することで、ナビゲーション先のファイル読込と遠いファイルの
    /// サムネイル生成が競合しにくくなる。
    pub(super) fn update_thumbnail_focus(&self) {
        if let Some(file) = &self.content_file {
            if let Some(dir) = &self.directory {
                if let Some(idx) = dir.files.iter().position(|p| p == &file.path) {
                    debug!("Setting thumbnail focus to index {} ({:?})", idx, file.path);
                    self.thumbnail_worker.set_focus(idx);
                }
            }
        }
    }

    /// ソースから画像を直接読み込み、表示し、キャッシュに格納する
    fn load_from_source_and_display(&self, file: ComicFile, page_index: usize, key: CacheKey) {
        let comic_loader = self.comic_loader.clone();
        let tx = self.update_tx.clone();
        let image_cache = self.image_cache.clone();
        // 最初の1ページ表示待ち（D&D/ファイル選択直後）かどうか。
        // 待ちの間はサムネイル生成をスキップし、選択ファイルの表示を最優先する
        // （サムネイルは ThumbnailWorker が new_list 処理で後から生成するため、
        // 結果的に二重生成の回避にもなる）。
        let defer_thumbnail = self.pending_initial_display.is_some();

        spawn_tracked(&self.tokio_rt, async move {
            // 処理時間計測の開始。読込内容（ファイルパス・ページ・エントリ名）をログ出力する。
            let read_start = std::time::Instant::now();
            match &file.file_type {
                FileType::Image(_) => debug!("画像読込開始: {:?}", file.path),
                FileType::Zip(zip_file) => {
                    if let Some(entry) = zip_file.entries.get(page_index) {
                        debug!(
                            "ZIP エントリ読込開始: {:?}[{}] = {}",
                            file.path, page_index, entry
                        );
                    }
                }
                _ => {}
            }

            let image_data_result = match &file.file_type {
                FileType::Image(_) => tokio::fs::read(&file.path).await.map_err(|e| e.into()),
                FileType::Zip(zip_file) => match zip_file.entries.get(page_index) {
                    Some(entry) => comic_loader
                        .load_image_from_zip(&zip_file.path, entry)
                        .await
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string())),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Page not found in zip",
                    )),
                },
                // FileType は Image/Zip 以外は上位（load_image_for_display 等）で return 済みだが、
                // 静的保証ではないため、安全側に倒して警告ログ付きで early return する。
                _ => {
                    tracing::warn!("未対応の FileType です: {:?}", file.file_type);
                    return;
                }
            };

            match image_data_result {
                Ok(data) => {
                    debug!(
                        "読込完了: {} バイト ({} KiB)、所要時間 {:?}",
                        data.len(),
                        data.len() / 1024,
                        read_start.elapsed()
                    );
                    // Vec<u8> を Arc で包み、キャッシュ挿入とデコード/サムネイルで共有（フルコピー回避）。
                    let data = Arc::new(data);
                    // 表示用の読み込みは insert（evict あり）で確実にキャッシュへ格納する。
                    // プリフェッチ（insert_prefetched_data）と異なり、LRU 古い順に evict
                    // してでも現在表示中の画像をキャッシュに残す。
                    image_cache.lock().await.insert(key, data.clone());
                    // キャッシュ挿入後のメモリ使用量をログ出力。
                    {
                        let cache = image_cache.lock().await;
                        let usage = cache.current_memory_usage();
                        debug!(
                            "キャッシュ使用量: {} バイト ({} MiB)",
                            usage,
                            usage / 1024 / 1024
                        );
                    }
                    let decode_start = std::time::Instant::now();
                    if let Some(color_image) = content::decode_bytes_to_color_image(&data) {
                        debug!("デコード完了: 所要時間 {:?}", decode_start.elapsed());
                        let _ = tx.try_send(UiUpdateMsg::ImageLoaded(color_image));

                        // サムネイル生成をこのタスク内からでも別タスクとしてキック。
                        // ただし最初の1ページ表示待ちの間（defer_thumbnail = true）は
                        // スキップし、選択ファイルの内容表示を最優先する。
                        let should_generate = !defer_thumbnail
                            && match &file.file_type {
                                FileType::Image(_) => true,
                                FileType::Zip(_) => page_index == 0,
                                _ => false,
                            };
                        if should_generate {
                            let path = file.path.clone();
                            // Arc の clone（参照カウントのみ）で共有し、ワーカー側で Vec 化する。
                            let data_for_thumb = data.clone();
                            // 画像デコード + 縮小 + WebP エンコードは CPU 重処理のため、
                            // ランタイムワーカーを占有しないよう spawn_blocking で実行する。
                            let handle = tokio::task::spawn_blocking(move || {
                                thumbnail::ThumbnailManager::ensure_thumbnail(
                                    path,
                                    data_for_thumb.as_slice().to_vec(),
                                );
                            });
                            tokio::spawn(async move {
                                if let Err(join_err) = handle.await {
                                    tracing::error!(
                                        "サムネイル生成タスクがパニックしました: {join_err}"
                                    );
                                }
                            });
                        }
                    } else {
                        let _ =
                            tx.try_send(UiUpdateMsg::Error("Failed to decode image".to_string()));
                    }
                }
                Err(e) => {
                    let _ = tx.try_send(UiUpdateMsg::Error(e.to_string()));
                }
            }
        });
    }

    /// バイトデータから画像をデコードしてUIに表示する
    ///
    /// `&[u8]` を受け取り、データのフルコピーなしでデコードする。
    fn decode_and_display(&self, image_data: &[u8]) {
        // UI スレッドから呼ばれるため try_send を使用（.await 不可）。
        let decode_start = std::time::Instant::now();
        debug!(
            "キャッシュヒット画像のデコード開始: {} バイト ({} KiB)",
            image_data.len(),
            image_data.len() / 1024
        );
        if let Some(color_image) = content::decode_bytes_to_color_image(image_data) {
            debug!(
                "デコード完了（キャッシュヒット）: 所要時間 {:?}",
                decode_start.elapsed()
            );
            let _ = self
                .update_tx
                .try_send(UiUpdateMsg::ImageLoaded(color_image));
        } else {
            let _ = self.update_tx.try_send(UiUpdateMsg::Error(
                "Failed to decode cached image".to_string(),
            ));
        }
    }
}
