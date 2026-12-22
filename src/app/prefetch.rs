//! 隣接ページのプリフェッチ。
//!
//! 現在位置を中心に、前後のファイル・ZIP エントリを読込順（中心に近い順）で
//! 事前読み込みする。範囲外キャッシュの evict もここで行う。

use super::*;
use crate::content::{self, CacheKey, FileType, ImageExtension};
use std::{collections::HashSet, path::PathBuf, sync::Arc};
use tracing::debug;

impl MyApp {
    /// プリフェッチ対象キーを計算し、必要なプリフェッチタスクを開始する
    pub(super) fn update_cache_and_prefetch(&mut self, center_key: &CacheKey) {
        // 親ディレクトリ内の隣接エントリ数上限（前後それぞれ）。
        // 現在のディレクトリの前後のファイル・ディレクトリを対象とする。
        const NEIGHBOR_PARENT: usize = 10;

        let Some(all_keys) = (|| -> Option<Vec<CacheKey>> {
            let file = self.content_file.as_ref()?;

            // 親ディレクトリがあり、現在のディレクトリがそのリストに含まれている場合、
            // 親ディレクトリのファイルリストを基準に all_keys を構築する。
            // これにより兄弟ディレクトリや親ディレクトリ内の ZIP・画像も
            // プリフェッチ対象に含まれる（ディレクトリ境界をまたぐ）。
            if let Some(parent_dir) = self.parent_directory.as_ref() {
                if let Some(current_dir) = self.directory.as_ref() {
                    if let Some(center_idx) =
                        parent_dir.files.iter().position(|p| p == &current_dir.path)
                    {
                        let start = center_idx.saturating_sub(NEIGHBOR_PARENT);
                        let end = (center_idx + NEIGHBOR_PARENT)
                            .min(parent_dir.files.len().saturating_sub(1));

                        let mut keys = Vec::new();
                        for i in start..=end {
                            let p = &parent_dir.files[i];
                            let ext = p
                                .extension()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_lowercase();

                            if p == &current_dir.path {
                                // 現在のディレクトリ: 内部のファイルを展開
                                expand_directory_to_keys(current_dir, file, &mut keys);
                            } else if ext == "zip" {
                                // 親ディレクトリ内の ZIP: エントリ名リストから展開
                                let entries =
                                    parent_dir.file_entries.get(i).cloned().unwrap_or_default();
                                for page_idx in 0..entries.len() {
                                    keys.push(CacheKey::ZipEntry(p.clone(), page_idx));
                                }
                            } else if ImageExtension::from_str(&ext).is_some() {
                                // 親ディレクトリ内の画像
                                keys.push(CacheKey::File(p.clone()));
                            } else {
                                // 兄弟ディレクトリ: 読み込み済みなら展開
                                if let Some(sibling) = self.sibling_directories.get(p) {
                                    expand_directory_to_keys(sibling, file, &mut keys);
                                }
                            }
                        }
                        return Some(keys);
                    }
                }
            }

            // フォールバック1: 親ディレクトリがない場合、現在のディレクトリのみで構築。
            if let Some(dir) = self.directory.as_ref() {
                if dir.files.iter().any(|p| p == &file.path) {
                    let mut keys = Vec::new();
                    expand_directory_to_keys(dir, file, &mut keys);
                    return Some(keys);
                }
            }

            // フォールバック2: ディレクトリがない、またはファイルがリストにない場合。
            // 現在のファイル内のみの all_keys を構築する。
            match &file.file_type {
                FileType::Image(_) => None,
                FileType::Zip(zip_file) => Some(
                    (0..zip_file.entries.len())
                        .map(|i| CacheKey::ZipEntry(file.path.clone(), i))
                        .collect(),
                ),
                _ => None,
            }
        })() else {
            return;
        };

        // all_keys を protected set に変換（現在位置の±10ファイル範囲内のキー）。
        // 「現在位置から±10ファイル以内にない画像は evict する」要件に対応。
        let protected: HashSet<CacheKey> = all_keys.iter().cloned().collect();

        // UI スレッドから呼ばれるため try_lock を使用。
        // ロック取得失敗時はそのフレームのプリフェッチをスキップする。
        let keys_to_prefetch = match self.image_cache.try_lock() {
            Ok(mut cache) => {
                // 範囲外エントリを evict（protected set に含まれないキーを削除）
                cache.evict_outside_keys(&protected);
                // プリフェッチ対象キーを計算
                cache.compute_prefetch_keys(center_key, &all_keys)
            }
            Err(e) => {
                debug!(
                    "image_cache の try_lock に失敗したためプリフェッチキー計算をスキップします: {}",
                    e
                );
                return;
            }
        };

        // プリフェッチで開くファイル数を10ファイルに制限する。
        // compute_prefetch_keys は中心に近い順（読書順）にキーを返すため、
        // 最初の10ファイル分のキーのみを保持することで、近いファイルを優先する。
        // 「読み込むファイル数は10が限界」という要件に対応。
        const MAX_PREFETCH_FILES: usize = 10;
        let mut seen_files: Vec<PathBuf> = Vec::new();
        let keys_to_prefetch: Vec<CacheKey> = keys_to_prefetch
            .into_iter()
            .filter(|key| {
                let path: &PathBuf = match key {
                    CacheKey::File(p) => p,
                    CacheKey::ZipEntry(p, _) => p,
                };
                if seen_files.iter().any(|p| p == path) {
                    true
                } else if seen_files.len() < MAX_PREFETCH_FILES {
                    seen_files.push(path.clone());
                    true
                } else {
                    false
                }
            })
            .collect();

        if !keys_to_prefetch.is_empty() {
            debug!(
                "Prefetching {} keys from {} files.",
                keys_to_prefetch.len(),
                seen_files.len()
            );

            for key in keys_to_prefetch {
                // CacheKey::ZipEntry の index から該当エントリ名を解決する。
                // resolve_zip_entries が全ディレクトリソース（現在のファイル・
                // 現在のディレクトリ・親ディレクトリ・兄弟ディレクトリ）から
                // zip_path に対応するエントリ名リストを検索する。
                let zip_entry_name = match &key {
                    CacheKey::ZipEntry(zip_path, index) => self
                        .resolve_zip_entries(zip_path.as_path())
                        .and_then(|entries| entries.get(*index).cloned()),
                    _ => None,
                };

                let comic_loader = self.comic_loader.clone();
                let image_cache = self.image_cache.clone();
                // プリフェッチの中断判定ガードと同時実行制限セマフォ。
                // セマフォ取得を待っている間に新しいファイルが選択された場合は
                // 実行を開始せず中断する（選択ファイルの読込をまっさかに行うため）。
                let guard = content::TaskGuard::new(
                    self.background_generation.clone(),
                    self.background_generation
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                let semaphore = self.prefetch_semaphore.clone();
                spawn_tracked(&self.tokio_rt, async move {
                    // 同時実行数を制限して、選択ファイル読込用の blocking スレッドを確保する。
                    let Ok(_permit) = semaphore.acquire_owned().await else {
                        return;
                    };
                    // 待機後・実行前に世代チェック（新しいファイル選択なら中断）。
                    if guard.is_cancelled() {
                        return;
                    }
                    let data_result = match &key {
                        CacheKey::File(path) => {
                            debug!("プリフェッチ読込開始（単独画像）: {:?}", path);
                            tokio::fs::read(path).await.map_err(|e| e.to_string())
                        }
                        CacheKey::ZipEntry(zip_path, _) => {
                            // エントリ名が解決できない場合はスキップする
                            // （file_entries 未取得の ZIP など）。
                            let Some(entry_name) = zip_entry_name.as_ref() else {
                                return;
                            };
                            debug!("Prefetching ZIP entry: {:?}[{}]", zip_path, entry_name);
                            comic_loader
                                .load_image_from_zip(zip_path, entry_name)
                                .await
                                .map_err(|e| e.to_string())
                        }
                    };
                    if let Ok(data) = data_result {
                        // Vec<u8> を Arc で包んでキャッシュへ共有挿入（フルコピー回避）。
                        // 非同期タスク内のため lock().await で取得。
                        image_cache
                            .lock()
                            .await
                            .insert_prefetched_data(key, Arc::new(data));
                    }
                });
            }
        }
    }
}

/// ディレクトリ内のファイルを [`CacheKey`] のリストに展開する。
///
/// 現在のディレクトリ（`current_file` が含まれる）の場合は、前後の ZIP・画像数に
/// 制限を設ける（`NEIGHBOR_ZIPS` / `NEIGHBOR_IMAGES`）。
/// 兄弟ディレクトリ（`current_file` が含まれない）の場合は全ファイルを展開する
/// （`compute_prefetch_keys` のウィンドウ機能で前後1000ページに絞り込まれる）。
fn expand_directory_to_keys(
    dir: &content::Directory,
    current_file: &content::ComicFile,
    keys: &mut Vec<CacheKey>,
) {
    const NEIGHBOR_ZIPS: usize = 10;
    const NEIGHBOR_IMAGES: usize = 1000;

    let center_file_idx = dir.files.iter().position(|p| p == &current_file.path);
    let is_current_dir = center_file_idx.is_some();

    for (i, p) in dir.files.iter().enumerate() {
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if ext == "zip" {
            // 現在のディレクトリの場合は隣接 ZIP 数を制限
            if is_current_dir {
                let distance = i.abs_diff(center_file_idx.unwrap());
                if distance > NEIGHBOR_ZIPS {
                    continue;
                }
            }
            let entries: Vec<String> = if p == &current_file.path {
                match &current_file.file_type {
                    FileType::Zip(zip_file) => zip_file.entries.clone(),
                    _ => continue,
                }
            } else {
                dir.file_entries.get(i).cloned().unwrap_or_default()
            };
            for page_idx in 0..entries.len() {
                keys.push(CacheKey::ZipEntry(p.clone(), page_idx));
            }
        } else if ImageExtension::from_str(&ext).is_some() {
            // 現在のディレクトリの場合は隣接画像数を制限
            if is_current_dir {
                let distance = i.abs_diff(center_file_idx.unwrap());
                if distance > NEIGHBOR_IMAGES {
                    continue;
                }
            }
            keys.push(CacheKey::File(p.clone()));
        }
    }
}
