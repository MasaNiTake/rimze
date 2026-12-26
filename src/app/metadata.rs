//! メタデータ(タグ)関連の状態操作。
//!
//! 抽出タスクの起動、抽出結果のメモリインデックスへの反映、タグ一覧の集計、
//! クエリ(AND / OR / SQL ライク)の再構築と評価、ファイル一覧の絞り込み判定を担う。

use super::*;
use crate::metadata::{self, query::QueryExpr, store::ScannedRecord, MetadataDocument};
use std::collections::HashSet;
use tracing::{debug, warn};

impl MyApp {
    /// 表示中ファイルに対応するメタデータのコンテナ(ZIP または開いているディレクトリ)を返す。
    pub(super) fn current_metadata_container(&self) -> Option<PathBuf> {
        let file = self.content_file.as_ref()?;
        if metadata::is_zip_path(&file.path) {
            Some(file.path.clone())
        } else {
            self.current_directory_path.clone()
        }
    }

    /// 表示中ファイルのメタデータを返す(未取得なら `None`)。
    pub(super) fn current_metadata(&self) -> Option<Arc<MetadataDocument>> {
        let container = self.current_metadata_container()?;
        self.metadata_index.get(&container)
    }

    /// 表示中ファイルのコンテナのメタデータが未取得なら、抽出をバックグラウンドで起動する。
    pub(super) fn ensure_current_metadata(&self) {
        let Some(container) = self.current_metadata_container() else {
            return;
        };
        if self.needs_extraction(&container) {
            self.spawn_metadata_extract(vec![container]);
        }
    }

    /// コンテナのメタデータ解析が必要かどうか。
    ///
    /// 既にドキュメントを保持しているか、現在の fingerprint のままスキャン済みなら
    /// 再解析しない(メタデータが無かったコンテナも 2 回目以降はスキップする)。
    /// fingerprint を取得できない場合は毎回試みる。
    fn needs_extraction(&self, container: &std::path::Path) -> bool {
        if !metadata::is_metadata_container(container)
            || self.metadata_index.get(container).is_some()
        {
            return false;
        }
        match metadata::container_fingerprint(container) {
            Some(fingerprint) => {
                !self
                    .metadata_index
                    .is_scanned(container, &fingerprint, &self.rules_digest)
            }
            None => true,
        }
    }

    /// 開いているディレクトリ内の未取得コンテナ(ZIP / サブディレクトリ)のメタデータを
    /// 一括でバックグラウンド抽出する。
    pub(super) fn ensure_directory_metadata(&self) {
        let Some(dir) = &self.directory else {
            return;
        };
        let targets: Vec<PathBuf> = dir
            .files
            .iter()
            .filter(|path| self.needs_extraction(path))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        debug!("メタデータを一括抽出します: {} 件", targets.len());
        self.spawn_metadata_extract(targets);
    }

    /// メタデータ抽出を起動する(抽出 → ストア保存 → [`UiUpdateMsg::MetadataUpdated`] で通知)。
    ///
    /// 同時実行は `metadata_semaphore` で制限し、新しいファイル選択(世代更新)で中断する。
    /// ストアを開けていない場合でも抽出結果はメモリインデックスへ反映される(永続化のみ省略)。
    fn spawn_metadata_extract(&self, containers: Vec<PathBuf>) {
        let extractor = Arc::clone(&self.metadata_extractor);
        let store = self.metadata_store.clone();
        let tx = self.update_tx.clone();
        let semaphore = Arc::clone(&self.metadata_semaphore);
        let guard = content::TaskGuard::new(
            Arc::clone(&self.background_generation),
            self.background_generation
                .load(std::sync::atomic::Ordering::Acquire),
        );
        let rules_digest = self.rules_digest.clone();

        spawn_tracked(&self.tokio_rt, async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            if guard.is_cancelled() {
                return;
            }
            let result = tokio::task::spawn_blocking(move || {
                // 解析前に fingerprint を確定し、解析結果の有無にかかわらずスキャン済みとして記録する
                // (2 回目以降はコンテナとルールセットが変わらない限り再解析しない)。
                let scanned: Vec<(PathBuf, String)> = containers
                    .iter()
                    .filter_map(|path| {
                        metadata::container_fingerprint(path).map(|fp| (path.clone(), fp))
                    })
                    .collect();
                let docs: Vec<Arc<MetadataDocument>> = extractor
                    .extract_batch(&containers)
                    .into_iter()
                    .map(Arc::new)
                    .collect();
                if let Some(store) = &store {
                    for doc in &docs {
                        if let Err(e) = store.upsert(doc) {
                            warn!("メタデータの保存に失敗しました: {e}");
                        }
                    }
                    for (path, fingerprint) in &scanned {
                        let record = ScannedRecord {
                            fingerprint: fingerprint.clone(),
                            rules_digest: rules_digest.clone(),
                        };
                        if let Err(e) = store.mark_scanned(&path.to_string_lossy(), &record) {
                            warn!("スキャン記録の保存に失敗しました: {e}");
                        }
                    }
                }
                (docs, scanned)
            })
            .await;
            match result {
                Ok((docs, scanned)) => {
                    let _ = tx.try_send(UiUpdateMsg::MetadataUpdated { docs, scanned });
                }
                Err(join_err) => warn!("メタデータ抽出タスクがパニックしました: {join_err}"),
            }
        });
    }

    /// スキャン完了結果をメモリインデックスへ反映し、クエリ結果を更新する。
    pub(super) fn apply_metadata_update(
        &mut self,
        docs: Vec<Arc<MetadataDocument>>,
        scanned: Vec<(PathBuf, String)>,
    ) {
        for (path, fingerprint) in scanned {
            let record = ScannedRecord {
                fingerprint,
                rules_digest: self.rules_digest.clone(),
            };
            self.metadata_index.mark_scanned(&path, record);
        }
        for doc in docs {
            self.metadata_index.upsert(doc);
        }
        self.tag_summary_dirty = true;
        self.recompute_query_result();
    }

    /// タグ一覧(頻度降順)を必要に応じて再集計する。
    ///
    /// 毎フレーム呼ばれるため、ダーティフラグが立っているときだけ計算する。
    pub(super) fn refresh_tag_summary(&mut self) {
        if !self.tag_summary_dirty {
            return;
        }
        self.tag_summary = match &self.directory {
            Some(dir) => self.metadata_index.tag_summary(
                dir.files
                    .iter()
                    .filter(|path| metadata::is_metadata_container(path))
                    .map(|path| path.as_path()),
            ),
            None => Vec::new(),
        };
        self.tag_summary_dirty = false;
    }

    /// クエリの評価結果(表示対象パス集合)を再計算する。
    pub(super) fn recompute_query_result(&mut self) {
        self.query_result = match &self.query_expr {
            Some(expr) => {
                let index = &self.metadata_index;
                expr.eval(&|key| index.lookup(key))
            }
            None => HashSet::new(),
        };
    }

    /// GUI の選択状態(選択タグ・モード)からクエリ式を再構築し、テキスト欄へ同期する。
    pub(super) fn rebuild_query_from_selection(&mut self) {
        self.query_expr = QueryExpr::from_selection(self.query_mode, &self.selected_tags);
        self.query_text = self
            .query_expr
            .as_ref()
            .map(|expr| expr.to_sql_like())
            .unwrap_or_default();
        self.query_error = None;
        self.recompute_query_result();
    }

    /// クエリをすべて解除する。
    pub(super) fn clear_query(&mut self) {
        self.selected_tags.clear();
        self.query_expr = None;
        self.query_text.clear();
        self.query_error = None;
        self.recompute_query_result();
    }
}

/// ファイルが絞り込み条件(ファイル名フィルタ × タグクエリ)を満たすかどうか。
///
/// - `name_filter` が空ならファイル名条件は無視する(大文字小文字を区別しない部分一致)。
/// - `query_result` が `None` ならタグクエリは未設定(全件表示)。
///
/// UI のファイル一覧(`view`)とナビゲーション(`navigation`)で共有する。
pub(crate) fn file_matches_filters(
    path: &std::path::Path,
    name_filter: &str,
    query_result: Option<&HashSet<PathBuf>>,
) -> bool {
    let name_ok = name_filter.is_empty()
        || path
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase().contains(name_filter))
            .unwrap_or(false);
    if !name_ok {
        return false;
    }
    match query_result {
        None => true,
        Some(result) => result.contains(path),
    }
}
