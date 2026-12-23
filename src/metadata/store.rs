//! メタデータドキュメントの永続ストア(redb)。
//!
//! - `documents_v1`: コンテナパス → ドキュメント JSON
//! - `tags_v1`     : 正規化タグキー → コンテナパスの JSON 配列(転置インデックス)
//!
//! 書き込みはバックグラウンドタスクで行い、UI スレッドは起動時に一括ロードした
//! メモリ上の [`StoreIndex`] を参照する。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use tracing::warn;

use super::MetadataDocument;

const DOCUMENTS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("documents_v1");
const TAGS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("tags_v1");

/// ストア操作のエラー(原因の文字列表現を保持)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<redb::DatabaseError> for StoreError {
    fn from(e: redb::DatabaseError) -> Self {
        Self(e.to_string())
    }
}

impl From<redb::TransactionError> for StoreError {
    fn from(e: redb::TransactionError) -> Self {
        Self(e.to_string())
    }
}

impl From<redb::TableError> for StoreError {
    fn from(e: redb::TableError) -> Self {
        Self(e.to_string())
    }
}

impl From<redb::StorageError> for StoreError {
    fn from(e: redb::StorageError) -> Self {
        Self(e.to_string())
    }
}

impl From<redb::CommitError> for StoreError {
    fn from(e: redb::CommitError) -> Self {
        Self(e.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self(e.to_string())
    }
}

/// メタデータの永続ストア。
pub struct MetadataStore {
    db: Database,
}

impl std::fmt::Debug for MetadataStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataStore").finish_non_exhaustive()
    }
}

impl MetadataStore {
    /// ストアを開く(ファイルがなければ作成する)。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let db = Database::create(path)?;
        Ok(Self { db })
    }

    /// ドキュメントを保存し、タグ転置インデックスを更新する。
    ///
    /// 既存のドキュメントがある場合は旧タグの転置エントリを除去してから
    /// 新しいタグを登録する。
    pub fn upsert(&self, doc: &MetadataDocument) -> Result<(), StoreError> {
        let json = serde_json::to_string(doc)?;
        let write_txn = self.db.begin_write()?;
        {
            let mut documents = write_txn.open_table(DOCUMENTS_TABLE)?;
            let mut tag_index = write_txn.open_table(TAGS_TABLE)?;

            if let Some(old) = documents.get(doc.container.as_str())? {
                if let Ok(old_doc) = serde_json::from_str::<MetadataDocument>(old.value()) {
                    for tag in &old_doc.tags {
                        remove_path(&mut tag_index, &tag.key(), &doc.container)?;
                    }
                }
            }

            documents.insert(doc.container.as_str(), json.as_str())?;
            for tag in &doc.tags {
                add_path(&mut tag_index, &tag.key(), &doc.container)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// 全ドキュメントをロードし、メモリ上のインデックスを構築する。
    pub fn load_all(&self) -> Result<StoreIndex, StoreError> {
        let mut index = StoreIndex::default();
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(DOCUMENTS_TABLE)?;
        for record in table.iter()? {
            let (_, value) = record?;
            match serde_json::from_str::<MetadataDocument>(value.value()) {
                Ok(doc) => index.upsert(Arc::new(doc)),
                Err(e) => warn!("メタデータドキュメントの解析に失敗しました: {e}"),
            }
        }
        Ok(index)
    }
}

/// タグ転置インデックスにパスを追加する。
fn add_path(
    table: &mut redb::Table<&str, &str>,
    tag_key: &str,
    container: &str,
) -> Result<(), StoreError> {
    let mut paths = read_paths(table, tag_key)?;
    if !paths.iter().any(|p| p == container) {
        paths.push(container.to_string());
        let json = serde_json::to_string(&paths)?;
        table.insert(tag_key, json.as_str())?;
    }
    Ok(())
}

/// タグ転置インデックスからパスを除去する(空になったらエントリ自体を削除)。
fn remove_path(
    table: &mut redb::Table<&str, &str>,
    tag_key: &str,
    container: &str,
) -> Result<(), StoreError> {
    let mut paths = read_paths(table, tag_key)?;
    let before = paths.len();
    paths.retain(|p| p != container);
    if paths.len() == before {
        return Ok(());
    }
    if paths.is_empty() {
        table.remove(tag_key)?;
    } else {
        let json = serde_json::to_string(&paths)?;
        table.insert(tag_key, json.as_str())?;
    }
    Ok(())
}

/// タグ転置エントリのパス列を読み取る。
fn read_paths(table: &redb::Table<&str, &str>, tag_key: &str) -> Result<Vec<String>, StoreError> {
    match table.get(tag_key)? {
        Some(value) => Ok(serde_json::from_str(value.value()).unwrap_or_default()),
        None => Ok(Vec::new()),
    }
}

/// タグ一覧表示用の集計エントリ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSummary {
    /// 正規化タグキー。
    pub key: String,
    /// 表示名(原表記)。
    pub display: String,
    /// 該当コンテナ数。
    pub count: usize,
}

/// メモリ上のメタデータインデックス(UI スレッドからの参照用)。
///
/// 起動時にストアから一括ロードし、以後は抽出完了メッセージで増分更新する。
#[derive(Debug, Default)]
pub struct StoreIndex {
    /// コンテナパス → ドキュメント。
    documents: HashMap<PathBuf, Arc<MetadataDocument>>,
    /// 正規化タグキー → コンテナパス集合(転置インデックス)。
    tag_index: HashMap<String, HashSet<PathBuf>>,
    /// 正規化タグキー → 表示名(最初に登録された原表記)。
    tag_display: HashMap<String, String>,
}

impl StoreIndex {
    /// ドキュメントを登録(更新)し、転置インデックスを張り替える。
    pub fn upsert(&mut self, doc: Arc<MetadataDocument>) {
        let path = PathBuf::from(&doc.container);
        if let Some(old) = self.documents.insert(path.clone(), Arc::clone(&doc)) {
            for tag in &old.tags {
                Self::remove_from_tag_index(&mut self.tag_index, &tag.key(), &path);
            }
        }
        for tag in &doc.tags {
            let key = tag.key();
            self.tag_index
                .entry(key.clone())
                .or_default()
                .insert(path.clone());
            self.tag_display.entry(key).or_insert_with(|| tag.display());
        }
    }

    /// ドキュメントを取得する。
    pub fn get(&self, path: &Path) -> Option<Arc<MetadataDocument>> {
        self.documents.get(path).cloned()
    }

    /// 登録済みドキュメント数を返す。
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// タグキー → パス集合の検索(クエリ評価用)。
    pub fn lookup(&self, tag_key: &str) -> HashSet<PathBuf> {
        self.tag_index.get(tag_key).cloned().unwrap_or_default()
    }

    /// 特定コンテナ集合内でのタグ頻度を集計する(頻度降順、同率ならキー昇順)。
    pub fn tag_summary<'a>(&self, containers: impl Iterator<Item = &'a Path>) -> Vec<TagSummary> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for container in containers {
            if let Some(doc) = self.documents.get(container) {
                for tag in &doc.tags {
                    *counts.entry(tag.key()).or_default() += 1;
                }
            }
        }
        let mut summary: Vec<TagSummary> = counts
            .into_iter()
            .map(|(key, count)| {
                let display = self
                    .tag_display
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| key.clone());
                TagSummary {
                    key,
                    display,
                    count,
                }
            })
            .collect();
        summary.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
        summary
    }

    /// 転置インデックスからパスを除去する(空になったらキー自体を削除)。
    fn remove_from_tag_index(
        tag_index: &mut HashMap<String, HashSet<PathBuf>>,
        tag_key: &str,
        path: &Path,
    ) {
        if let Some(set) = tag_index.get_mut(tag_key) {
            set.remove(path);
            if set.is_empty() {
                tag_index.remove(tag_key);
            }
        }
    }
}
