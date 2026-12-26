//! コンテナ(ZIP / ディレクトリ)からのメタデータ検出・抽出。
//!
//! - ZIP: アーカイブ直下(エントリ名に `/` を含まない)の `.txt`
//! - ディレクトリ: 直下の `.txt`(サブディレクトリは探索しない)
//!
//! 候補を自然順ソート順に確認し、最初にルールがマッチしたものを採用する。
//! 同期 I/O を行うため、UI を阻塞しないよう `spawn_blocking` 内から呼び出すこと。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use natural_sort_rs::NaturalSort;
use tracing::{debug, warn};
use zip::ZipArchive;

use super::lua_rules::{LuaRuleEngine, LuaRuleSet};
use super::{decode_text, is_zip_path, MetadataDocument};

/// 1 ファイルあたりの読み込み上限バイト数。
const MAX_TEXT_BYTES: u64 = 1024 * 1024;

/// メタデータ抽出器。
///
/// ルールセットを共有し、コンテナから候補テキストを検出してルールチェーンで解析する。
pub struct MetadataExtractor {
    rules: Arc<LuaRuleSet>,
}

impl MetadataExtractor {
    /// ルールセットから抽出器を生成する。
    pub fn new(rules: Arc<LuaRuleSet>) -> Self {
        Self { rules }
    }

    /// 複数コンテナを一括抽出する(1 つの Lua VM を使い回す)。
    ///
    /// 解析できたコンテナのドキュメントのみを返す。
    pub fn extract_batch(&self, containers: &[PathBuf]) -> Vec<MetadataDocument> {
        let Ok(engine) = LuaRuleEngine::new(&self.rules) else {
            warn!("Lua エンジンの初期化に失敗しました");
            return Vec::new();
        };
        let mut results = Vec::new();
        for container in containers {
            if let Some(candidates) = collect_text_candidates(container) {
                if let Some(doc) = parse_candidates(&engine, container, candidates) {
                    results.push(doc);
                }
            }
        }
        results
    }
}

/// コンテナ直下の `.txt` 候補を (エントリ名, デコード済みテキスト) として返す。
///
/// 対象外のパス(存在しない・ZIP でないファイルなど)は `None`。
fn collect_text_candidates(container: &Path) -> Option<Vec<(String, String)>> {
    if container.is_dir() {
        collect_from_dir(container)
    } else if is_zip_path(container) {
        collect_from_zip(container)
    } else {
        None
    }
}

/// パスの拡張子が `.txt`(大文字小文字不問)かどうか。
fn is_txt(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
}

/// ZIP アーカイブ内の `.txt` 候補を読み取る。
///
/// アーカイブ直下に `.txt` がない場合は、最も浅い階層の `.txt` を候補とする
/// (単一のトップフォルダ配下に本文と `.txt` が並ぶ構造に対応する)。
/// `__MACOSX/` 配下はリソースフォークのため対象外とする。
fn collect_from_zip(zip_path: &Path) -> Option<Vec<(String, String)>> {
    let file = std::fs::File::open(zip_path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let txt_names: Vec<String> = archive
        .file_names()
        .filter(|name| !name.ends_with('/') && !name.starts_with("__MACOSX/"))
        .filter(|name| is_txt(Path::new(name)))
        .map(|name| name.to_string())
        .collect();
    if txt_names.is_empty() {
        debug!("ZIP に .txt が存在しないためメタデータはありません: {zip_path:?}");
        return Some(Vec::new());
    }
    let min_depth = txt_names
        .iter()
        .map(|name| name.bytes().filter(|b| *b == b'/').count())
        .min()
        .unwrap_or(0);
    let mut names: Vec<String> = txt_names
        .into_iter()
        .filter(|name| name.bytes().filter(|b| *b == b'/').count() == min_depth)
        .collect();
    debug!(
        "ZIP のメタデータ候補: {} 件 (階層の深さ {min_depth}) {zip_path:?}",
        names.len()
    );
    names.natural_sort::<str>();

    let mut result = Vec::new();
    for name in names {
        let Ok(entry) = archive.by_name(&name) else {
            continue;
        };
        if entry.size() > MAX_TEXT_BYTES {
            debug!(
                "メタデータ候補が大きいためスキップします: {name} ({})",
                entry.size()
            );
            continue;
        }
        let mut entry = entry;
        let mut buffer = Vec::with_capacity(entry.size() as usize);
        if entry.read_to_end(&mut buffer).is_err() {
            continue;
        }
        result.push((name, decode_text(&buffer)));
    }
    Some(result)
}

/// ディレクトリ直下の `.txt` 候補を読み取る。
fn collect_from_dir(dir: &Path) -> Option<Vec<(String, String)>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && is_txt(path))
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    names.natural_sort::<str>();

    let mut result = Vec::new();
    for name in names {
        let path = dir.join(&name);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_TEXT_BYTES {
            debug!(
                "メタデータ候補が大きいためスキップします: {name} ({})",
                metadata.len()
            );
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        result.push((name, decode_text(&bytes)));
    }
    Some(result)
}

/// 候補テキストを順にルールチェーンへ渡し、最初に解析できたものをドキュメント化する。
fn parse_candidates(
    engine: &LuaRuleEngine,
    container: &Path,
    candidates: Vec<(String, String)>,
) -> Option<MetadataDocument> {
    for (name, text) in candidates {
        if let Some(parsed) = engine.parse(&text) {
            debug!(
                "メタデータを抽出しました: {container:?} (ソース: {name}, ルール: {})",
                parsed.rule
            );
            let mut doc = MetadataDocument {
                container: container.to_string_lossy().into_owned(),
                source: name,
                rule: parsed.rule,
                rule_hash: parsed.rule_hash,
                fields: parsed.fields,
                tags: parsed.tags,
            };
            doc.dedup_tags();
            return Some(doc);
        }
    }
    None
}
