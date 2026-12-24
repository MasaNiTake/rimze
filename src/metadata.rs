//! メタデータ解析とタグ分類。
//!
//! ZIP / ディレクトリ直下のテキスト形式メタデータを Lua ルールで解析し、
//! スキーマレスなドキュメントとして内部ストアへ保存する。
//!
//! - `lua_rules` — Lua ルールチェーン(サンドボックス実行・フォールバック)
//! - `store` — redb ドキュメントストア(タグ転置インデックス付き)
//! - `query` — タグクエリ(GUI AND/OR ＋ SQL ライク記述)
//! - `extractor` — コンテナからの `.txt` 検出と抽出
//!
//! 仕様書: `docs/specs/metadata-tagging.md`

pub mod extractor;
pub mod lua_rules;
pub mod query;
pub mod store;

#[cfg(test)]
mod tests;

/// ローカル `rules/specific_tests.rs`(git 管理外)が存在する場合のみ組み込まれる
/// 固有ルール向けテスト(有効化は `build.rs` が判定する)。
#[cfg(all(test, has_rules_specific_tests))]
#[path = "../rules/specific_tests.rs"]
mod specific_tests;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// 正規化済みタグ。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Tag {
    /// 名前空間(例: `topic`)。なければ `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// タグ名(例: `english`)。
    pub name: String,
}

impl Tag {
    /// 生のタグ文字列からタグを生成する。
    ///
    /// - 先頭の `#` を除去する
    /// - `namespace:name` 形式は名前空間と名前に分解する
    /// - 空文字や名前が空の場合は `None` を返す
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().trim_start_matches('#').trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.split_once(':') {
            Some((ns, name)) => {
                let ns = ns.trim();
                let name = name.trim();
                if name.is_empty() {
                    return None;
                }
                Some(Self {
                    namespace: if ns.is_empty() {
                        None
                    } else {
                        Some(ns.to_string())
                    },
                    name: name.to_string(),
                })
            }
            None => Some(Self {
                namespace: None,
                name: trimmed.to_string(),
            }),
        }
    }

    /// 照合用の正規化キー(小文字化した `namespace:name`)。
    pub fn key(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("{}:{}", ns.to_lowercase(), self.name.to_lowercase()),
            None => self.name.to_lowercase(),
        }
    }

    /// 表示用文字列(`namespace:name` または `name`)。
    pub fn display(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("{}:{}", ns, self.name),
            None => self.name.clone(),
        }
    }
}

/// 1 コンテナ分のメタデータドキュメント(スキーマレス辞書)。
///
/// 形式ごとに項目が異なるため、`fields` は固定スキーマを持たない
/// 任意のキー・値の辞書として保持する。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataDocument {
    /// コンテナのパス文字列(ZIP ファイルまたはディレクトリ)。
    pub container: String,
    /// 検出したテキストファイルの名前。
    pub source: String,
    /// 適用されたルール名。
    pub rule: String,
    /// 適用時のルールソースのハッシュ([`hash_rule_source`])。ルール変更後の無効化判定に使う。
    #[serde(default)]
    pub rule_hash: String,
    /// 任意のキー・値(形式ごとに異なる項目をそのまま保持)。
    pub fields: BTreeMap<String, serde_json::Value>,
    /// 正規化済みタグ(重複なし)。
    pub tags: Vec<Tag>,
}

impl MetadataDocument {
    /// タイトルを返す。
    ///
    /// 形式によってキーが `title` / `Title` のいずれで記録されるため、両方を確認する。
    pub fn title(&self) -> Option<&str> {
        self.fields
            .get("title")
            .or_else(|| self.fields.get("Title"))
            .and_then(|v| v.as_str())
    }

    /// タグの重複(正規化キー基準)を除去する。
    pub fn dedup_tags(&mut self) {
        let mut seen = HashSet::new();
        self.tags.retain(|tag| seen.insert(tag.key()));
    }
}

/// パスが ZIP アーカイブかどうかを拡張子で判定する。
pub fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

/// ルールソースのハッシュ(SHA-256 の 16 進表現)を返す。
pub fn hash_rule_source(source: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(source.as_bytes()))
}

/// パスがメタデータの検出対象コンテナ(ZIP またはディレクトリ)かどうかを判定する。
pub fn is_metadata_container(path: &Path) -> bool {
    path.is_dir() || is_zip_path(path)
}

/// コンテナの fingerprint(サイズと最終更新時刻)を返す。
///
/// スキャン済み記録と照合し、コンテナが変わっていない限り再解析を省略するために使う。
/// ディレクトリの場合は直下の増減で最終更新時刻が変わる。取得できない場合は `None`。
pub fn container_fingerprint(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{}:{modified}", metadata.len()))
}

/// バイト列を UTF-8 文字列へ正規化する。
///
/// 優先順位: BOM → UTF-8 → UTF-16LE ヒューリスティック → Shift_JIS
pub fn decode_text(bytes: &[u8]) -> String {
    // 1. BOM があればそのエンコーディングでデコードする
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (cow, _, _) = encoding.decode(&bytes[bom_len..]);
        return cow.into_owned();
    }
    // 2. UTF-16LE ヒューリスティック(ASCII + NUL パターンが多数)
    //    BOM なし UTF-16LE は UTF-8 としても妥当になるため、UTF-8 判定より先に確認する
    if looks_like_utf16le(bytes) {
        let (cow, _, _) = encoding_rs::UTF_16LE.decode(bytes);
        return cow.into_owned();
    }
    // 3. UTF-8 として妥当ならそのまま採用する
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    // 4. 上記以外は Shift_JIS としてデコードする
    let (cow, _, _) = encoding_rs::SHIFT_JIS.decode(bytes);
    cow.into_owned()
}

/// バイト列が UTF-16LE らしいかどうかをヒューリスティックに判定する。
fn looks_like_utf16le(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || !bytes.len().is_multiple_of(2) {
        return false;
    }
    let samples: Vec<&[u8]> = bytes.chunks(2).take(64).collect();
    let ascii_like = samples
        .iter()
        .filter(|c| c[1] == 0 && (0x20..0x7f).contains(&c[0]))
        .count();
    let non_zero = samples.iter().filter(|c| c[0] != 0).count();
    non_zero > 0 && ascii_like * 4 > samples.len() * 3
}

#[cfg(test)]
mod inline_tests {
    use super::*;

    /// タグ文字列の正規化(`#` 除去・名前空間分解・キーの小文字化)を確認する。
    #[test]
    fn test_tag_parse_and_key() {
        let tag = Tag::parse("#Draft").expect("非空タグはパースできる");
        assert_eq!(tag.namespace, None);
        assert_eq!(tag.name, "Draft");
        assert_eq!(tag.key(), "draft");
        assert_eq!(tag.display(), "Draft");

        let tag = Tag::parse("Language:English").expect("名前空間付きタグはパースできる");
        assert_eq!(tag.namespace.as_deref(), Some("Language"));
        assert_eq!(tag.name, "English");
        assert_eq!(tag.key(), "language:english");

        assert!(Tag::parse("   ").is_none(), "空文字は None");
        assert!(Tag::parse("#   ").is_none(), "# のみは None");
        assert!(Tag::parse("ns:").is_none(), "名前が空なら None");
    }

    /// ドキュメントのタグ重複除去を確認する。
    #[test]
    fn test_dedup_tags() {
        let mut doc = MetadataDocument {
            container: "/c".into(),
            source: "a.txt".into(),
            rule: "rule".into(),
            rule_hash: String::new(),
            fields: BTreeMap::new(),
            tags: vec![
                Tag::parse("Rust").unwrap(),
                Tag::parse("rust").unwrap(),
                Tag::parse("topic:db").unwrap(),
            ],
        };
        doc.dedup_tags();
        assert_eq!(
            doc.tags.len(),
            2,
            "正規化キーが同じタグは 1 つにまとめられる"
        );
    }

    /// 文字コード正規化(BOM 付き UTF-8 / UTF-8 / UTF-16LE / Shift_JIS)を確認する。
    #[test]
    fn test_decode_text() {
        let utf8_bom = [0xEF, 0xBB, 0xBF, b'a', b'b'];
        assert_eq!(decode_text(&utf8_bom), "ab");

        assert_eq!(decode_text("日本語".as_bytes()), "日本語");

        let utf16le: Vec<u8> = "hello"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode_text(&utf16le), "hello");

        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("日本語");
        assert_eq!(decode_text(&sjis), "日本語");
    }
}
