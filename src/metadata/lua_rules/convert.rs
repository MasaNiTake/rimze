//! ルールの `parse` の実行結果を Rust 側の構造へ正規化する変換。

use std::collections::{BTreeMap, HashSet};

use mlua::{Function, Table, Value};

use super::engine::CompiledRule;
use crate::metadata::Tag;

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

/// ルールの `parse` を実行し、戻り値を Rust 側の構造へ正規化する。
pub(super) fn call_parse(rule: &CompiledRule, text: &str) -> Option<ParsedDocument> {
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
