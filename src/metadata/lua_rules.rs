//! Lua スクリプトによるパースルールチェーン。
//!
//! 1 ルール = 1 Lua ファイル。各ルールは専用の環境テーブルでロードされ、
//! 以下のグローバル関数を定義する:
//! - `name() -> string`       : ルール表示名(任意)
//! - `match(text) -> boolean` : 処理可否(必須)
//! - `parse(text) -> table`   : `{ fields = {...}, tags = {...} }`(必須)
//!
//! 登録順に `match` → `parse` を試み、失敗すれば次のルールへフォールバックする。
//! 標準ライブラリは安全な部分のみロードし、命令数フックで無限ループを防止する。
//!
//! ## 構成
//!
//! - `default_rules` — 既定ルールのソース(バイナリ埋め込み)
//! - `engine`         — Lua VM の生成・サンドボックス・ルールチェーンの実行
//! - `convert`        — `parse` の戻り値を Rust 側の構造へ正規化
//! - このファイル     — ルールセットの読み込み・シード・ハッシュ計算
//!
//! ## ルールの配置
//!
//! Lua ファイルはリポジトリで管理しない。既定ルール(シンプル形式)のみ
//! [`DEFAULT_RULES`] としてバイナリに埋め込み、初回起動時(設定ディレクトリの
//! `rules/` に `.lua` が存在しない場合)にそこへ書き出す。利用者は書き出されたファイルを
//! 編集・追加・削除できる。追加のルールディレクトリ(例: カレントディレクトリの `rules/`)
//! も指定でき、設定ディレクトリの後に読み込まれる(同名ファイルは設定ディレクトリ側を優先)。

mod convert;
mod default_rules;
mod engine;

pub(crate) use default_rules::DEFAULT_RULES;
pub use engine::LuaRuleEngine;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::warn;

/// 1 ルール分のスクリプト。
#[derive(Debug, Clone)]
pub struct LuaRule {
    /// ルール名(ファイル名または `name()` の戻り値)。
    pub name: String,
    /// Lua ソース。
    pub source: String,
}

/// ルールセット。
#[derive(Debug, Clone, Default)]
pub struct LuaRuleSet {
    /// 登録順に評価されるルール列。
    pub rules: Vec<LuaRule>,
}

impl LuaRuleSet {
    /// 既定ルールのみのルールセットを生成する。
    pub fn defaults() -> Self {
        let rules = DEFAULT_RULES
            .iter()
            .map(|(name, source)| LuaRule {
                name: (*name).to_string(),
                source: (*source).to_string(),
            })
            .collect();
        Self { rules }
    }

    /// 複数のディレクトリからルールを読み込む。
    ///
    /// 先頭のディレクトリ(設定ディレクトリ)に `.lua` が 1 つもない場合は既定ルールを
    /// 書き出す。以降のディレクトリは追加のルールとして扱い、同名ファイルは
    /// 先に読み込んだ方(設定ディレクトリ側)を優先する。読み込みに失敗したファイルは
    /// 警告ログのみでスキップする。
    pub fn load_from_dirs(rules_dirs: &[PathBuf]) -> Self {
        let Some((primary, extras)) = rules_dirs.split_first() else {
            return Self::defaults();
        };
        let mut set = Self::default();
        let mut loaded_names = HashSet::new();
        load_rules_from_dir(primary, &mut set, &mut loaded_names);
        if set.rules.is_empty() {
            warn!("ルールファイルが存在しないため、既定ルールを書き出します: {primary:?}");
            seed_default_rules(primary);
            load_rules_from_dir(primary, &mut set, &mut loaded_names);
        }
        for dir in extras {
            load_rules_from_dir(dir, &mut set, &mut loaded_names);
        }
        if set.rules.is_empty() {
            return Self::defaults();
        }
        // 既定ルールと同名のルールは汎用フォールバックとして最後に評価する
        // (固有形式のルールが先にマッチできるようにする。sort_by_key は安定順序)。
        set.rules
            .sort_by_key(|rule| DEFAULT_RULES.iter().any(|(name, _)| *name == rule.name));
        set
    }

    /// 各ルールの `(名前, ソースのハッシュ)` を返す(保存済みドキュメントの無効化判定用)。
    pub fn rule_hashes(&self) -> Vec<(String, String)> {
        self.rules
            .iter()
            .map(|rule| (rule.name.clone(), super::hash_rule_source(&rule.source)))
            .collect()
    }

    /// ルールセット全体の digest(全ルールの名前とソースのハッシュをまとめたハッシュ)。
    ///
    /// メタデータが無かったコンテナのスキャン記録に保存し、ルールが変わったら
    /// 再解析が必要と判定するために使う。
    pub fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for rule in &self.rules {
            hasher.update(rule.name.as_bytes());
            hasher.update(rule.source.as_bytes());
        }
        hex::encode(hasher.finalize())
    }
}

/// ディレクトリ直下の `.lua` ファイルをパス順に `set` へ読み込む。
///
/// `loaded_names` に含まれるファイル名(拡張子込み)は既に読み済みのためスキップする。
fn load_rules_from_dir(dir: &Path, set: &mut LuaRuleSet, loaded_names: &mut HashSet<String>) {
    for path in list_rule_files(dir) {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !loaded_names.insert(file_name) {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(source) => {
                let name = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("rule")
                    .to_string();
                set.rules.push(LuaRule { name, source });
            }
            Err(e) => warn!("ルールの読み込みに失敗しました: {path:?} ({e})"),
        }
    }
}

/// ディレクトリ直下の `.lua` ファイルをパス順に並べて返す。
fn list_rule_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
        })
        .collect();
    paths.sort();
    paths
}

/// 既定ルールを `rules_dir` 配下へ `.lua` ファイルとして書き出す(既存ファイルは上書きしない)。
fn seed_default_rules(rules_dir: &Path) {
    if std::fs::create_dir_all(rules_dir).is_err() {
        warn!("ルールディレクトリの作成に失敗しました: {rules_dir:?}");
        return;
    }
    for (name, source) in DEFAULT_RULES {
        let path = rules_dir.join(format!("{name}.lua"));
        if path.exists() {
            continue;
        }
        if let Err(e) = std::fs::write(&path, source) {
            warn!("既定ルールの書き出しに失敗しました: {path:?} ({e})");
        }
    }
}
