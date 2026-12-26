//! ルールチェーン実行エンジン(サンドボックス・命令数上限・フォールバック)。

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use mlua::{Function, HookTriggers, Lua, LuaOptions, StdLib, Table, VmState};
use tracing::warn;

use super::convert::{call_parse, ParsedDocument};
use super::{LuaRule, LuaRuleSet};
use crate::metadata::hash_rule_source;

/// 1 テキスト処理あたりの命令数上限(無限ループ対策)。
const INSTRUCTION_BUDGET: i64 = 5_000_000;
/// フックの呼び出し間隔(命令数)。
const HOOK_EVERY: u32 = 10_000;

/// コンパイル済みルール(専用の環境テーブルを保持)。
pub(super) struct CompiledRule {
    pub(super) name: String,
    /// ルールソースのハッシュ。
    pub(super) rule_hash: String,
    pub(super) env: Table,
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
        rule_hash: hash_rule_source(&rule.source),
        env,
    })
}
