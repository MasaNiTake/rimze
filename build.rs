//! ビルドスクリプト。
//!
//! ローカルの `rules/specific_tests.rs`(git 管理外)が存在する場合のみ
//! `has_rules_specific_tests` を有効化し、固有ルール向けのテストを組み込む。
//! ファイルが無い環境(新規クローン等)ではテストは単純に存在しないものとして扱われる。

use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=rules/specific_tests.rs");
    // cfg 名を常に登録しておく(ファイルが無い環境で unexpected_cfgs 警告が出ないようにする)
    println!("cargo::rustc-check-cfg=cfg(has_rules_specific_tests)");
    if Path::new("rules/specific_tests.rs").exists() {
        println!("cargo::rustc-cfg=has_rules_specific_tests");
    }
}
