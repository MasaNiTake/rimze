# RIMZE
Rust
Images
/
Manga
Zippy
Egui viewer

## メタデータとタグ分類

ZIP アーカイブ直下またはディレクトリ直下にテキスト形式のメタデータ(`.txt`)がある場合、
Lua ルールで解析してタイトル・タグを抽出し、タグによる絞り込み(AND / OR、SQL ライク記述)
ができます。抽出結果はスキーマレスなドキュメントとして内部ストアに永続化されます。

- 仕様書: [`docs/specs/metadata-tagging.md`](docs/specs/metadata-tagging.md)
- 既定ルール(シンプル形式: `キー: 値` 行 + `Tags:` 行)はバイナリに埋め込まれ、初回起動時に
  設定ディレクトリの `rules/` へ書き出されます。任意の形式は `rules/*.lua` を追加して対応できます
  (ルールのインターフェースは仕様書 §6 を参照)。
- Lua ルールやサンプルデータはリポジトリで管理しません(`.gitignore`)。
