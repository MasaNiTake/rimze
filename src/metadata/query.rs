//! タグクエリ(GUI AND/OR ＋ SQL ライク記述)。
//!
//! - [`QueryExpr`] はタグ条件の木構造(AND / OR / タグ一致)。
//! - GUI は選択タグ群と [`QueryMode`] から式を生成する。
//! - テキスト入力は [`parse_sql_like`] でパースする。

use std::collections::HashSet;
use std::path::PathBuf;

use super::Tag;

/// クエリ式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryExpr {
    /// タグキー(正規化済み)一致。
    Tag(String),
    /// 両方を満たす(積)。
    And(Box<QueryExpr>, Box<QueryExpr>),
    /// いずれかを満たす(和)。
    Or(Box<QueryExpr>, Box<QueryExpr>),
}

/// GUI の選択モード。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryMode {
    /// 選択タグすべてを含む(AND)。
    And,
    /// 選択タグのいずれかを含む(OR)。
    Or,
}

impl QueryExpr {
    /// 選択タグ群とモードから式を構築する(タグなしなら `None`)。
    pub fn from_selection(mode: QueryMode, tags: &[String]) -> Option<Self> {
        let mut iter = tags
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| QueryExpr::Tag(t.clone()));
        let mut expr = iter.next()?;
        for next in iter {
            expr = match mode {
                QueryMode::And => QueryExpr::And(Box::new(expr), Box::new(next)),
                QueryMode::Or => QueryExpr::Or(Box::new(expr), Box::new(next)),
            };
        }
        Some(expr)
    }

    /// SQL ライクな文字列表現へ変換する(GUI ⇔ テキスト同期用)。
    pub fn to_sql_like(&self) -> String {
        match self {
            QueryExpr::Tag(tag) => format!("tag = '{}'", tag.replace('\'', "''")),
            QueryExpr::And(left, right) => {
                format!(
                    "{} AND {}",
                    left.to_sql_like_operand(),
                    right.to_sql_like_operand()
                )
            }
            QueryExpr::Or(left, right) => {
                format!(
                    "{} OR {}",
                    left.to_sql_like_operand(),
                    right.to_sql_like_operand()
                )
            }
        }
    }

    /// オペランドとしての文字列表現(複合式は括弧で囲む)。
    fn to_sql_like_operand(&self) -> String {
        match self {
            QueryExpr::Tag(_) => self.to_sql_like(),
            _ => format!("({})", self.to_sql_like()),
        }
    }

    /// 式に含まれる全タグキーを重複なく収集する。
    pub fn collect_tags(&self, out: &mut Vec<String>) {
        match self {
            QueryExpr::Tag(tag) => {
                if !out.contains(tag) {
                    out.push(tag.clone());
                }
            }
            QueryExpr::And(left, right) | QueryExpr::Or(left, right) => {
                left.collect_tags(out);
                right.collect_tags(out);
            }
        }
    }

    /// パス集合へ評価する。`lookup` はタグキー → コンテナパス集合を返す。
    pub fn eval(&self, lookup: &impl Fn(&str) -> HashSet<PathBuf>) -> HashSet<PathBuf> {
        match self {
            QueryExpr::Tag(tag) => lookup(tag),
            QueryExpr::And(left, right) => {
                let lhs = left.eval(lookup);
                let rhs = right.eval(lookup);
                lhs.intersection(&rhs).cloned().collect()
            }
            QueryExpr::Or(left, right) => {
                let mut result = left.eval(lookup);
                result.extend(right.eval(lookup));
                result
            }
        }
    }
}

/// SQL ライク記述のパースエラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryParseError {
    /// エラーメッセージ。
    pub message: String,
    /// 入力内のエラー位置(バイトオフセット)。
    pub position: usize,
}

impl std::fmt::Display for QueryParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (位置: {})", self.message, self.position)
    }
}

impl std::error::Error for QueryParseError {}

/// SQL ライク記述をパースする。
///
/// 構文: `tag = 'name'`、`AND` / `OR`、括弧。優先順位は AND > OR。
///
/// 例: `tag = 'rust' AND tag = 'language:english'`
pub fn parse_sql_like(input: &str) -> Result<QueryExpr, QueryParseError> {
    let tokens = tokenize(input)?;
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_or()?;
    parser.expect_end()?;
    Ok(expr)
}

/// タグ文字列を照合用キーへ正規化する。
fn normalize_tag_key(raw: &str) -> String {
    Tag::parse(raw)
        .map(|t| t.key())
        .unwrap_or_else(|| raw.trim().to_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// 識別子 `tag`。
    Tag,
    /// 記号 `=`。
    Eq,
    /// 文字列リテラル。
    Str(String),
    /// キーワード `AND`。
    And,
    /// キーワード `OR`。
    Or,
    /// 開き括弧。
    LParen,
    /// 閉じ括弧。
    RParen,
}

/// 入力をトークン列へ分割する。
fn tokenize(input: &str) -> Result<Vec<Token>, QueryParseError> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        match ch {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'=' => {
                tokens.push(Token::Eq);
                i += 1;
            }
            b'\'' | b'"' => {
                let quote = ch;
                let start = i;
                i += 1;
                let mut value = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        // 同じ引用符が 2 つ連続すればエスケープ
                        if i + 1 < bytes.len() && bytes[i + 1] == quote {
                            value.push(quote as char);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    // UTF-8 の多バイト文字を壊さないよう文字単位で進める
                    let s = &input[i..];
                    let c = s.chars().next().unwrap_or('\u{fffd}');
                    value.push(c);
                    i += c.len_utf8();
                }
                if !closed {
                    return Err(QueryParseError {
                        message: "文字列リテラルが閉じられていません".to_string(),
                        position: start,
                    });
                }
                tokens.push(Token::Str(value));
            }
            _ => {
                let start = i;
                let ident: String = input[i..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .inspect(|c| i += c.len_utf8())
                    .collect();
                if ident.is_empty() {
                    return Err(QueryParseError {
                        message: format!(
                            "不正な文字 '{}' です",
                            input[start..].chars().next().unwrap_or('?')
                        ),
                        position: start,
                    });
                }
                match ident.to_ascii_uppercase().as_str() {
                    "TAG" => tokens.push(Token::Tag),
                    "AND" => tokens.push(Token::And),
                    "OR" => tokens.push(Token::Or),
                    _ => {
                        return Err(QueryParseError {
                            message: format!(
                                "不明な識別子 '{}' です(`tag` のみ使用できます)",
                                ident
                            ),
                            position: start,
                        });
                    }
                }
            }
        }
    }
    Ok(tokens)
}

/// 再帰下降パーサー。
struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn err<T>(&self, message: impl Into<String>) -> Result<T, QueryParseError> {
        Err(QueryParseError {
            message: message.into(),
            position: self.pos,
        })
    }

    /// `or_expr := and_expr ( OR and_expr )*`
    fn parse_or(&mut self) -> Result<QueryExpr, QueryParseError> {
        let mut left = self.parse_and()?;
        while self.peek() == Some(&Token::Or) {
            self.pos += 1;
            let right = self.parse_and()?;
            left = QueryExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// `and_expr := primary ( AND primary )*`
    fn parse_and(&mut self) -> Result<QueryExpr, QueryParseError> {
        let mut left = self.parse_primary()?;
        while self.peek() == Some(&Token::And) {
            self.pos += 1;
            let right = self.parse_primary()?;
            left = QueryExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// `primary := '(' or_expr ')' | 'tag' '=' string`
    fn parse_primary(&mut self) -> Result<QueryExpr, QueryParseError> {
        match self.next() {
            Some(Token::LParen) => {
                let expr = self.parse_or()?;
                if self.next() != Some(Token::RParen) {
                    return self.err("')' がありません");
                }
                Ok(expr)
            }
            Some(Token::Tag) => {
                if self.next() != Some(Token::Eq) {
                    return self.err("'tag' の後には '=' が必要です");
                }
                match self.next() {
                    Some(Token::Str(value)) => Ok(QueryExpr::Tag(normalize_tag_key(&value))),
                    _ => self.err("'=' の後には文字列リテラルが必要です"),
                }
            }
            _ => self.err("式が必要です(例: tag = 'name')"),
        }
    }

    fn expect_end(&self) -> Result<(), QueryParseError> {
        if self.pos < self.tokens.len() {
            return self.err("式の末尾に余分なトークンがあります");
        }
        Ok(())
    }
}
