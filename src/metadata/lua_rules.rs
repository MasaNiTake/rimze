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
//! ## ルールの配置
//!
//! Lua ファイルはリポジトリで管理しない。既定ルール(シンプル形式)のみ本ファイル内の
//! 文字列定数([`DEFAULT_RULES`])としてバイナリに埋め込み、初回起動時(設定ディレクトリの
//! `rules/` に `.lua` が存在しない場合)にそこへ書き出す。利用者は書き出されたファイルを
//! 編集・追加・削除できる。追加のルールディレクトリ(例: カレントディレクトリの `rules/`)
//! も指定でき、設定ディレクトリの後に読み込まれる(同名ファイルは設定ディレクトリ側を優先)。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use mlua::{Function, HookTriggers, Lua, LuaOptions, StdLib, Table, Value, VmState};
use tracing::warn;

use super::Tag;

/// 1 テキスト処理あたりの命令数上限(無限ループ対策)。
const INSTRUCTION_BUDGET: i64 = 5_000_000;
/// フックの呼び出し間隔(命令数)。
const HOOK_EVERY: u32 = 10_000;

/// 既定ルール(登録順に評価される)。`(ファイル名, Lua ソース)`。
///
/// テストから参照できるよう `pub(crate)` としている。
pub(crate) const DEFAULT_RULES: &[(&str, &str)] = &[("simple", SIMPLE_RULE_SOURCE)];

/// シンプル形式の既定ルール。
///
/// 「キー: 値」行をフィールドとして、「Tags:」行のカンマ区切りをタグとして扱う。
/// 行頭が `#` で始まる行もタグ(名前空間なし)として扱う。
/// タグは `namespace:name` 形式で名前空間を指定できる。
///
/// ```text
/// Title: 作品タイトル
/// Author: 作者名
/// Category: カテゴリ
///
/// Tags: tag1, namespace:tag2, tag3
/// #tag4
/// ```
const SIMPLE_RULE_SOURCE: &str = r#"-- シンプル形式(「キー: 値」行 + 「Tags:」行)を解析する既定ルール。
function name()
	return "simple"
end

function match(text)
	-- 値を伴う「Tags:」行が存在すること(値は同じ行になければならない)
	return text:match("^Tags:[ \t]*%S") ~= nil or text:match("\nTags:[ \t]*%S") ~= nil
end

local function trim(s)
	local t = s:gsub("^%s+", "")
	t = t:gsub("%s+$", "")
	return t
end

local function add_tag(tags, raw)
	local t = trim(raw)
	t = t:gsub("^#", "")
	t = trim(t)
	if t ~= "" then
		table.insert(tags, t)
	end
end

function parse(text)
	local fields = {}
	local tags = {}
	for line in (text .. "\n"):gmatch("(.-)\r?\n") do
		local key, value = line:match("^([%w][%w%s]-):[ \t]*(.*)$")
		if key then
			key = trim(key)
			if key:lower() == "tags" then
				for tag in value:gmatch("[^,]+") do
					add_tag(tags, tag)
				end
			else
				fields[key] = trim(value)
			end
		elseif line:match("^#%S") then
			add_tag(tags, line)
		end
	end
	return { fields = fields, tags = tags }
end
"#;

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

/// パース結果(Rust 側で正規化済み)。
#[derive(Debug, Clone, Default)]
pub struct ParsedDocument {
    /// 適用されたルール名。
    pub rule: String,
    /// 適用されたルールのソースのハッシュ(保存済みドキュメントの無効化判定用)。
    pub rule_hash: String,
    /// 任意のキー・値。
    pub fields: BTreeMap<String, serde_json::Value>,
    /// 正規化済みタグ(重複なし)。
    pub tags: Vec<Tag>,
}

/// コンパイル済みルール(専用の環境テーブルを保持)。
struct CompiledRule {
    name: String,
    /// ルールソースのハッシュ。
    rule_hash: String,
    env: Table,
}

/// ルールチェーン実行エンジン。
///
/// Lua VM はスレッドをまたげないため、1 バッチ処理ごとに生成し
/// (`spawn_blocking` 内など)、同じスレッドで使い回す。
pub struct LuaRuleEngine {
    /// Lua VM。`Table` は VM を保持しないため、エンジンの生存期間中 VM を
    /// 維持するためにフィールドとして保持する(直接は読み取らない)。
    #[allow(dead_code)]
    lua: Lua,
    /// コンパイル済みルール。
    rules: Vec<CompiledRule>,
    /// 命令数の残り予算(フックで減算する)。
    budget: Arc<AtomicI64>,
}

impl LuaRuleEngine {
    /// ルールセットをコンパイルしたエンジンを生成する。
    pub fn new(rule_set: &LuaRuleSet) -> mlua::Result<Self> {
        let lua = Lua::new_with(StdLib::ALL_SAFE, LuaOptions::default())?;
        let budget = Arc::new(AtomicI64::new(0));
        {
            let hook_budget = Arc::clone(&budget);
            lua.set_hook(
                HookTriggers::new().every_nth_instruction(HOOK_EVERY),
                move |_lua, _debug| {
                    // 残り予算を減算し、尽きていれば実行を中断する。
                    if hook_budget.fetch_sub(i64::from(HOOK_EVERY), Ordering::AcqRel) < 0 {
                        Err(mlua::Error::RuntimeError(
                            "命令数上限を超過しました(無限ループの可能性)".to_string(),
                        ))
                    } else {
                        Ok(VmState::Continue)
                    }
                },
            )?;
        }

        let globals = lua.globals();
        let mut rules = Vec::new();
        for rule in &rule_set.rules {
            match compile_rule(&lua, &globals, rule) {
                Ok(compiled) => rules.push(compiled),
                Err(e) => warn!("ルール『{}』のロードに失敗しました: {e}", rule.name),
            }
        }
        Ok(Self { lua, rules, budget })
    }

    /// 1 テキストをルールチェーンでパースする。
    ///
    /// 最初に `match` が true になり `parse` が成功したルールの結果を返す。
    /// すべてのルールが失敗した場合は `None`。
    pub fn parse(&self, text: &str) -> Option<ParsedDocument> {
        self.budget.store(INSTRUCTION_BUDGET, Ordering::Release);
        for rule in &self.rules {
            let matched = (|| -> Option<bool> {
                let function: Function = rule.env.get("match").ok()?;
                function.call(text).ok()
            })();
            if !matched.unwrap_or(false) {
                continue;
            }
            match call_parse(rule, text) {
                Some(parsed) => return Some(parsed),
                None => warn!(
                    "ルール『{}』の parse に失敗しました。次のルールへフォールバックします。",
                    rule.name
                ),
            }
        }
        None
    }
}

/// ルールを専用の環境テーブルでロードする。
fn compile_rule(lua: &Lua, globals: &Table, rule: &LuaRule) -> mlua::Result<CompiledRule> {
    let env = lua.create_table()?;
    // ルール内で string などの標準ライブラリを読み取れるよう、
    // 未定義キーは本体のグローバルへ委譲する(グローバルへの書き込みは env 側に留まる)。
    let metatable = lua.create_table()?;
    metatable.raw_set("__index", globals.clone())?;
    env.set_metatable(Some(metatable))?;

    lua.load(rule.source.as_str())
        .set_name(rule.name.clone())
        .set_environment(env.clone())
        .exec()?;

    // name() があれば表示名を差し替える。
    let name = env
        .get::<Option<Function>>("name")
        .ok()
        .flatten()
        .and_then(|function| function.call::<String>(()).ok())
        .unwrap_or_else(|| rule.name.clone());

    Ok(CompiledRule {
        name,
        rule_hash: super::hash_rule_source(&rule.source),
        env,
    })
}

/// ルールの `parse` を実行し、戻り値を Rust 側の構造へ正規化する。
fn call_parse(rule: &CompiledRule, text: &str) -> Option<ParsedDocument> {
    let function: Function = rule.env.get("parse").ok()?;
    let value: Value = function.call(text).ok()?;
    let table = match value {
        Value::Table(table) => table,
        _ => return None,
    };

    let mut fields = BTreeMap::new();
    if let Ok(Some(fields_table)) = table.get::<Option<Table>>("fields") {
        for pair in fields_table.pairs::<String, Value>() {
            let (key, value) = pair.ok()?;
            if let Some(json) = lua_value_to_json(value) {
                fields.insert(key, json);
            }
        }
    }
    // トップレベルの title は fields.title が未設定の場合のみ採用する。
    if let Ok(Some(title)) = table.get::<Option<String>>("title") {
        fields
            .entry("title".to_string())
            .or_insert_with(|| serde_json::Value::String(title));
    }

    let mut tags = Vec::new();
    if let Ok(Some(tags_table)) = table.get::<Option<Table>>("tags") {
        for value in tags_table.sequence_values::<Value>() {
            let value = value.ok()?;
            match value {
                Value::String(string) => {
                    // 不正な UTF-8 は置換文字に緩和して扱う
                    if let Some(tag) = Tag::parse(&string.to_string_lossy()) {
                        tags.push(tag);
                    }
                }
                Value::Table(tag_table) => {
                    let name: String = tag_table.get("name").ok()?;
                    let namespace: Option<String> = tag_table
                        .get::<Option<String>>("namespace")
                        .ok()
                        .flatten()
                        .filter(|ns| !ns.trim().is_empty());
                    let raw = match namespace {
                        Some(ns) => format!("{}:{}", ns.trim(), name),
                        None => name,
                    };
                    if let Some(tag) = Tag::parse(&raw) {
                        tags.push(tag);
                    }
                }
                _ => {}
            }
        }
    }

    // 正規化キーの重複を除去する(先頭のみ残す)。
    let mut seen = HashSet::new();
    tags.retain(|tag| seen.insert(tag.key()));

    Some(ParsedDocument {
        rule: rule.name.clone(),
        rule_hash: rule.rule_hash.clone(),
        fields,
        tags,
    })
}

/// Lua の値を JSON 値へ変換する(配列は連続した 1..n の整数キーとみなす)。
fn lua_value_to_json(value: Value) -> Option<serde_json::Value> {
    match value {
        Value::Nil => None,
        Value::Boolean(boolean) => Some(serde_json::Value::Bool(boolean)),
        Value::Integer(integer) => Some(serde_json::Value::from(integer)),
        Value::Number(number) => Some(serde_json::Value::from(number)),
        Value::String(string) => Some(serde_json::Value::String(string.to_string_lossy())),
        Value::Table(table) => {
            let mut array = Vec::new();
            for value in table.sequence_values::<Value>() {
                array.push(lua_value_to_json(value.ok()?)?);
            }
            // 配列部(1..n)以外にキーがあればオブジェクトとして扱う。
            let mut has_other_keys = false;
            for pair in table.pairs::<Value, Value>() {
                let (key, _) = pair.ok()?;
                match key {
                    Value::Integer(index) if index >= 1 && (index as usize) <= array.len() => {}
                    _ => {
                        has_other_keys = true;
                        break;
                    }
                }
            }
            if !has_other_keys {
                if array.is_empty() {
                    return Some(serde_json::Value::Object(serde_json::Map::new()));
                }
                return Some(serde_json::Value::Array(array));
            }
            let mut object = serde_json::Map::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair.ok()?;
                let key = match key {
                    Value::String(string) => string.to_string_lossy(),
                    Value::Integer(integer) => integer.to_string(),
                    Value::Number(number) => number.to_string(),
                    _ => continue,
                };
                if let Some(json) = lua_value_to_json(value) {
                    object.insert(key, json);
                }
            }
            Some(serde_json::Value::Object(object))
        }
        _ => None,
    }
}
