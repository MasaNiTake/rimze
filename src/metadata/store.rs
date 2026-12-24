//! メタデータドキュメントの永続ストア(redb)。
//!
//! - `documents_v1`: コンテナパス → ドキュメント JSON
//! - `tags_v1`     : 正規化タグキー → コンテナパスの JSON 配列(転置インデックス)
//! - `scanned_v1`  : コンテナパス → スキャン記録(メタデータの有無を問わない)
//!
//! 書き込みはバックグラウンドタスクで行い、UI スレッドは起動時に一括ロードした
//! メモリ上の [`StoreIndex`] を参照する。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::lua_rules::LuaRuleSet;
use super::MetadataDocument;

const DOCUMENTS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("documents_v1");
const TAGS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("tags_v1");
const SCANNED_TABLE: TableDefinition<&str, &str> = TableDefinition::new("scanned_v1");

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

/// コンテナのスキャン記録(メタデータの有無は問わない)。
///
/// - `fingerprint`: コンテナ(サイズと最終更新時刻)の fingerprint。変わっていない限り再解析しない。
/// - `rules_digest`: スキャン時のルールセット全体の digest。ルールが変わったら再解析する。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedRecord {
    /// スキャン時のコンテナの fingerprint。
    pub fingerprint: String,
    /// スキャン時のルールセットの digest。
    #[serde(default)]
    pub rules_digest: String,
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
    ///
    /// 読み取り専用トランザクションではテーブルを作成できないため、
    /// ここで全テーブルを(既に存在すれば何もせず)作成しておく。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let db = Database::create(path)?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(DOCUMENTS_TABLE)?;
            let _ = write_txn.open_table(TAGS_TABLE)?;
            let _ = write_txn.open_table(SCANNED_TABLE)?;
        }
        write_txn.commit()?;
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

    /// ドキュメントとそのタグ転置エントリを削除する(ルール変更時の無効化などに使う)。
    pub fn remove(&self, container: &str) -> Result<(), StoreError> {
        let write_txn = self.db.begin_write()?;
        {
            let mut documents = write_txn.open_table(DOCUMENTS_TABLE)?;
            let old_json: Option<String> = documents
                .remove(container)?
                .map(|old| old.value().to_string());
            if let Some(old_json) = old_json {
                if let Ok(old_doc) = serde_json::from_str::<MetadataDocument>(&old_json) {
                    let mut tag_index = write_txn.open_table(TAGS_TABLE)?;
                    for tag in &old_doc.tags {
                        remove_path(&mut tag_index, &tag.key(), container)?;
                    }
                }
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// コンテナのスキャン記録を保存する(メタデータの有無は問わない)。
    pub fn mark_scanned(&self, container: &str, record: &ScannedRecord) -> Result<(), StoreError> {
        let json = serde_json::to_string(record)?;
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(SCANNED_TABLE)?;
            table.insert(container, json.as_str())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// 全スキャン記録を削除する(ルール変更時に一括で再解析させる場合に使う)。
    pub fn clear_scanned(&self) -> Result<(), StoreError> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(SCANNED_TABLE)?;
            let keys: Vec<String> = table
                .iter()?
                .filter_map(|record| record.ok())
                .map(|(key, _)| key.value().to_string())
                .collect();
            for key in keys {
                table.remove(key.as_str())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// 全ドキュメントとスキャン記録をロードし、メモリ上のインデックスを構築する。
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
        let table = read_txn.open_table(SCANNED_TABLE)?;
        for record in table.iter()? {
            let (key, value) = record?;
            let container = key.value();
            match serde_json::from_str::<ScannedRecord>(value.value()) {
                Ok(scanned) => {
                    index.scanned.insert(PathBuf::from(container), scanned);
                }
                Err(e) => warn!("スキャン記録の解析に失敗しました: {e}"),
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

/// ルール変更の反映結果([`StoreIndex::invalidate_stale`] の戻り値)。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaleChanges {
    /// 現在のルールと照合して無効化したドキュメントのコンテナパス。
    pub removed_documents: Vec<PathBuf>,
    /// ルールセットの digest が変わり、スキャン記録をすべて無効化したかどうか。
    pub scanned_cleared: bool,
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
    /// スキャン済みコンテナ → スキャン記録(メタデータの有無は問わない)。
    scanned: HashMap<PathBuf, ScannedRecord>,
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

    /// コンテナをスキャン済みとして記録する。
    pub fn mark_scanned(&mut self, path: &Path, record: ScannedRecord) {
        self.scanned.insert(path.to_path_buf(), record);
    }

    /// コンテナが現在の fingerprint・ルールセットのままスキャン済みかどうか。
    ///
    /// メタデータが無かったコンテナもスキャン済みなら `true` を返す(再解析を省略する)。
    pub fn is_scanned(&self, path: &Path, fingerprint: &str, rules_digest: &str) -> bool {
        self.scanned.get(path).is_some_and(|record| {
            record.fingerprint == fingerprint && record.rules_digest == rules_digest
        })
    }

    /// 現在のルールセットと照合し、古くなったドキュメントとスキャン記録を無効化する。
    ///
    /// - ドキュメント: 適用ルールのソースハッシュが現在と異なるか、ルールが存在しないものを除去
    /// - スキャン記録: ルールセットの digest が変わった場合、全体を無効化
    ///   (メタデータが無かった結果はどのルールで判定されたか分からないため)
    ///
    /// 除去したドキュメントは戻り値で通知するので、呼び出し側でストアからも削除すること。
    pub fn invalidate_stale(&mut self, rules: &LuaRuleSet) -> StaleChanges {
        let rule_hashes = rules.rule_hashes();
        let current_hashes: HashMap<&str, &str> = rule_hashes
            .iter()
            .map(|(name, hash)| (name.as_str(), hash.as_str()))
            .collect();
        let stale_documents: Vec<PathBuf> = self
            .documents
            .iter()
            .filter(|(_, doc)| {
                current_hashes
                    .get(doc.rule.as_str())
                    .is_none_or(|current| *current != doc.rule_hash)
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in &stale_documents {
            if let Some(old) = self.documents.remove(path) {
                for tag in &old.tags {
                    Self::remove_from_tag_index(&mut self.tag_index, &tag.key(), path);
                }
            }
        }

        let rules_digest = rules.digest();
        let scanned_cleared = self
            .scanned
            .values()
            .any(|record| record.rules_digest != rules_digest);
        if scanned_cleared {
            self.scanned.clear();
        }

        StaleChanges {
            removed_documents: stale_documents,
            scanned_cleared,
        }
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
