//! メタデータモジュールのテスト(ルールエンジン・ストア・クエリ・抽出器)。
//!
//! 既定ルール(シンプル形式)と、エンジン自体の汎用動作(フォールバック・無限ループ対策)
//! を検証する。固有形式向けのルールとテストはローカルの `rules/`(git 管理外)に置く。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::extractor::MetadataExtractor;
use super::lua_rules::{LuaRule, LuaRuleEngine, LuaRuleSet};
use super::query::{parse_sql_like, QueryExpr, QueryMode};
use super::store::{MetadataStore, ScannedRecord, StoreIndex};
use super::{MetadataDocument, Tag};

/// シンプル形式(既定ルール)の fixture。
const SIMPLE_FIXTURE: &str = "Title: テスト作品\n\
Author: テスト作者\n\
Category: サンプル\n\
Source: unit test\n\
\n\
Tags: alpha, Sample:Beta, #gamma\n\
#delta\n";

/// テスト用の一時ディレクトリを作成するヘルパ(tempfile クレートを避け、一意な名前で作成)。
fn create_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rimze_metadata_test_{}_{}",
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// fixture からドキュメントを生成するヘルパ(`rule_hash` はルール名のハッシュ)。
fn doc(container: &str, rule: &str, tags: &[&str]) -> MetadataDocument {
    MetadataDocument {
        container: container.to_string(),
        source: "info.txt".to_string(),
        rule: rule.to_string(),
        rule_hash: super::hash_rule_source(rule),
        fields: [("title".to_string(), serde_json::json!("t"))]
            .into_iter()
            .collect(),
        tags: tags.iter().filter_map(|t| Tag::parse(t)).collect(),
    }
}

/// 既定ルール(シンプル形式)が「キー: 値」行と「Tags:」行を解析することを確認する。
#[test]
fn test_default_rule_parses_simple_format() {
    let engine = LuaRuleEngine::new(&LuaRuleSet::defaults()).expect("エンジン生成");
    let parsed = engine
        .parse(SIMPLE_FIXTURE)
        .expect("シンプル形式は解析できる");
    assert_eq!(parsed.rule, "simple");
    assert_eq!(
        parsed.fields.get("Title").and_then(|v| v.as_str()),
        Some("テスト作品")
    );
    assert_eq!(
        parsed.fields.get("Author").and_then(|v| v.as_str()),
        Some("テスト作者")
    );
    assert!(
        !parsed.fields.contains_key("Tags"),
        "Tags 行は fields に入らない"
    );
    let keys: Vec<String> = parsed.tags.iter().map(|t| t.key()).collect();
    assert_eq!(keys, vec!["alpha", "sample:beta", "gamma", "delta"]);
}

/// CRLF 改行でも解析できること、「Tags:」行がなければ既定ルールは一致しないことを確認する。
#[test]
fn test_default_rule_crlf_and_no_tags_line() {
    let engine = LuaRuleEngine::new(&LuaRuleSet::defaults()).expect("エンジン生成");
    let crlf = SIMPLE_FIXTURE.replace('\n', "\r\n");
    let parsed = engine.parse(&crlf).expect("CRLF も解析できる");
    assert_eq!(parsed.tags.len(), 4);

    let no_tags = "Title: タイトルのみ\nAuthor: 作者\n";
    assert!(engine.parse(no_tags).is_none(), "Tags 行がなければ None");

    // 「Tags:」の直後に改行があり、次行に「> ...」が続く構造は同じ行に値がないため一致しない
    // (改行を読み飛ばして次行を値と誤認しない)
    let tags_next_line = "Title: タイトル\r\nTags:\r\n> ns: tag1, tag2\r\n";
    assert!(
        engine.parse(tags_next_line).is_none(),
        "Tags: の値が次行にある場合は None"
    );
}

/// 既定ルールと同名のルールは固有ルールより後に評価されることを確認する。
#[test]
fn test_default_named_rule_is_evaluated_last() {
    let dir = create_test_dir("order");
    let rules_dir = dir.join("rules");
    std::fs::create_dir_all(&rules_dir).unwrap();
    // 既定ルール名と同じファイル(何にでも一致する汎用ルール)
    std::fs::write(
        rules_dir.join("simple.lua"),
        r#"
function match(text) return true end
function parse(text) return { fields = { src = "simple" }, tags = { "simple" } } end
"#,
    )
    .unwrap();
    // 固有ルール(特定の文字列にのみ一致)
    std::fs::write(
        rules_dir.join("specific.lua"),
        r#"
function match(text) return text:find("<specific>", 1, true) ~= nil end
function parse(text) return { fields = { src = "specific" }, tags = { "specific" } } end
"#,
    )
    .unwrap();

    let set = LuaRuleSet::load_from_dirs(std::slice::from_ref(&rules_dir));
    let names: Vec<&str> = set.rules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["specific", "simple"], "既定ルール名は最後へ");

    let engine = LuaRuleEngine::new(&set).expect("エンジン生成");
    assert_eq!(engine.parse("<specific>").unwrap().rule, "specific");
    assert_eq!(engine.parse("other").unwrap().rule, "simple");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 未知形式は `None`、`parse` 失敗時は次のルールへフォールバックすることを確認する。
#[test]
fn test_rule_chain_fallback() {
    let mut set = LuaRuleSet::default();
    // 1 番目のルール: match は通るが parse が失敗する
    set.rules.push(LuaRule {
        name: "broken".to_string(),
        source: r#"
function match(text) return true end
function parse(text) error("intentional") end
"#
        .to_string(),
    });
    // 2 番目のルール: 正常に解析する
    set.rules.push(LuaRule {
        name: "fallback".to_string(),
        source: r#"
function match(text) return text:find("hello", 1, true) ~= nil end
function parse(text) return { fields = { note = "ok" }, tags = { "x:y" } } end
"#
        .to_string(),
    });
    let engine = LuaRuleEngine::new(&set).expect("エンジン生成");

    let parsed = engine
        .parse("hello world")
        .expect("フォールバックで解析できる");
    assert_eq!(parsed.rule, "fallback");
    assert_eq!(parsed.tags[0].key(), "x:y");

    assert!(engine.parse("unrelated").is_none(), "全ルール不一致は None");
}

/// `parse` の戻り値に含まれる各種の値型(真偽値・数値・配列・入れ子)が JSON へ変換されることを確認する。
#[test]
fn test_parse_converts_value_types() {
    let mut set = LuaRuleSet::default();
    set.rules.push(LuaRule {
        name: "types".to_string(),
        // 生文字列内に `"#` を含むため `r##` を使う
        source: r##"
function match(text) return true end
function parse(text)
 return {
  fields = {
   flag = true,
   count = 3,
   score = 1.5,
   list = { "a", "b" },
   nested = { inner = "v" },
  },
  tags = { "ns:name", { namespace = "ns2", name = "name2" }, "#plain" },
 }
end
"##
        .to_string(),
    });
    let engine = LuaRuleEngine::new(&set).expect("エンジン生成");
    let parsed = engine.parse("x").expect("解析できる");
    assert_eq!(parsed.fields.get("flag"), Some(&serde_json::json!(true)));
    assert_eq!(parsed.fields.get("count"), Some(&serde_json::json!(3)));
    assert_eq!(parsed.fields.get("score"), Some(&serde_json::json!(1.5)));
    assert_eq!(
        parsed.fields.get("list"),
        Some(&serde_json::json!(["a", "b"]))
    );
    assert_eq!(
        parsed.fields.get("nested"),
        Some(&serde_json::json!({ "inner": "v" }))
    );
    let keys: Vec<String> = parsed.tags.iter().map(|t| t.key()).collect();
    assert_eq!(keys, vec!["ns:name", "ns2:name2", "plain"]);
}

/// 無限ループするルールが命令数上限で中断され、次のルールへ進むことを確認する。
#[test]
fn test_infinite_loop_is_interrupted() {
    let mut set = LuaRuleSet::default();
    set.rules.push(LuaRule {
        name: "loop".to_string(),
        source: r#"
function match(text) return true end
function parse(text) while true do end end
"#
        .to_string(),
    });
    set.rules.push(LuaRule {
        name: "after".to_string(),
        source: r#"
function match(text) return true end
function parse(text) return { fields = {}, tags = { "safe" } } end
"#
        .to_string(),
    });
    let engine = LuaRuleEngine::new(&set).expect("エンジン生成");
    let started = std::time::Instant::now();
    let parsed = engine
        .parse("x")
        .expect("無限ループ後もフォールバックで解析できる");
    assert_eq!(parsed.rule, "after");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "命令数上限により早期に中断される"
    );
}

/// `load` は初回(ルールファイルなし)に既定ルールを書き出し、2 回目以降はディレクトリ内の
/// ファイルを読み込むことを確認する。
#[test]
fn test_rule_set_load_seeds_defaults() {
    let dir = create_test_dir("seed");
    let rules_dir = dir.join("rules");

    // 1 回目: ディレクトリが無いため既定ルールを書き出す
    let first = LuaRuleSet::load_from_dirs(std::slice::from_ref(&rules_dir));
    assert_eq!(first.rules.len(), 1, "既定ルールは 1 つ");
    assert!(
        rules_dir.join("simple.lua").exists(),
        "既定ルールが書き出される"
    );

    // 利用者がルールを削除し、独自ルールを追加した状態にする
    std::fs::remove_file(rules_dir.join("simple.lua")).unwrap();
    std::fs::write(
        rules_dir.join("custom.lua"),
        r#"
function name() return "custom" end
function match(text) return true end
function parse(text) return { fields = { src = "custom" }, tags = { "custom:tag" } } end
"#,
    )
    .unwrap();

    // 2 回目: ディレクトリ内のファイルのみを読み込み、再シードしない
    let second = LuaRuleSet::load_from_dirs(std::slice::from_ref(&rules_dir));
    assert_eq!(second.rules.len(), 1);
    let engine = LuaRuleEngine::new(&second).expect("エンジン生成");
    let parsed = engine.parse("anything").expect("独自ルールで解析できる");
    assert_eq!(parsed.rule, "custom", "name() の戻り値が優先される");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `load_from_dirs` は設定ディレクトリを優先し、追加ディレクトリの同名ファイルは
/// 重複読み込みしないことを確認する。
#[test]
fn test_rule_set_load_from_dirs_prefers_primary() {
    let dir = create_test_dir("dirs");
    let primary = dir.join("config_rules");
    let extra = dir.join("extra_rules");
    std::fs::create_dir_all(&primary).unwrap();
    std::fs::create_dir_all(&extra).unwrap();

    let rule = |tag: &str| {
        format!(
            "function name() return \"{tag}\" end\nfunction match(text) return true end\nfunction parse(text) return {{ fields = {{}}, tags = {{}} }} end\n"
        )
    };
    // 両方に same.lua(内容は異なる)、extra にだけ more.lua
    std::fs::write(primary.join("same.lua"), rule("primary")).unwrap();
    std::fs::write(extra.join("same.lua"), rule("extra")).unwrap();
    std::fs::write(extra.join("more.lua"), rule("extra-more")).unwrap();

    let set = LuaRuleSet::load_from_dirs(&[primary.clone(), extra.clone()]);
    let engine = LuaRuleEngine::new(&set).expect("エンジン生成");
    let parsed = engine.parse("x").expect("解析できる");
    assert_eq!(
        parsed.rule, "primary",
        "設定ディレクトリ側の同名ファイルが優先される"
    );
    assert_eq!(set.rules.len(), 2, "同名ファイルは 1 回だけ読み込まれる");

    let _ = std::fs::remove_dir_all(&dir);
}

/// ストアの upsert → load_all と、タグ転置インデックスの張り替えを確認する。
#[test]
fn test_store_upsert_and_load() {
    let dir = create_test_dir("store");
    let store_path = dir.join("metadata.redb");
    let store = MetadataStore::open(&store_path).expect("ストアを開ける");

    store
        .upsert(&doc("/c/a", "r", &["topic:db", "alpha"]))
        .expect("upsert");
    store.upsert(&doc("/c/b", "r", &["alpha"])).expect("upsert");

    let index = store.load_all().expect("load_all");
    assert_eq!(index.len(), 2);
    assert_eq!(index.lookup("alpha").len(), 2);
    assert_eq!(index.lookup("topic:db").len(), 1);
    assert_eq!(index.lookup("missing").len(), 0);

    // 同一コンテナを再登録すると旧タグは転置インデックスから除去される
    store
        .upsert(&doc("/c/a", "r", &["beta"]))
        .expect("re-upsert");
    let index = store.load_all().expect("reload");
    assert_eq!(index.lookup("topic:db").len(), 0, "旧タグは除去される");
    assert_eq!(index.lookup("alpha").len(), 1);
    assert_eq!(index.lookup("beta").len(), 1);

    // スキャン記録: メタデータが無いコンテナもスキャン済みとして永続化され、
    // fingerprint とルールセットの digest が一致する限り 2 回目以降は再解析対象にならない
    let record = |fingerprint: &str| ScannedRecord {
        fingerprint: fingerprint.to_string(),
        rules_digest: "digest-a".to_string(),
    };
    assert!(!index.is_scanned(Path::new("/c/none"), "fp-1", "digest-a"));
    store
        .mark_scanned("/c/none", &record("fp-1"))
        .expect("mark_scanned");
    let mut index = store.load_all().expect("reload scanned");
    assert!(index.is_scanned(Path::new("/c/none"), "fp-1", "digest-a"));
    assert!(
        !index.is_scanned(Path::new("/c/none"), "fp-2", "digest-a"),
        "fingerprint が変われば再解析対象になる"
    );
    assert!(
        !index.is_scanned(Path::new("/c/none"), "fp-1", "digest-b"),
        "ルールセットが変われば再解析対象になる"
    );
    // メモリ上への記録も同様に扱える
    index.mark_scanned(Path::new("/c/other"), record("fp-x"));
    assert!(index.is_scanned(Path::new("/c/other"), "fp-x", "digest-a"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// ルールの追加・変更・削除を反映し、古くなったドキュメントとスキャン記録を無効化することを確認する。
#[test]
fn test_invalidate_stale_on_rule_change() {
    let rule_source =
        "function match(t) return true end function parse(t) return { fields = {}, tags = {} } end";
    let mut rules = LuaRuleSet::default();
    rules.rules.push(LuaRule {
        name: "alpha".to_string(),
        source: rule_source.to_string(),
    });
    rules.rules.push(LuaRule {
        name: "beta".to_string(),
        source: rule_source.to_string(),
    });

    let mut index = StoreIndex::default();
    let alpha_hash = super::hash_rule_source(rule_source);
    let mut doc_a = doc("/c/a", "alpha", &["x"]);
    doc_a.rule_hash = alpha_hash.clone();
    index.upsert(Arc::new(doc_a));
    let mut doc_b = doc("/c/b", "beta", &["y"]);
    doc_b.rule_hash = alpha_hash.clone();
    index.upsert(Arc::new(doc_b));
    index.mark_scanned(
        Path::new("/c/none"),
        ScannedRecord {
            fingerprint: "fp".to_string(),
            rules_digest: rules.digest(),
        },
    );

    // ルールが変わっていなければ何も無効化しない
    let changes = index.invalidate_stale(&rules);
    assert!(changes.removed_documents.is_empty());
    assert!(!changes.scanned_cleared);
    assert_eq!(index.len(), 2);

    // alpha のソースを変更し、beta のルールを削除 → 両方のドキュメントを無効化し、
    // digest も変わるのでスキャン記録も無効化する
    rules.rules[0].source.push(' ');
    rules.rules.remove(1);
    let changes = index.invalidate_stale(&rules);
    assert_eq!(changes.removed_documents.len(), 2);
    assert!(changes.scanned_cleared);
    assert_eq!(index.len(), 0);
    assert!(index.lookup("x").is_empty(), "転置インデックスも除去される");
    assert!(!index.is_scanned(Path::new("/c/none"), "fp", &rules.digest()));
}

/// コンテナの fingerprint がサイズと最終更新時刻から得られることを確認する。
#[test]
fn test_container_fingerprint() {
    let dir = create_test_dir("fingerprint");
    let file = dir.join("a.zip");
    std::fs::write(&file, b"abc").unwrap();
    let fp1 = super::container_fingerprint(&file).expect("fingerprint を取得できる");
    std::fs::write(&file, b"abcd").unwrap();
    let fp2 = super::container_fingerprint(&file).expect("fingerprint を取得できる");
    assert_ne!(fp1, fp2, "サイズが変われば fingerprint も変わる");
    assert!(super::container_fingerprint(&dir.join("missing")).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

/// メモリインデックスのタグ頻度集計(頻度降順・表示名)を確認する。
#[test]
fn test_store_index_tag_summary() {
    let mut index = StoreIndex::default();
    index.upsert(Arc::new(doc("/a", "r", &["Alpha", "beta"])));
    index.upsert(Arc::new(doc("/b", "r", &["alpha"])));

    let containers = [PathBuf::from("/a"), PathBuf::from("/b")];
    let summary = index.tag_summary(containers.iter().map(|p| p.as_path()));
    assert_eq!(summary.len(), 2);
    assert_eq!(summary[0].key, "alpha");
    assert_eq!(summary[0].count, 2, "頻度順");
    assert_eq!(summary[0].display, "Alpha", "最初に登録した原表記");
    assert_eq!(summary[1].key, "beta");
    assert_eq!(summary[1].count, 1);
}

/// GUI 選択からの式生成(AND / OR)と SQL ライク文字列への変換を確認する。
#[test]
fn test_query_from_selection_and_to_sql() {
    let tags = vec!["a".to_string(), "ns:b".to_string()];
    let and = QueryExpr::from_selection(QueryMode::And, &tags).expect("式生成");
    assert_eq!(and.to_sql_like(), "tag = 'a' AND tag = 'ns:b'");
    let or = QueryExpr::from_selection(QueryMode::Or, &tags).expect("式生成");
    assert_eq!(or.to_sql_like(), "tag = 'a' OR tag = 'ns:b'");
    assert!(QueryExpr::from_selection(QueryMode::And, &[]).is_none());
}

/// SQL ライク記述のパース(優先順位・括弧・エスケープ・エラー)を確認する。
#[test]
fn test_parse_sql_like() {
    let expr = parse_sql_like("tag = 'a' AND tag = 'b' OR tag = 'c'").expect("パース");
    // AND は OR より優先される: (a AND b) OR c
    assert_eq!(
        expr,
        QueryExpr::Or(
            Box::new(QueryExpr::And(
                Box::new(QueryExpr::Tag("a".into())),
                Box::new(QueryExpr::Tag("b".into()))
            )),
            Box::new(QueryExpr::Tag("c".into()))
        )
    );

    let grouped = parse_sql_like("tag = 'a' AND (tag = 'b' OR tag = 'c')").expect("パース");
    assert!(matches!(grouped, QueryExpr::And(_, _)));

    // タグキーは正規化(名前空間分解・小文字化)される
    let normalized = parse_sql_like(r#"tag = "NS:Name""#).expect("パース");
    assert_eq!(normalized, QueryExpr::Tag("ns:name".into()));

    // 引用符のエスケープ('' → ')
    let escaped = parse_sql_like("tag = 'it''s'").expect("パース");
    assert_eq!(escaped, QueryExpr::Tag("it's".into()));

    assert!(parse_sql_like("").is_err(), "空入力はエラー");
    assert!(parse_sql_like("tag = ").is_err(), "文字列なしはエラー");
    assert!(
        parse_sql_like("tag = 'a' AND").is_err(),
        "不完全な式はエラー"
    );
    assert!(parse_sql_like("foo = 'a'").is_err(), "不明な識別子はエラー");
    assert!(
        parse_sql_like("tag = 'a").is_err(),
        "閉じられていない文字列はエラー"
    );
    assert!(
        parse_sql_like("(tag = 'a'").is_err(),
        "閉じ括弧なしはエラー"
    );
}

/// クエリ式の評価(AND = 積、OR = 和)を確認する。
#[test]
fn test_query_eval() {
    let mut index = StoreIndex::default();
    index.upsert(Arc::new(doc("/a", "r", &["x", "y"])));
    index.upsert(Arc::new(doc("/b", "r", &["y"])));
    index.upsert(Arc::new(doc("/c", "r", &["z"])));
    let lookup = |key: &str| index.lookup(key);

    let and = parse_sql_like("tag = 'x' AND tag = 'y'").unwrap();
    assert_eq!(and.eval(&lookup).len(), 1, "積は /a のみ");

    let or = parse_sql_like("tag = 'x' OR tag = 'z'").unwrap();
    assert_eq!(or.eval(&lookup).len(), 2, "和は /a と /c");

    let collected = {
        let mut tags = Vec::new();
        or.collect_tags(&mut tags);
        tags
    };
    assert_eq!(collected, vec!["x".to_string(), "z".to_string()]);
}

/// ディレクトリ直下の `.txt` から抽出器がドキュメントを生成し、サブディレクトリは
/// 探索しないことを確認する。
#[test]
fn test_extractor_from_directory() {
    let dir = create_test_dir("extract");

    // サブディレクトリにだけ .txt がある場合: 直下を探索しないので抽出されない
    let nested_only = dir.join("nested_only");
    std::fs::create_dir_all(nested_only.join("sub")).unwrap();
    std::fs::write(nested_only.join("sub").join("nested.txt"), SIMPLE_FIXTURE).unwrap();

    // 直下に .txt がある場合: 抽出される
    let with_meta = dir.join("with_meta");
    std::fs::create_dir(&with_meta).unwrap();
    std::fs::write(with_meta.join("info.txt"), SIMPLE_FIXTURE).unwrap();

    let extractor = MetadataExtractor::new(Arc::new(LuaRuleSet::defaults()));
    let targets = vec![nested_only.clone(), with_meta.clone()];
    let docs = extractor.extract_batch(&targets);
    assert_eq!(docs.len(), 1, "直下に .txt のあるディレクトリのみ");
    assert_eq!(docs[0].container, with_meta.to_string_lossy());
    assert_eq!(docs[0].rule, "simple");
    assert_eq!(docs[0].source, "info.txt");
    assert_eq!(docs[0].title(), Some("テスト作品"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// ZIP 直下の `.txt` から抽出器がドキュメントを生成し、サブディレクトリ内は
/// 対象外であることを確認する。
#[test]
fn test_extractor_from_zip() {
    let dir = create_test_dir("zip");
    let zip_path = dir.join("archive.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("info.txt", options).unwrap();
        std::io::Write::write_all(&mut writer, SIMPLE_FIXTURE.as_bytes()).unwrap();
        writer.start_file("nested/other.txt", options).unwrap();
        std::io::Write::write_all(&mut writer, SIMPLE_FIXTURE.as_bytes()).unwrap();
        writer.finish().unwrap();
    }

    let extractor = MetadataExtractor::new(Arc::new(LuaRuleSet::defaults()));
    let docs = extractor.extract_batch(std::slice::from_ref(&zip_path));
    assert_eq!(docs.len(), 1, "ZIP 直下の .txt から抽出できる");
    let doc = &docs[0];
    assert_eq!(doc.rule, "simple");
    assert_eq!(doc.title(), Some("テスト作品"));
    assert_eq!(Path::new(&doc.source), Path::new("info.txt"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// 直下に `.txt` がなく単一のトップフォルダ配下にだけある ZIP でも、最も浅い階層の
/// `.txt` から抽出できることを確認する(`__MACOSX/` 配下は対象外)。
#[test]
fn test_extractor_from_zip_nested_folder() {
    let dir = create_test_dir("zip_nested");
    let zip_path = dir.join("archive.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("Folder/info.txt", options).unwrap();
        std::io::Write::write_all(&mut writer, SIMPLE_FIXTURE.as_bytes()).unwrap();
        writer.start_file("Folder/001.jpg", options).unwrap();
        std::io::Write::write_all(&mut writer, b"jpg").unwrap();
        writer.start_file("__MACOSX/._info.txt", options).unwrap();
        std::io::Write::write_all(&mut writer, SIMPLE_FIXTURE.as_bytes()).unwrap();
        writer.finish().unwrap();
    }

    let extractor = MetadataExtractor::new(Arc::new(LuaRuleSet::defaults()));
    let docs = extractor.extract_batch(std::slice::from_ref(&zip_path));
    assert_eq!(docs.len(), 1, "トップフォルダ配下の .txt から抽出できる");
    assert_eq!(docs[0].source, "Folder/info.txt");
    assert_eq!(docs[0].title(), Some("テスト作品"));

    let _ = std::fs::remove_dir_all(&dir);
}
