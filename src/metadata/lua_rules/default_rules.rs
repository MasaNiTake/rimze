//! 既定ルールのソース(バイナリ埋め込み)。
//!
//! Lua ファイルはリポジトリで管理しないため、既定ルール(シンプル形式)のみここに
//! 文字列定数として保持し、初回起動時に設定ディレクトリの `rules/` へ書き出す。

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
