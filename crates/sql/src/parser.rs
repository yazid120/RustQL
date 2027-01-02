//! Recursive-descent statement parser with precedence climbing for expressions.

use crate::ast::*;
use crate::error::ParseError;
use crate::lexer::{Tok, Token, tokenize, tokenize_statement};

/// Words that cannot be used as unquoted identifiers or implicit aliases.
/// `OFFSET` and `FULL` are not reserved, as in MySQL.
const RESERVED: [&str; 55] = [
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "DROP",
    "TABLE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "LIKE",
    "IN",
    "BETWEEN",
    "AS",
    "PRIMARY",
    "KEY",
    "DEFAULT",
    "TRUE",
    "FALSE",
    "DIV",
    "MOD",
    "SHOW",
    "DESC",
    "DESCRIBE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "OUTER",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "GROUP",
    "BY",
    "HAVING",
    "ORDER",
    "ASC",
    "LIMIT",
    "DISTINCT",
    "EXPLAIN",
    "INDEX",
    "UNIQUE",
    "FOR",
    "LOCK",
    "CONSTRAINT",
    "FOREIGN",
    "REFERENCES",
];

/// Maximum nesting of parentheses / prefix operators, to bound recursion.
const MAX_DEPTH: u32 = 128;

/// Maximum binary and postfix operators (`+`, `AND`, `IS NULL`, `LIKE`, ...)
/// in one top-level expression. Operator chains build left-leaning trees
/// that evaluation and drop walk recursively, so their size is bounded.
const MAX_EXPR_NODES: u32 = 1000;

/// Parses one or more `;`-separated statements. Empty statements are skipped.
pub fn parse(sql: &str) -> Result<Vec<Statement>, ParseError> {
    let toks = tokenize(sql)?;
    let mut p = Parser {
        sql,
        toks,
        pos: 0,
        depth: 0,
        nodes: 0,
        interval_arg: false,
    };
    let mut out = Vec::new();
    loop {
        while p.accept_punct(";") {}
        if matches!(p.peek(), Tok::Eof) {
            return Ok(out);
        }
        out.push(p.statement()?);
        if !p.is_punct(";") && !matches!(p.peek(), Tok::Eof) {
            return Err(p.err());
        }
    }
}

/// Parses the first statement at or after byte offset `start` of `sql`: skips
/// empty statements, parses one, consumes its terminating `;` if present and
/// returns it with the byte offset just after it. `Ok(None)` when only
/// whitespace, comments and `;` remain. Only that statement is lexed, so an
/// error later in `sql` does not affect it. Error positions refer to `sql`.
pub fn parse_first(sql: &str, start: usize) -> Result<Option<(Statement, usize)>, ParseError> {
    let mut start = start;
    loop {
        let (toks, end) = tokenize_statement(sql, start)?;
        let mut p = Parser {
            sql,
            toks,
            pos: 0,
            depth: 0,
            nodes: 0,
            interval_arg: false,
        };
        if p.accept_punct(";") {
            start = end;
            continue;
        }
        if matches!(p.peek(), Tok::Eof) {
            return Ok(None);
        }
        let stmt = p.statement()?;
        p.accept_punct(";");
        if !matches!(p.peek(), Tok::Eof) {
            return Err(p.err());
        }
        return Ok(Some((stmt, end)));
    }
}

struct Parser<'a> {
    sql: &'a str,
    toks: Vec<Token>,
    pos: usize,
    depth: u32,
    /// Operator nodes built so far in the current top-level expression.
    nodes: u32,
    /// Set while parsing a function argument that starts with `INTERVAL`:
    /// the only place a bare `INTERVAL n unit` may stand alone.
    interval_arg: bool,
}

fn is_reserved(w: &str) -> bool {
    RESERVED.iter().any(|r| r.eq_ignore_ascii_case(w))
}

/// Reserved words that are still function names when followed by `(`.
fn is_reserved_function(w: &str) -> bool {
    ["LEFT", "RIGHT", "MOD"]
        .iter()
        .any(|r| r.eq_ignore_ascii_case(w))
}

/// Keywords that call a function without parentheses.
fn is_niladic_keyword(w: &str) -> bool {
    [
        "CURRENT_DATE",
        "CURRENT_TIMESTAMP",
        "LOCALTIME",
        "LOCALTIMESTAMP",
    ]
    .iter()
    .any(|r| r.eq_ignore_ascii_case(w))
}

/// Appends each column-level `UNIQUE` clause as an `AddIndex` item.
fn push_uniques(items: &mut Vec<AlterItem>, uniques: Vec<IndexClause>) {
    for u in uniques {
        items.push(AlterItem::AddIndex {
            name: u.name,
            unique: u.unique,
            columns: u.columns,
        });
    }
}

fn bin(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

impl Parser<'_> {
    // ---- token helpers ----

    fn peek(&self) -> &Tok {
        self.peek_at(0)
    }

    fn peek_at(&self, n: usize) -> &Tok {
        const EOF: Tok = Tok::Eof;
        self.toks.get(self.pos + n).map_or(&EOF, |t| &t.tok)
    }

    fn advance(&mut self) {
        if self.pos < self.toks.len() {
            self.pos += 1;
        }
    }

    /// 1-based line and column of the current token (or the last one at end of input).
    fn here(&self) -> (u32, u32) {
        self.toks
            .get(self.pos)
            .or(self.toks.last())
            .map_or((1, 1), |t| (t.line, t.col))
    }

    /// Error pointing at the current token.
    fn err(&self) -> ParseError {
        match self.toks.get(self.pos).or(self.toks.last()) {
            Some(t) => ParseError::near(self.sql, t.offset, t.line, t.col),
            None => ParseError::near(self.sql, self.sql.len(), 1, 1),
        }
    }

    fn enter(&mut self) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.err());
        }
        Ok(())
    }

    /// Counts one operator node; the error points at the operator token.
    fn grow(&mut self) -> Result<(), ParseError> {
        self.nodes += 1;
        if self.nodes > MAX_EXPR_NODES {
            return Err(self.err());
        }
        Ok(())
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.is_kw_at(0, kw)
    }

    fn accept_kw(&mut self, kw: &str) -> bool {
        let hit = self.is_kw(kw);
        if hit {
            self.advance();
        }
        hit
    }

    fn expect_kw(&mut self, kw: &str) -> Result<(), ParseError> {
        if self.accept_kw(kw) {
            Ok(())
        } else {
            Err(self.err())
        }
    }

    fn is_punct_at(&self, n: usize, p: &str) -> bool {
        matches!(self.peek_at(n), Tok::Punct(q) if *q == p)
    }

    fn is_punct(&self, p: &str) -> bool {
        matches!(self.peek(), Tok::Punct(q) if *q == p)
    }

    fn accept_punct(&mut self, p: &str) -> bool {
        let hit = self.is_punct(p);
        if hit {
            self.advance();
        }
        hit
    }

    fn expect_punct(&mut self, p: &str) -> Result<(), ParseError> {
        if self.accept_punct(p) {
            Ok(())
        } else {
            Err(self.err())
        }
    }

    /// True if the token at lookahead `n` can be an identifier.
    fn is_ident_at(&self, n: usize) -> bool {
        match self.peek_at(n) {
            Tok::Word(w) => !is_reserved(w),
            Tok::QuotedIdent(_) => true,
            _ => false,
        }
    }

    /// True if the token at lookahead `n` can begin an operand. A
    /// non-reserved keyword (`CASE`, `INTERVAL`) starts its construct only
    /// when an operand follows; otherwise it names a column.
    fn operand_at(&self, n: usize) -> bool {
        match self.peek_at(n) {
            Tok::Number(_) | Tok::Str(_) | Tok::SysVar(_) | Tok::QuotedIdent(_) => true,
            Tok::Punct(p) => matches!(*p, "(" | "-" | "+"),
            Tok::Word(w) => {
                !is_reserved(w)
                    || ["NOT", "NULL", "TRUE", "FALSE"]
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(w))
                    || (is_reserved_function(w) && self.is_punct_at(n + 1, "("))
            }
            Tok::Eof => false,
        }
    }

    fn ident(&mut self) -> Result<String, ParseError> {
        if !self.is_ident_at(0) {
            return Err(self.err());
        }
        let name = match self.peek() {
            Tok::Word(w) | Tok::QuotedIdent(w) => w.clone(),
            _ => return Err(self.err()),
        };
        self.advance();
        Ok(name)
    }

    /// `ident [. ident]`: a table name, optionally qualified by its database.
    fn table_name(&mut self) -> Result<TableName, ParseError> {
        let first = self.ident()?;
        if self.accept_punct(".") {
            let name = self.ident()?;
            Ok(TableName {
                db: Some(first),
                name,
            })
        } else {
            Ok(TableName::bare(first))
        }
    }

    /// Byte offset just past the end of token `i`. Words, numbers and punctuation
    /// have a known source length; for strings and quoted identifiers the end is
    /// taken from the next token's offset (callers trim trailing whitespace, so
    /// only a comment directly after such a token could leak into the slice).
    fn token_end(&self, i: usize) -> usize {
        let Some(t) = self.toks.get(i) else {
            return self.sql.len();
        };
        match &t.tok {
            Tok::Word(s) | Tok::Number(s) => t.offset + s.len(),
            Tok::SysVar(s) => t.offset + 2 + s.len(),
            Tok::Punct(p) => t.offset + p.len(),
            _ => self.toks.get(i + 1).map_or(self.sql.len(), |n| n.offset),
        }
    }

    // ---- statements ----

    fn statement(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("SELECT") {
            self.select().map(Statement::Select)
        } else if self.accept_kw("EXPLAIN") {
            let analyze = self.accept_kw("ANALYZE");
            self.expect_kw("SELECT")?;
            self.select()
                .map(|select| Statement::Explain { analyze, select })
        } else if self.accept_kw("ANALYZE") {
            self.analyze().map(Statement::Analyze)
        } else if self.accept_kw("INSERT") {
            self.insert().map(Statement::Insert)
        } else if self.accept_kw("UPDATE") {
            self.update().map(Statement::Update)
        } else if self.accept_kw("DELETE") {
            self.delete().map(Statement::Delete)
        } else if self.accept_kw("CREATE") {
            self.create()
        } else if self.accept_kw("DROP") {
            self.drop()
        } else if self.accept_kw("SHOW") {
            self.show()
        } else if self.accept_kw("RENAME") {
            self.rename()
        } else if self.accept_kw("ALTER") {
            self.alter()
        } else if self.accept_kw("GRANT") {
            self.grant()
        } else if self.accept_kw("REVOKE") {
            self.revoke()
        } else if self.accept_kw("FLUSH") {
            self.expect_kw("PRIVILEGES")?;
            Ok(Statement::FlushPrivileges)
        } else if self.accept_kw("DESCRIBE") || self.accept_kw("DESC") {
            self.table_name().map(Statement::Describe)
        } else if self.accept_kw("BEGIN") {
            // Not reserved: `BEGIN` is a keyword only as a statement's first word.
            self.accept_kw("WORK");
            Ok(Statement::Begin)
        } else if self.accept_kw("START") {
            self.expect_kw("TRANSACTION")?;
            Ok(Statement::Begin)
        } else if self.accept_kw("COMMIT") {
            self.accept_kw("WORK");
            Ok(Statement::Commit)
        } else if self.accept_kw("ROLLBACK") {
            self.accept_kw("WORK");
            Ok(Statement::Rollback)
        } else if self.accept_kw("SET") {
            self.set()
        } else if self.accept_kw("USE") {
            self.ident().map(Statement::Use)
        } else {
            Err(self.err())
        }
    }

    /// `ANALYZE [NO_WRITE_TO_BINLOG | LOCAL] TABLE t[, ...] [histogram op]`, after
    /// `ANALYZE`. The binlog modifier is accepted and ignored.
    fn analyze(&mut self) -> Result<Analyze, ParseError> {
        if !self.accept_kw("NO_WRITE_TO_BINLOG") {
            self.accept_kw("LOCAL");
        }
        self.expect_kw("TABLE")?;
        let mut tables = vec![self.table_name()?];
        while self.accept_punct(",") {
            tables.push(self.table_name()?);
        }
        let histogram = if self.is_kw("UPDATE") || self.is_kw("DROP") {
            let update = self.is_kw("UPDATE");
            if tables.len() != 1 {
                return Err(self.err());
            }
            self.advance();
            self.expect_kw("HISTOGRAM")?;
            self.expect_kw("ON")?;
            let mut columns = vec![self.ident()?];
            while self.accept_punct(",") {
                columns.push(self.ident()?);
            }
            Some(if update {
                let buckets = if self.accept_kw("WITH") {
                    let n = match self.peek() {
                        Tok::Number(n) => n.parse::<u64>().map_err(|_| self.err())?,
                        _ => return Err(self.err()),
                    };
                    self.advance();
                    self.expect_kw("BUCKETS")?;
                    Some(n)
                } else {
                    None
                };
                HistogramOp::Update { columns, buckets }
            } else {
                HistogramOp::Drop { columns }
            })
        } else {
            None
        };
        Ok(Analyze { tables, histogram })
    }

    /// `SET ...` after `SET`: `NAMES`, `CHARACTER SET` / `CHARSET`,
    /// `[SESSION] TRANSACTION ...`, else a list of variable assignments. A lone
    /// `SET autocommit = <word|number|string>` is `SetAutocommit` (its value is
    /// `0`, `1`, `ON` or `OFF`, else error 1231).
    fn set(&mut self) -> Result<Statement, ParseError> {
        if self.is_kw("PASSWORD") && (self.is_punct_at(1, "=") || self.is_kw_at(1, "FOR")) {
            return self.set_password();
        }
        if self.is_kw("NAMES") && !self.is_punct_at(1, "=") && !self.is_punct_at(1, ":=") {
            self.advance();
            let charset = self.charset_name()?;
            let collation = if self.accept_kw("COLLATE") {
                Some(self.charset_name()?)
            } else {
                None
            };
            return Ok(Statement::SetNames { charset, collation });
        }
        if self.is_kw("CHARSET") && !self.is_punct_at(1, "=") && !self.is_punct_at(1, ":=") {
            self.advance();
            let charset = self.charset_name()?;
            return Ok(Statement::SetNames {
                charset,
                collation: None,
            });
        }
        if self.is_kw("CHARACTER") && self.is_kw_at(1, "SET") {
            self.advance();
            self.advance();
            let charset = self.charset_name()?;
            return Ok(Statement::SetNames {
                charset,
                collation: None,
            });
        }
        if self.is_kw("SESSION") && self.is_kw_at(1, "TRANSACTION") {
            self.advance();
            return self.set_isolation(IsolationScope::Session);
        }
        if self.is_kw("TRANSACTION") {
            return self.set_isolation(IsolationScope::Next);
        }
        let lone_autocommit = matches!(self.peek(), Tok::Word(w) | Tok::QuotedIdent(w)
                if w.eq_ignore_ascii_case("autocommit"))
            && self.is_punct_at(1, "=")
            && matches!(
                self.peek_at(2),
                Tok::Word(_) | Tok::Number(_) | Tok::Str(_) | Tok::QuotedIdent(_)
            )
            && (matches!(self.peek_at(3), Tok::Eof) || self.is_punct_at(3, ";"));
        if lone_autocommit {
            self.advance();
            self.advance();
            return self.set_autocommit_value();
        }
        let mut assignments = vec![self.set_assignment()?];
        while self.accept_punct(",") {
            assignments.push(self.set_assignment()?);
        }
        Ok(Statement::SetVariables(assignments))
    }

    /// A character set or collation name: bare word, quoted identifier or string, lowercased.
    fn charset_name(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Tok::Word(w) | Tok::QuotedIdent(w) | Tok::Str(w) => {
                let name = w.to_ascii_lowercase();
                self.advance();
                Ok(name)
            }
            _ => Err(self.err()),
        }
    }

    /// `[SESSION|GLOBAL|LOCAL] name = expr` or `@@[scope.]name = expr`.
    fn set_assignment(&mut self) -> Result<SetAssignment, ParseError> {
        let (scope, name) = match self.peek().clone() {
            Tok::SysVar(s) => {
                let parts = sysvar_parts(&s).ok_or_else(|| self.err())?;
                self.advance();
                parts
            }
            Tok::Word(w) | Tok::QuotedIdent(w) => {
                let scope = if self.is_scope_kw()
                    && !self.is_punct_at(1, "=")
                    && !self.is_punct_at(1, ":=")
                {
                    let g = self.is_kw("GLOBAL");
                    self.advance();
                    Some(if g {
                        VarScope::Global
                    } else {
                        VarScope::Session
                    })
                } else {
                    None
                };
                match scope {
                    Some(scope) => (scope, self.var_name()?),
                    None => {
                        self.advance();
                        (VarScope::Session, w.to_ascii_lowercase())
                    }
                }
            }
            _ => return Err(self.err()),
        };
        if !self.accept_punct("=") {
            self.expect_punct(":=")?;
        }
        let value = if (self.is_kw("ON") || self.is_kw("OFF"))
            && (matches!(self.peek_at(1), Tok::Eof)
                || self.is_punct_at(1, ",")
                || self.is_punct_at(1, ";"))
        {
            let on = self.is_kw("ON");
            self.advance();
            Expr::Literal(Literal::Str(if on { "ON" } else { "OFF" }.to_string()))
        } else {
            self.root_expr()?
        };
        Ok(SetAssignment { scope, name, value })
    }

    fn is_scope_kw(&self) -> bool {
        self.is_kw("SESSION") || self.is_kw("GLOBAL") || self.is_kw("LOCAL")
    }

    fn var_name(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Tok::Word(w) | Tok::QuotedIdent(w) => {
                let name = w.to_ascii_lowercase();
                self.advance();
                Ok(name)
            }
            _ => Err(self.err()),
        }
    }

    /// The value of `SET autocommit = <value>`, after the `=`.
    fn set_autocommit_value(&mut self) -> Result<Statement, ParseError> {
        let (line, col) = self.here();
        let value = match self.peek() {
            Tok::Word(w) | Tok::Number(w) | Tok::Str(w) | Tok::QuotedIdent(w) => w.clone(),
            _ => return Err(self.err()),
        };
        self.advance();
        if value == "1" || value.eq_ignore_ascii_case("ON") {
            Ok(Statement::SetAutocommit(true))
        } else if value == "0" || value.eq_ignore_ascii_case("OFF") {
            Ok(Statement::SetAutocommit(false))
        } else {
            Err(ParseError::coded(
                1231,
                format!("Variable 'autocommit' can't be set to the value of '{value}'"),
                line,
                col,
            ))
        }
    }

    /// `TRANSACTION ISOLATION LEVEL <level>` after `SET [SESSION]`.
    fn set_isolation(&mut self, scope: IsolationScope) -> Result<Statement, ParseError> {
        self.expect_kw("TRANSACTION")?;
        self.expect_kw("ISOLATION")?;
        self.expect_kw("LEVEL")?;
        let level = if self.accept_kw("READ") {
            if self.accept_kw("UNCOMMITTED") {
                IsolationLevel::ReadUncommitted
            } else {
                self.expect_kw("COMMITTED")?;
                IsolationLevel::ReadCommitted
            }
        } else if self.accept_kw("REPEATABLE") {
            self.expect_kw("READ")?;
            IsolationLevel::RepeatableRead
        } else {
            self.expect_kw("SERIALIZABLE")?;
            IsolationLevel::Serializable
        };
        Ok(Statement::SetIsolation { scope, level })
    }

    fn where_clause(&mut self) -> Result<Option<Expr>, ParseError> {
        if self.accept_kw("WHERE") {
            self.root_expr().map(Some)
        } else {
            Ok(None)
        }
    }

    fn select(&mut self) -> Result<Select, ParseError> {
        let distinct = self.accept_kw("DISTINCT");
        let mut items = vec![self.select_item()?];
        while self.accept_punct(",") {
            items.push(self.select_item()?);
        }
        let mut from = Vec::new();
        if self.accept_kw("FROM") {
            from.push(self.join_chain()?);
            while self.accept_punct(",") {
                from.push(self.join_chain()?);
            }
        }
        let selection = self.where_clause()?;
        let mut group_by = Vec::new();
        if self.accept_kw("GROUP") {
            self.expect_kw("BY")?;
            group_by.push(self.root_expr()?);
            while self.accept_punct(",") {
                group_by.push(self.root_expr()?);
            }
        }
        let having = if self.accept_kw("HAVING") {
            Some(self.root_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.accept_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.root_expr()?;
                let desc = if self.accept_kw("DESC") {
                    true
                } else {
                    self.accept_kw("ASC");
                    false
                };
                order_by.push(OrderItem { expr, desc });
                if !self.accept_punct(",") {
                    break;
                }
            }
        }
        let (mut limit, mut offset) = (None, None);
        if self.accept_kw("LIMIT") {
            let first = self.count()?;
            if self.accept_punct(",") {
                offset = Some(first);
                limit = Some(self.count()?);
            } else {
                limit = Some(first);
                if self.accept_kw("OFFSET") {
                    offset = Some(self.count()?);
                }
            }
        }
        let lock = self.lock_clause()?;
        Ok(Select {
            distinct,
            items,
            from,
            selection,
            group_by,
            having,
            order_by,
            limit,
            offset,
            lock,
        })
    }

    /// `FOR {UPDATE | SHARE} [NOWAIT | SKIP LOCKED]` or `LOCK IN SHARE
    /// MODE`, after the last clause of a `SELECT`. `FOR ... OF tbl` is valid
    /// MySQL that is not supported yet (1235).
    fn lock_clause(&mut self) -> Result<Option<LockClause>, ParseError> {
        if self.accept_kw("LOCK") {
            self.expect_kw("IN")?;
            self.expect_kw("SHARE")?;
            self.expect_kw("MODE")?;
            return Ok(Some(LockClause {
                mode: LockStrength::Share,
                wait: LockWaitPolicy::Wait,
            }));
        }
        if !self.accept_kw("FOR") {
            return Ok(None);
        }
        let mode = if self.accept_kw("UPDATE") {
            LockStrength::Update
        } else {
            self.expect_kw("SHARE")?;
            LockStrength::Share
        };
        if self.is_kw("OF") {
            let (line, col) = self.here();
            return Err(ParseError::unsupported("FOR UPDATE/SHARE OF", line, col));
        }
        let wait = if self.accept_kw("NOWAIT") {
            LockWaitPolicy::NoWait
        } else if self.accept_kw("SKIP") {
            self.expect_kw("LOCKED")?;
            LockWaitPolicy::SkipLocked
        } else {
            LockWaitPolicy::Wait
        };
        Ok(Some(LockClause { mode, wait }))
    }

    /// A non-negative integer literal (`LIMIT` / `OFFSET` values).
    fn count(&mut self) -> Result<u64, ParseError> {
        let n = match self.peek() {
            Tok::Number(s) => s.parse::<u64>().map_err(|_| self.err())?,
            _ => return Err(self.err()),
        };
        self.advance();
        Ok(n)
    }

    /// `( SELECT ... )` at the current `(`: a nested select. It shares the
    /// nesting depth with parentheses but has its own operator-node budget,
    /// restored afterwards for the enclosing expression.
    fn paren_select(&mut self) -> Result<Box<Select>, ParseError> {
        self.expect_punct("(")?;
        self.expect_kw("SELECT")?;
        self.enter()?;
        let outer_nodes = std::mem::replace(&mut self.nodes, 0);
        let select = self.select();
        self.nodes = outer_nodes;
        self.depth -= 1;
        let select = select?;
        self.expect_punct(")")?;
        Ok(Box::new(select))
    }

    fn table_ref(&mut self) -> Result<TableRef, ParseError> {
        if self.is_punct("(") {
            if !self.is_kw_at(1, "SELECT") {
                return Err(self.err());
            }
            let select = self.paren_select()?;
            let alias = if self.accept_kw("AS") || self.is_ident_at(0) {
                self.ident()?
            } else {
                let (line, col) = self.here();
                return Err(ParseError::coded(
                    1248,
                    "Every derived table must have its own alias".to_string(),
                    line,
                    col,
                ));
            };
            return Ok(TableRef {
                source: TableSource::Derived(select),
                alias: Some(alias),
            });
        }
        let name = self.table_name()?;
        let alias = if self.accept_kw("AS") || self.is_ident_at(0) {
            Some(self.ident()?)
        } else {
            None
        };
        Ok(TableRef {
            source: TableSource::Named(name),
            alias,
        })
    }

    fn join_chain(&mut self) -> Result<TableWithJoins, ParseError> {
        let base = self.table_ref()?;
        let mut joins = Vec::new();
        loop {
            let kind = if self.accept_kw("INNER") {
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.accept_kw("JOIN") {
                JoinKind::Inner
            } else if self.accept_kw("LEFT") {
                self.accept_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Left
            } else if self.accept_kw("CROSS") {
                self.expect_kw("JOIN")?;
                JoinKind::Cross
            } else if self.is_kw("RIGHT") || self.is_kw("NATURAL") {
                // Valid MySQL that is not supported yet: check the keywords,
                // then report 1235 at the first one.
                let (line, col) = self.here();
                let feature = if self.accept_kw("RIGHT") {
                    self.accept_kw("OUTER");
                    "RIGHT JOIN"
                } else {
                    self.advance();
                    if self.accept_kw("LEFT") || self.accept_kw("RIGHT") {
                        self.accept_kw("OUTER");
                    } else {
                        self.accept_kw("INNER");
                    }
                    "NATURAL JOIN"
                };
                self.expect_kw("JOIN")?;
                return Err(ParseError::unsupported(feature, line, col));
            } else {
                return Ok(TableWithJoins { base, joins });
            };
            let table = self.table_ref()?;
            if self.is_kw("USING") {
                let (line, col) = self.here();
                self.advance();
                self.expect_punct("(")?;
                self.ident()?;
                while self.accept_punct(",") {
                    self.ident()?;
                }
                self.expect_punct(")")?;
                return Err(ParseError::unsupported("JOIN ... USING", line, col));
            }
            let on = if kind == JoinKind::Cross {
                None
            } else {
                self.expect_kw("ON")?;
                Some(self.root_expr()?)
            };
            joins.push(Join { kind, table, on });
        }
    }

    fn select_item(&mut self) -> Result<SelectItem, ParseError> {
        if self.accept_punct("*") {
            return Ok(SelectItem::Wildcard {
                db: None,
                table: None,
            });
        }
        if self.is_ident_at(0)
            && matches!(self.peek_at(1), Tok::Punct("."))
            && matches!(self.peek_at(2), Tok::Punct("*"))
        {
            let table = self.ident()?;
            self.advance();
            self.advance();
            return Ok(SelectItem::Wildcard {
                db: None,
                table: Some(table),
            });
        }
        if self.is_ident_at(0)
            && matches!(self.peek_at(1), Tok::Punct("."))
            && self.is_ident_at(2)
            && matches!(self.peek_at(3), Tok::Punct("."))
            && matches!(self.peek_at(4), Tok::Punct("*"))
        {
            let db = self.ident()?;
            self.advance();
            let table = self.ident()?;
            self.advance();
            self.advance();
            return Ok(SelectItem::Wildcard {
                db: Some(db),
                table: Some(table),
            });
        }
        let start = self.toks.get(self.pos).map_or(self.sql.len(), |t| t.offset);
        let expr = self.root_expr()?;
        // Text runs from the first token to the end of the last consumed token.
        let end = self.token_end(self.pos.saturating_sub(1)).max(start);
        let text = self
            .sql
            .get(start..end)
            .unwrap_or("")
            .trim_end()
            .to_string();
        let alias = if self.accept_kw("AS") || self.is_ident_at(0) {
            Some(self.ident()?)
        } else {
            None
        };
        Ok(SelectItem::Expr { expr, alias, text })
    }

    fn insert(&mut self) -> Result<Insert, ParseError> {
        self.expect_kw("INTO")?;
        let table = self.table_name()?;
        // `(SELECT ...)` is the source, not a column list.
        let columns = if self.is_punct("(") && !self.is_kw_at(1, "SELECT") {
            self.advance();
            let cols = self.ident_list()?;
            self.expect_punct(")")?;
            Some(cols)
        } else {
            None
        };
        if self.is_kw("SELECT") || self.is_punct("(") {
            let select = if self.accept_kw("SELECT") {
                Box::new(self.select()?)
            } else {
                self.paren_select()?
            };
            return Ok(Insert {
                table,
                columns,
                source: InsertSource::Select(select),
            });
        }
        self.expect_kw("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect_punct("(")?;
            let mut row = vec![self.root_expr()?];
            while self.accept_punct(",") {
                row.push(self.root_expr()?);
            }
            rows.push(row);
            self.expect_punct(")")?;
            if !self.accept_punct(",") {
                break;
            }
        }
        Ok(Insert {
            table,
            columns,
            source: InsertSource::Values(rows),
        })
    }

    fn update(&mut self) -> Result<Update, ParseError> {
        let table = self.table_name()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect_punct("=")?;
            assignments.push((col, self.root_expr()?));
            if !self.accept_punct(",") {
                break;
            }
        }
        let selection = self.where_clause()?;
        Ok(Update {
            table,
            assignments,
            selection,
        })
    }

    fn delete(&mut self) -> Result<Delete, ParseError> {
        self.expect_kw("FROM")?;
        let table = self.table_name()?;
        let selection = self.where_clause()?;
        Ok(Delete { table, selection })
    }

    fn show(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("DATABASES") || self.accept_kw("SCHEMAS") {
            let like = self.opt_like()?;
            return Ok(Statement::ShowDatabases { like });
        }
        if self.accept_kw("DATABASE") {
            self.expect_kw("STATUS")?;
            let like = self.opt_like()?;
            return Ok(Statement::ShowDatabaseStatus { like });
        }
        if self.accept_kw("CREATE") {
            if self.accept_kw("TABLE") {
                return self.table_name().map(Statement::ShowCreateTable);
            }
            if !(self.accept_kw("DATABASE") || self.accept_kw("SCHEMA")) {
                return Err(self.err());
            }
            let if_not_exists = self.if_not_exists()?;
            let name = self.ident()?;
            return Ok(Statement::ShowCreateDatabase {
                name,
                if_not_exists,
            });
        }
        if self.accept_kw("GRANTS") {
            let account = if self.accept_kw("FOR") {
                Some(self.account()?)
            } else {
                None
            };
            return Ok(Statement::ShowGrants { account });
        }
        if self.accept_kw("TABLES") {
            let from = if self.accept_kw("FROM") || self.accept_kw("IN") {
                Some(self.ident()?)
            } else {
                None
            };
            return Ok(Statement::ShowTables { from });
        }
        if self.accept_kw("INDEX") || self.accept_kw("INDEXES") || self.accept_kw("KEYS") {
            if !self.accept_kw("FROM") {
                self.expect_kw("IN")?;
            }
            return self.table_name().map(Statement::ShowIndex);
        }
        Err(self.err())
    }

    /// `[LIKE 'pattern']`.
    fn opt_like(&mut self) -> Result<Option<String>, ParseError> {
        if !self.accept_kw("LIKE") {
            return Ok(None);
        }
        match self.peek().clone() {
            Tok::Str(s) => {
                self.advance();
                Ok(Some(s))
            }
            _ => Err(self.err()),
        }
    }

    /// `[IF NOT EXISTS]`.
    fn if_not_exists(&mut self) -> Result<bool, ParseError> {
        if self.accept_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    // ---- accounts and privileges ----

    /// `name` or `'name'` / `"name"` / `` `name` ``.
    fn account_part(&mut self) -> Result<String, ParseError> {
        match self.peek().clone() {
            Tok::Str(s) | Tok::QuotedIdent(s) => {
                self.advance();
                Ok(s)
            }
            _ => self.ident(),
        }
    }

    /// `user[@host]`, each part optionally quoted; the host defaults to `%`.
    fn account(&mut self) -> Result<Account, ParseError> {
        let user = self.account_part()?;
        let host = if self.accept_punct("@") {
            match self.peek().clone() {
                Tok::Word(w) => {
                    self.advance();
                    w
                }
                _ => self.account_part()?,
            }
        } else {
            "%".to_string()
        };
        Ok(Account { user, host })
    }

    /// A string literal (a password).
    fn password_literal(&mut self) -> Result<String, ParseError> {
        match self.peek().clone() {
            Tok::Str(s) => {
                self.advance();
                Ok(s)
            }
            _ => Err(self.err()),
        }
    }

    /// `IDENTIFIED BY 'pw'`.
    fn identified_by(&mut self) -> Result<String, ParseError> {
        self.expect_kw("IDENTIFIED")?;
        self.expect_kw("BY")?;
        self.password_literal()
    }

    /// `CREATE USER ...`, after `CREATE USER`.
    fn create_user(&mut self) -> Result<Statement, ParseError> {
        let if_not_exists = self.if_not_exists()?;
        let account = self.account()?;
        let password = if self.is_kw("IDENTIFIED") {
            Some(self.identified_by()?)
        } else {
            None
        };
        Ok(Statement::CreateUser {
            account,
            password,
            if_not_exists,
        })
    }

    /// `ALTER USER acct IDENTIFIED BY 'pw'`, after `ALTER`.
    fn alter(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("TABLE") {
            return self.alter_table();
        }
        self.expect_kw("USER")?;
        let account = self.account()?;
        let password = self.identified_by()?;
        Ok(Statement::AlterUserPassword { account, password })
    }

    /// `ALTER TABLE t [item [, item ...]]`, after `ALTER TABLE`.
    fn alter_table(&mut self) -> Result<Statement, ParseError> {
        let table = self.table_name()?;
        let mut items = Vec::new();
        if !matches!(self.peek(), Tok::Eof) && !self.is_punct(";") {
            let (mut algorithm, mut lock) = (false, false);
            loop {
                self.alter_item(&mut items, &mut algorithm, &mut lock)?;
                if !self.accept_punct(",") {
                    break;
                }
            }
        }
        Ok(Statement::AlterTable { table, items })
    }

    fn column_position(&mut self) -> Result<Option<ColumnPosition>, ParseError> {
        if self.accept_kw("FIRST") {
            Ok(Some(ColumnPosition::First))
        } else if self.accept_kw("AFTER") {
            Ok(Some(ColumnPosition::After(self.ident()?)))
        } else {
            Ok(None)
        }
    }

    /// Parses a column definition and pushes it with its position; a
    /// column-level `UNIQUE` follows as its own `AddIndex` item.
    fn alter_column(
        &mut self,
        items: &mut Vec<AlterItem>,
        build: impl FnOnce(ColumnDef, Option<ColumnPosition>) -> AlterItem,
        with_position: bool,
    ) -> Result<(), ParseError> {
        let mut uniques = Vec::new();
        let def = self.column_def(&mut uniques)?;
        let position = if with_position {
            self.column_position()?
        } else {
            None
        };
        items.push(build(def, position));
        push_uniques(items, uniques);
        Ok(())
    }

    fn alter_item(
        &mut self,
        items: &mut Vec<AlterItem>,
        algorithm: &mut bool,
        lock: &mut bool,
    ) -> Result<(), ParseError> {
        if self.accept_kw("ADD") {
            if let Some(fk) = self.opt_foreign_key()? {
                items.push(AlterItem::AddForeignKey(fk));
                return Ok(());
            }
            if self.accept_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                items.push(AlterItem::AddPrimaryKey(self.paren_ident_list()?));
                return Ok(());
            }
            let unique = self.accept_kw("UNIQUE");
            if unique || self.is_kw("INDEX") || self.is_kw("KEY") {
                if !self.accept_kw("INDEX") {
                    self.accept_kw("KEY");
                }
                let name = if self.is_punct("(") {
                    None
                } else {
                    Some(self.ident()?)
                };
                let columns = self.paren_ident_list()?;
                items.push(AlterItem::AddIndex {
                    name,
                    unique,
                    columns,
                });
                return Ok(());
            }
            self.accept_kw("COLUMN");
            if self.accept_punct("(") {
                loop {
                    self.alter_column(
                        items,
                        |def, position| AlterItem::AddColumn { def, position },
                        false,
                    )?;
                    if !self.accept_punct(",") {
                        break;
                    }
                }
                return self.expect_punct(")");
            }
            return self.alter_column(
                items,
                |def, position| AlterItem::AddColumn { def, position },
                true,
            );
        }
        if self.accept_kw("DROP") {
            if self.accept_kw("FOREIGN") {
                self.expect_kw("KEY")?;
                items.push(AlterItem::DropForeignKey(self.ident()?));
            } else if self.accept_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                items.push(AlterItem::DropPrimaryKey);
            } else if self.accept_kw("INDEX") || self.accept_kw("KEY") {
                items.push(AlterItem::DropIndex(self.ident()?));
            } else {
                self.accept_kw("COLUMN");
                items.push(AlterItem::DropColumn(self.ident()?));
            }
            return Ok(());
        }
        if self.accept_kw("MODIFY") {
            self.accept_kw("COLUMN");
            return self.alter_column(
                items,
                |def, position| AlterItem::ModifyColumn { def, position },
                true,
            );
        }
        if self.accept_kw("CHANGE") {
            self.accept_kw("COLUMN");
            let old = self.ident()?;
            return self.alter_column(
                items,
                |def, position| AlterItem::ChangeColumn { old, def, position },
                true,
            );
        }
        if self.accept_kw("RENAME") {
            if self.accept_kw("COLUMN") {
                let from = self.ident()?;
                self.expect_kw("TO")?;
                items.push(AlterItem::RenameColumn {
                    from,
                    to: self.ident()?,
                });
            } else if self.accept_kw("INDEX") || self.accept_kw("KEY") {
                let from = self.ident()?;
                self.expect_kw("TO")?;
                items.push(AlterItem::RenameIndex {
                    from,
                    to: self.ident()?,
                });
            } else {
                if !self.accept_kw("TO") {
                    self.accept_kw("AS");
                }
                items.push(AlterItem::RenameTable(self.table_name()?));
            }
            return Ok(());
        }
        if self.accept_kw("ALTER") {
            self.accept_kw("COLUMN");
            let column = self.ident()?;
            if self.accept_kw("DROP") {
                self.expect_kw("DEFAULT")?;
                items.push(AlterItem::DropDefault(column));
            } else {
                self.expect_kw("SET")?;
                self.expect_kw("DEFAULT")?;
                self.nodes = 0;
                let default = self.additive()?;
                items.push(AlterItem::SetDefault { column, default });
            }
            return Ok(());
        }
        if self.accept_kw("AUTO_INCREMENT") {
            self.accept_punct("=");
            let n = match self.peek() {
                Tok::Number(s) => s.parse::<u64>().map_err(|_| self.err())?,
                _ => return Err(self.err()),
            };
            self.advance();
            items.push(AlterItem::AutoIncrement(n));
            return Ok(());
        }
        if self.is_kw("ALGORITHM") || self.is_kw("LOCK") {
            let is_algorithm = self.is_kw("ALGORITHM");
            let seen = if is_algorithm { algorithm } else { lock };
            if *seen {
                return Err(self.err());
            }
            *seen = true;
            self.advance();
            self.accept_punct("=");
            let word = match self.peek() {
                Tok::Word(w) => w.to_ascii_uppercase(),
                _ => return Err(self.err()),
            };
            let item = match (is_algorithm, word.as_str()) {
                (true, "DEFAULT") => AlterItem::Algorithm(AlterAlgorithm::Default),
                (true, "INSTANT") => AlterItem::Algorithm(AlterAlgorithm::Instant),
                (true, "INPLACE") => AlterItem::Algorithm(AlterAlgorithm::Inplace),
                (true, "COPY") => AlterItem::Algorithm(AlterAlgorithm::Copy),
                (false, "DEFAULT") => AlterItem::Lock(AlterLock::Default),
                (false, "NONE") => AlterItem::Lock(AlterLock::None),
                (false, "SHARED") => AlterItem::Lock(AlterLock::Shared),
                (false, "EXCLUSIVE") => AlterItem::Lock(AlterLock::Exclusive),
                _ => return Err(self.err()),
            };
            self.advance();
            items.push(item);
            return Ok(());
        }
        Err(self.err())
    }

    /// `SET PASSWORD [FOR acct] = 'pw'`, after `SET`.
    fn set_password(&mut self) -> Result<Statement, ParseError> {
        self.expect_kw("PASSWORD")?;
        let account = if self.accept_kw("FOR") {
            Some(self.account()?)
        } else {
            None
        };
        self.expect_punct("=")?;
        let password = self.password_literal()?;
        Ok(Statement::SetPassword { account, password })
    }

    fn privilege(&mut self) -> Result<Privilege, ParseError> {
        let p = if self.accept_kw("SELECT") {
            Privilege::Select
        } else if self.accept_kw("INSERT") {
            Privilege::Insert
        } else if self.accept_kw("UPDATE") {
            Privilege::Update
        } else if self.accept_kw("DELETE") {
            Privilege::Delete
        } else if self.accept_kw("CREATE") {
            if self.accept_kw("USER") {
                Privilege::CreateUser
            } else {
                Privilege::Create
            }
        } else if self.accept_kw("DROP") {
            Privilege::Drop
        } else if self.accept_kw("ALTER") {
            Privilege::Alter
        } else if self.accept_kw("INDEX") {
            Privilege::Index
        } else if self.accept_kw("REFERENCES") {
            Privilege::References
        } else if self.accept_kw("RELOAD") {
            Privilege::Reload
        } else if self.accept_kw("SUPER") {
            Privilege::Super
        } else if self.accept_kw("GRANT") {
            self.expect_kw("OPTION")?;
            Privilege::GrantOption
        } else if self.accept_kw("ALL") {
            self.accept_kw("PRIVILEGES");
            Privilege::All
        } else if self.accept_kw("USAGE") {
            Privilege::Usage
        } else {
            return Err(self.err());
        };
        Ok(p)
    }

    fn privilege_list(&mut self) -> Result<Vec<Privilege>, ParseError> {
        let mut privs = vec![self.privilege()?];
        while self.accept_punct(",") {
            privs.push(self.privilege()?);
        }
        Ok(privs)
    }

    /// `*.*`, `*`, `db.*`, `table` or `db.table`, after `ON`.
    fn priv_level(&mut self) -> Result<PrivLevel, ParseError> {
        if self.accept_punct("*") {
            if self.accept_punct(".") {
                self.expect_punct("*")?;
                return Ok(PrivLevel::Global);
            }
            return Ok(PrivLevel::CurrentDb);
        }
        let first = self.ident()?;
        if self.accept_punct(".") {
            if self.accept_punct("*") {
                return Ok(PrivLevel::Database(first));
            }
            let table = self.ident()?;
            return Ok(PrivLevel::Table {
                db: Some(first),
                table,
            });
        }
        Ok(PrivLevel::Table {
            db: None,
            table: first,
        })
    }

    /// `GRANT privs ON level TO acct [WITH GRANT OPTION]`, after `GRANT`.
    fn grant(&mut self) -> Result<Statement, ParseError> {
        let privileges = self.privilege_list()?;
        self.expect_kw("ON")?;
        let level = self.priv_level()?;
        self.expect_kw("TO")?;
        let account = self.account()?;
        let grant_option = if self.accept_kw("WITH") {
            self.expect_kw("GRANT")?;
            self.expect_kw("OPTION")?;
            true
        } else {
            false
        };
        Ok(Statement::Grant {
            privileges,
            level,
            account,
            grant_option,
        })
    }

    /// `REVOKE privs ON level FROM acct` or
    /// `REVOKE ALL [PRIVILEGES], GRANT OPTION FROM acct`, after `REVOKE`.
    fn revoke(&mut self) -> Result<Statement, ParseError> {
        let privileges = self.privilege_list()?;
        if !self.accept_kw("ON") {
            if privileges != [Privilege::All, Privilege::GrantOption] {
                return Err(self.err());
            }
            self.expect_kw("FROM")?;
            let account = self.account()?;
            return Ok(Statement::RevokeAll { account });
        }
        let level = self.priv_level()?;
        self.expect_kw("FROM")?;
        let account = self.account()?;
        Ok(Statement::Revoke {
            privileges,
            level,
            account,
        })
    }

    fn rename(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("TABLE") {
            let mut pairs = Vec::new();
            loop {
                let from = self.table_name()?;
                self.expect_kw("TO")?;
                pairs.push((from, self.table_name()?));
                if !self.accept_punct(",") {
                    break;
                }
            }
            return Ok(Statement::RenameTable(pairs));
        }
        if self.accept_kw("USER") {
            let from = self.account()?;
            self.expect_kw("TO")?;
            let to = self.account()?;
            return Ok(Statement::RenameUser { from, to });
        }
        if !(self.accept_kw("DATABASE") || self.accept_kw("SCHEMA")) {
            return Err(self.err());
        }
        let from = self.ident()?;
        self.expect_kw("TO")?;
        let to = self.ident()?;
        Ok(Statement::RenameDatabase { from, to })
    }

    fn create(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("USER") {
            return self.create_user();
        }
        if self.accept_kw("DATABASE") || self.accept_kw("SCHEMA") {
            let if_not_exists = self.if_not_exists()?;
            let name = self.ident()?;
            return Ok(Statement::CreateDatabase {
                name,
                if_not_exists,
            });
        }
        let unique = self.accept_kw("UNIQUE");
        if unique || self.is_kw("INDEX") {
            self.expect_kw("INDEX")?;
            let name = self.ident()?;
            self.expect_kw("ON")?;
            let table = self.table_name()?;
            let columns = self.paren_ident_list()?;
            return Ok(Statement::CreateIndex(CreateIndex {
                name,
                table,
                unique,
                columns,
            }));
        }
        self.create_table().map(Statement::CreateTable)
    }

    fn drop(&mut self) -> Result<Statement, ParseError> {
        if self.accept_kw("USER") {
            let if_exists = if self.accept_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let account = self.account()?;
            return Ok(Statement::DropUser { account, if_exists });
        }
        if self.accept_kw("DATABASE") || self.accept_kw("SCHEMA") {
            let if_exists = if self.accept_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.ident()?;
            return Ok(Statement::DropDatabase { name, if_exists });
        }
        if self.accept_kw("INDEX") {
            let name = if self.accept_kw("PRIMARY") {
                "PRIMARY".to_string()
            } else {
                self.ident()?
            };
            self.expect_kw("ON")?;
            let table = self.table_name()?;
            return Ok(Statement::DropIndex { name, table });
        }
        self.drop_table()
    }

    /// `( ident, ... )` with at least one name.
    fn paren_ident_list(&mut self) -> Result<Vec<String>, ParseError> {
        self.expect_punct("(")?;
        let cols = self.ident_list()?;
        self.expect_punct(")")?;
        Ok(cols)
    }

    fn drop_table(&mut self) -> Result<Statement, ParseError> {
        self.expect_kw("TABLE")?;
        let if_exists = if self.accept_kw("IF") {
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let mut names = vec![self.table_name()?];
        while self.accept_punct(",") {
            names.push(self.table_name()?);
        }
        Ok(Statement::DropTable { names, if_exists })
    }

    fn create_table(&mut self) -> Result<CreateTable, ParseError> {
        self.expect_kw("TABLE")?;
        let if_not_exists = if self.accept_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.table_name()?;
        self.expect_punct("(")?;
        let mut columns = Vec::new();
        let mut primary_keys = Vec::new();
        let mut indexes = Vec::new();
        let mut foreign_keys = Vec::new();
        loop {
            if let Some(fk) = self.opt_foreign_key()? {
                foreign_keys.push(fk);
            } else if self.accept_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                primary_keys.push(self.paren_ident_list()?);
            } else if self.is_kw("UNIQUE") || self.is_kw("INDEX") || self.is_kw("KEY") {
                let unique = self.accept_kw("UNIQUE");
                if !self.accept_kw("INDEX") {
                    self.accept_kw("KEY");
                }
                let name = if self.is_punct("(") {
                    None
                } else {
                    Some(self.ident()?)
                };
                let columns = self.paren_ident_list()?;
                indexes.push(IndexClause {
                    name,
                    unique,
                    columns,
                });
            } else {
                columns.push(self.column_def(&mut indexes)?);
            }
            if !self.accept_punct(",") {
                break;
            }
        }
        self.expect_punct(")")?;
        Ok(CreateTable {
            name,
            if_not_exists,
            columns,
            primary_keys,
            indexes,
            foreign_keys,
        })
    }

    /// `[CONSTRAINT [symbol]] FOREIGN KEY ...` when one starts here.
    fn opt_foreign_key(&mut self) -> Result<Option<ForeignKeyClause>, ParseError> {
        let mut name = None;
        if self.accept_kw("CONSTRAINT") {
            if !self.is_kw("FOREIGN") {
                name = Some(self.ident()?);
            }
            if !self.is_kw("FOREIGN") {
                return Err(self.err());
            }
        } else if !self.is_kw("FOREIGN") {
            return Ok(None);
        }
        self.expect_kw("FOREIGN")?;
        self.expect_kw("KEY")?;
        let index_name = if self.is_punct("(") {
            None
        } else {
            Some(self.ident()?)
        };
        let columns = self.paren_ident_list()?;
        let mut fk = self.references_tail()?;
        fk.name = name;
        fk.index_name = index_name;
        fk.columns = columns;
        Ok(Some(fk))
    }

    /// `REFERENCES tbl (cols) [MATCH ...] [ON DELETE|UPDATE action]...`;
    /// the caller fills in the child side.
    fn references_tail(&mut self) -> Result<ForeignKeyClause, ParseError> {
        self.expect_kw("REFERENCES")?;
        let parent = self.table_name()?;
        let parent_columns = self.paren_ident_list()?;
        let mut has_match = false;
        if self.accept_kw("MATCH") {
            if !(self.accept_kw("FULL") || self.accept_kw("PARTIAL") || self.accept_kw("SIMPLE")) {
                return Err(self.err());
            }
            has_match = true;
        }
        let (mut on_delete, mut on_update) = (None, None);
        while self.accept_kw("ON") {
            let slot = if self.accept_kw("DELETE") {
                &mut on_delete
            } else {
                self.expect_kw("UPDATE")?;
                &mut on_update
            };
            if slot.is_some() {
                return Err(self.err());
            }
            *slot = Some(self.ref_action()?);
        }
        Ok(ForeignKeyClause {
            name: None,
            index_name: None,
            columns: Vec::new(),
            parent,
            parent_columns,
            on_delete: on_delete.unwrap_or(RefAction::NoAction),
            on_update: on_update.unwrap_or(RefAction::NoAction),
            has_match,
        })
    }

    fn ref_action(&mut self) -> Result<RefAction, ParseError> {
        if self.accept_kw("RESTRICT") {
            Ok(RefAction::Restrict)
        } else if self.accept_kw("CASCADE") {
            Ok(RefAction::Cascade)
        } else if self.accept_kw("SET") {
            if self.accept_kw("NULL") {
                Ok(RefAction::SetNull)
            } else {
                self.expect_kw("DEFAULT")?;
                Ok(RefAction::SetDefault)
            }
        } else {
            self.expect_kw("NO")?;
            self.expect_kw("ACTION")?;
            Ok(RefAction::NoAction)
        }
    }

    fn column_def(&mut self, indexes: &mut Vec<IndexClause>) -> Result<ColumnDef, ParseError> {
        let name = self.ident()?;
        let ty = self.data_type()?;
        let mut def = ColumnDef {
            name,
            ty,
            not_null: false,
            default: None,
            auto_increment: false,
            primary_key: false,
        };
        loop {
            if self.accept_kw("NOT") {
                self.expect_kw("NULL")?;
                def.not_null = true;
            } else if self.accept_kw("NULL") {
                def.not_null = false;
            } else if self.accept_kw("DEFAULT") {
                self.nodes = 0;
                def.default = Some(self.additive()?);
            } else if self.accept_kw("AUTO_INCREMENT") {
                def.auto_increment = true;
            } else if self.accept_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                def.primary_key = true;
            } else if self.is_kw("REFERENCES") {
                self.references_tail()?;
            } else if self.accept_kw("UNIQUE") {
                self.accept_kw("KEY");
                indexes.push(IndexClause {
                    name: None,
                    unique: true,
                    columns: vec![def.name.clone()],
                });
            } else {
                return Ok(def);
            }
        }
    }

    /// Optional `(n)` display width; returns the number if present.
    fn opt_width(&mut self) -> Result<Option<u32>, ParseError> {
        if !self.accept_punct("(") {
            return Ok(None);
        }
        let n = self.width()?;
        self.expect_punct(")")?;
        Ok(Some(n))
    }

    fn width(&mut self) -> Result<u32, ParseError> {
        let n = match self.peek() {
            Tok::Number(s) => s.parse::<u32>().map_err(|_| self.err())?,
            _ => return Err(self.err()),
        };
        self.advance();
        Ok(n)
    }

    fn data_type(&mut self) -> Result<DataType, ParseError> {
        let word = match self.peek() {
            Tok::Word(w) => w.to_ascii_uppercase(),
            _ => return Err(self.err()),
        };
        let ty = match word.as_str() {
            "TINYINT" => {
                self.advance();
                return Ok(if self.opt_width()? == Some(1) {
                    DataType::Boolean
                } else {
                    DataType::TinyInt
                });
            }
            "BOOLEAN" | "BOOL" => DataType::Boolean,
            "INT" | "INTEGER" => {
                self.advance();
                self.opt_width()?;
                return Ok(DataType::Int);
            }
            "BIGINT" => {
                self.advance();
                self.opt_width()?;
                return Ok(DataType::BigInt);
            }
            "DOUBLE" | "REAL" | "FLOAT" => DataType::Double,
            "VARCHAR" => {
                self.advance();
                self.expect_punct("(")?;
                let n = self.width()?;
                self.expect_punct(")")?;
                return Ok(DataType::Varchar(n));
            }
            "TEXT" => DataType::Text,
            "DATE" => DataType::Date,
            "DATETIME" => DataType::DateTime,
            _ => return Err(self.err()),
        };
        self.advance();
        Ok(ty)
    }

    fn ident_list(&mut self) -> Result<Vec<String>, ParseError> {
        let mut v = vec![self.ident()?];
        while self.accept_punct(",") {
            v.push(self.ident()?);
        }
        Ok(v)
    }

    fn expr_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut v = vec![self.expr()?];
        while self.accept_punct(",") {
            v.push(self.expr()?);
        }
        Ok(v)
    }

    // ---- expressions (lowest to highest precedence) ----

    /// A top-level expression, with its own operator-node budget.
    fn root_expr(&mut self) -> Result<Expr, ParseError> {
        self.nodes = 0;
        self.expr()
    }

    fn expr(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.and_expr()?;
        while self.is_kw("OR") || self.is_punct("||") {
            self.grow()?;
            self.advance();
            left = bin(BinaryOp::Or, left, self.and_expr()?);
        }
        Ok(left)
    }

    fn and_expr(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.not_expr()?;
        while self.is_kw("AND") || self.is_punct("&&") {
            self.grow()?;
            self.advance();
            left = bin(BinaryOp::And, left, self.not_expr()?);
        }
        Ok(left)
    }

    fn not_expr(&mut self) -> Result<Expr, ParseError> {
        if self.accept_kw("NOT") {
            let exists = self.is_kw("EXISTS");
            self.enter()?;
            let inner = self.not_expr();
            self.depth -= 1;
            return Ok(match inner? {
                // `NOT EXISTS (...)` is one node; the NOT binds to the EXISTS only.
                Expr::Exists {
                    select,
                    negated: false,
                } if exists => Expr::Exists {
                    select,
                    negated: true,
                },
                inner => Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                },
            });
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Expr, ParseError> {
        let mut left = self.additive()?;
        loop {
            let op = match self.peek() {
                Tok::Punct("=") => Some(BinaryOp::Eq),
                Tok::Punct("<=>") => Some(BinaryOp::NullSafeEq),
                Tok::Punct("<>" | "!=") => Some(BinaryOp::NotEq),
                Tok::Punct("<") => Some(BinaryOp::Lt),
                Tok::Punct("<=") => Some(BinaryOp::LtEq),
                Tok::Punct(">") => Some(BinaryOp::Gt),
                Tok::Punct(">=") => Some(BinaryOp::GtEq),
                _ => None,
            };
            if let Some(op) = op {
                self.grow()?;
                self.advance();
                let quantifier = if op == BinaryOp::NullSafeEq || !self.is_punct_at(1, "(") {
                    None
                } else if self.is_kw("ALL") {
                    Some(Quantifier::All)
                } else if self.is_kw("ANY") || self.is_kw("SOME") {
                    Some(Quantifier::Any)
                } else {
                    None
                };
                if let Some(quantifier) = quantifier
                    && self.is_kw_at(2, "SELECT")
                {
                    self.advance();
                    let select = self.paren_select()?;
                    left = Expr::Quantified {
                        op,
                        quantifier,
                        expr: Box::new(left),
                        select,
                    };
                } else {
                    left = bin(op, left, self.additive()?);
                }
            } else if self.is_kw("IS") {
                self.grow()?;
                self.advance();
                let negated = self.accept_kw("NOT");
                let expr = Box::new(left);
                left = if self.accept_kw("NULL") {
                    Expr::IsNull { expr, negated }
                } else if self.accept_kw("TRUE") {
                    Expr::IsBool {
                        expr,
                        value: true,
                        negated,
                    }
                } else if self.accept_kw("FALSE") {
                    Expr::IsBool {
                        expr,
                        value: false,
                        negated,
                    }
                } else {
                    return Err(self.err());
                };
            } else {
                // `NOT` is only consumed here when followed by LIKE / IN / BETWEEN.
                let negated = self.is_kw("NOT");
                let k = usize::from(negated);
                if !(self.is_kw_at(k, "LIKE")
                    || self.is_kw_at(k, "IN")
                    || self.is_kw_at(k, "BETWEEN"))
                {
                    return Ok(left);
                }
                self.grow()?;
                if negated {
                    self.advance();
                }
                let expr = Box::new(left);
                if self.accept_kw("LIKE") {
                    let pattern = Box::new(self.additive()?);
                    left = Expr::Like {
                        expr,
                        pattern,
                        negated,
                    };
                } else if self.accept_kw("IN") {
                    if self.is_punct("(") && self.is_kw_at(1, "SELECT") {
                        let select = self.paren_select()?;
                        left = Expr::InSubquery {
                            expr,
                            select,
                            negated,
                        };
                        continue;
                    }
                    self.expect_punct("(")?;
                    self.enter()?;
                    let list = self.expr_list();
                    self.depth -= 1;
                    let list = list?;
                    self.expect_punct(")")?;
                    left = Expr::InList {
                        expr,
                        list,
                        negated,
                    };
                } else if self.accept_kw("BETWEEN") {
                    let low = Box::new(self.additive()?);
                    self.expect_kw("AND")?;
                    let high = Box::new(self.additive()?);
                    left = Expr::Between {
                        expr,
                        low,
                        high,
                        negated,
                    };
                } else {
                    return Err(self.err());
                }
            }
        }
    }

    /// `INTERVAL` may be the right operand of `+`/`-`, the left operand of
    /// `+`, or (standing alone) a function argument.
    fn additive(&mut self) -> Result<Expr, ParseError> {
        let bare_ok = std::mem::take(&mut self.interval_arg);
        let mut left = if self.interval_starts() {
            let iv = self.interval()?;
            if bare_ok && (self.is_punct(",") || self.is_punct(")")) {
                return Ok(iv);
            }
            if !self.is_punct("+") {
                return Err(self.err());
            }
            iv
        } else {
            self.multiplicative()?
        };
        loop {
            let op = if self.is_punct("+") {
                BinaryOp::Add
            } else if self.is_punct("-") {
                BinaryOp::Sub
            } else {
                return Ok(left);
            };
            self.grow()?;
            self.advance();
            left = if self.interval_starts() {
                // The sum ends with the unit, so it is complete: a `*`
                // after it applies to the whole of it, as in MySQL.
                let iv = self.interval()?;
                self.multiplicative_tail(bin(op, left, iv))?
            } else {
                bin(op, left, self.multiplicative()?)
            };
        }
    }

    fn interval_starts(&self) -> bool {
        self.is_kw("INTERVAL") && self.operand_at(1)
    }

    /// `INTERVAL value unit`; the current token is `INTERVAL`.
    fn interval(&mut self) -> Result<Expr, ParseError> {
        self.advance();
        self.enter()?;
        let value = self.expr();
        self.depth -= 1;
        let value = Box::new(value?);
        let unit = self.interval_unit()?;
        Ok(Expr::Interval { value, unit })
    }

    /// A unit of `INTERVAL` or `EXTRACT`. `MICROSECOND` and the compound
    /// units are valid MySQL that RustQL does not support (1235).
    fn interval_unit(&mut self) -> Result<IntervalUnit, ParseError> {
        let word = match self.peek() {
            Tok::Word(w) => w.to_ascii_uppercase(),
            _ => return Err(self.err()),
        };
        let unit = match word.as_str() {
            "SECOND" => IntervalUnit::Second,
            "MINUTE" => IntervalUnit::Minute,
            "HOUR" => IntervalUnit::Hour,
            "DAY" => IntervalUnit::Day,
            "WEEK" => IntervalUnit::Week,
            "MONTH" => IntervalUnit::Month,
            "QUARTER" => IntervalUnit::Quarter,
            "YEAR" => IntervalUnit::Year,
            other => {
                let feature = match other {
                    "MICROSECOND" => "INTERVAL unit MICROSECOND",
                    "SECOND_MICROSECOND" => "INTERVAL unit SECOND_MICROSECOND",
                    "MINUTE_MICROSECOND" => "INTERVAL unit MINUTE_MICROSECOND",
                    "MINUTE_SECOND" => "INTERVAL unit MINUTE_SECOND",
                    "HOUR_MICROSECOND" => "INTERVAL unit HOUR_MICROSECOND",
                    "HOUR_SECOND" => "INTERVAL unit HOUR_SECOND",
                    "HOUR_MINUTE" => "INTERVAL unit HOUR_MINUTE",
                    "DAY_MICROSECOND" => "INTERVAL unit DAY_MICROSECOND",
                    "DAY_SECOND" => "INTERVAL unit DAY_SECOND",
                    "DAY_MINUTE" => "INTERVAL unit DAY_MINUTE",
                    "DAY_HOUR" => "INTERVAL unit DAY_HOUR",
                    "YEAR_MONTH" => "INTERVAL unit YEAR_MONTH",
                    _ => return Err(self.err()),
                };
                let (line, col) = self.here();
                return Err(ParseError::unsupported(feature, line, col));
            }
        };
        self.advance();
        Ok(unit)
    }

    fn multiplicative(&mut self) -> Result<Expr, ParseError> {
        let left = self.unary()?;
        self.multiplicative_tail(left)
    }

    /// The `*`, `/`, `%`, `MOD` and `DIV` operations that follow `left`.
    fn multiplicative_tail(&mut self, mut left: Expr) -> Result<Expr, ParseError> {
        loop {
            let op = if self.is_punct("*") {
                BinaryOp::Mul
            } else if self.is_punct("/") {
                BinaryOp::Div
            } else if self.is_punct("%") || self.is_kw("MOD") {
                BinaryOp::Mod
            } else if self.is_kw("DIV") {
                BinaryOp::IntDiv
            } else {
                return Ok(left);
            };
            self.grow()?;
            self.advance();
            left = bin(op, left, self.unary()?);
        }
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        let op = if self.is_punct("-") {
            UnaryOp::Neg
        } else if self.is_punct("+") {
            UnaryOp::Plus
        } else {
            return self.primary();
        };
        self.advance();
        self.enter()?;
        let inner = self.unary();
        self.depth -= 1;
        Ok(Expr::Unary {
            op,
            expr: Box::new(inner?),
        })
    }

    /// `name(...)`: an aggregate, or any other function call. The current
    /// token is the name; the next is `(`.
    fn call(&mut self, name: &str) -> Result<Expr, ParseError> {
        let func = match name.to_ascii_uppercase().as_str() {
            "COUNT" => Some(AggFunc::Count),
            "SUM" => Some(AggFunc::Sum),
            "AVG" => Some(AggFunc::Avg),
            "MIN" => Some(AggFunc::Min),
            "MAX" => Some(AggFunc::Max),
            _ => None,
        };
        let special = name.to_ascii_uppercase();
        self.advance();
        self.advance();
        self.enter()?;
        let parsed = match (func, special.as_str()) {
            (Some(func), _) => self.aggregate_args(func),
            (None, "CAST") => self.cast_args(),
            (None, "CONVERT") => self.convert_args(),
            (None, "EXTRACT") => self.extract_args(),
            (None, "TRIM") => self.trim_args(),
            (None, "POSITION") => self.position_args(name),
            (None, "TIMESTAMPDIFF") => self.timestampdiff_args(name),
            (None, _) => self.function_args(name),
        };
        self.depth -= 1;
        let expr = parsed?;
        self.expect_punct(")")?;
        Ok(expr)
    }

    fn aggregate_args(&mut self, func: AggFunc) -> Result<Expr, ParseError> {
        if func == AggFunc::Count && self.is_punct("*") {
            self.advance();
            return Ok(Expr::Aggregate {
                func,
                distinct: false,
                arg: None,
            });
        }
        let distinct = self.accept_kw("DISTINCT");
        let arg = Box::new(self.expr()?);
        Ok(Expr::Aggregate {
            func,
            distinct,
            arg: Some(arg),
        })
    }

    /// Comma-separated arguments; `SUBSTRING`/`SUBSTR` also take
    /// `(s FROM p [FOR n])`.
    fn function_args(&mut self, name: &str) -> Result<Expr, ParseError> {
        let mut args = Vec::new();
        if !self.is_punct(")") {
            args.push(self.function_arg()?);
            let substring =
                name.eq_ignore_ascii_case("SUBSTRING") || name.eq_ignore_ascii_case("SUBSTR");
            if substring && self.accept_kw("FROM") {
                args.push(self.expr()?);
                if self.accept_kw("FOR") {
                    args.push(self.expr()?);
                }
            } else {
                while self.accept_punct(",") {
                    args.push(self.function_arg()?);
                }
            }
        }
        Ok(Expr::Function {
            name: name.to_string(),
            args,
        })
    }

    /// One function argument, which may be a bare `INTERVAL n unit`.
    fn function_arg(&mut self) -> Result<Expr, ParseError> {
        self.interval_arg = self.interval_starts();
        let arg = self.expr();
        self.interval_arg = false;
        arg
    }

    /// `CAST(expr AS type)`, after the `(`.
    fn cast_args(&mut self) -> Result<Expr, ParseError> {
        let expr = Box::new(self.expr()?);
        self.expect_kw("AS")?;
        let target = self.cast_type()?;
        Ok(Expr::Cast { expr, target })
    }

    /// `CONVERT(expr, type)`, after the `(`; `CONVERT(expr USING cs)` is 1235.
    fn convert_args(&mut self) -> Result<Expr, ParseError> {
        let expr = Box::new(self.expr()?);
        if self.is_kw("USING") {
            let (line, col) = self.here();
            return Err(ParseError::unsupported("CONVERT ... USING", line, col));
        }
        self.expect_punct(",")?;
        let target = self.cast_type()?;
        Ok(Expr::Cast { expr, target })
    }

    /// The target of `CAST`/`CONVERT`. Types RustQL lacks are 1235.
    fn cast_type(&mut self) -> Result<CastType, ParseError> {
        let word = match self.peek() {
            Tok::Word(w) => w.to_ascii_uppercase(),
            _ => return Err(self.err()),
        };
        let target = match word.as_str() {
            "SIGNED" => {
                self.advance();
                if !self.accept_kw("INTEGER") {
                    self.accept_kw("INT");
                }
                return Ok(CastType::Signed);
            }
            "CHAR" => {
                self.advance();
                return Ok(CastType::Char(self.opt_width()?));
            }
            "DATE" => CastType::Date,
            "DATETIME" => CastType::DateTime,
            "DOUBLE" | "FLOAT" | "REAL" => CastType::Double,
            other => {
                let feature = match other {
                    "DECIMAL" => "CAST to DECIMAL",
                    "UNSIGNED" => "CAST to UNSIGNED",
                    "TIME" => "CAST to TIME",
                    "BINARY" => "CAST to BINARY",
                    "JSON" => "CAST to JSON",
                    "YEAR" => "CAST to YEAR",
                    _ => return Err(self.err()),
                };
                let (line, col) = self.here();
                return Err(ParseError::unsupported(feature, line, col));
            }
        };
        self.advance();
        Ok(target)
    }

    /// `TIMESTAMPDIFF(unit, a, b)`, after the `(`: the unit becomes a first
    /// argument holding its name (lowercase), which `Display` prints bare.
    fn timestampdiff_args(&mut self, name: &str) -> Result<Expr, ParseError> {
        let unit = self.interval_unit()?;
        let mut args = vec![Expr::Literal(Literal::Str(unit.name().to_string()))];
        while self.accept_punct(",") {
            args.push(self.function_arg()?);
        }
        Ok(Expr::Function {
            name: name.to_string(),
            args,
        })
    }

    /// `EXTRACT(unit FROM expr)`, after the `(`.
    fn extract_args(&mut self) -> Result<Expr, ParseError> {
        let unit = self.interval_unit()?;
        self.expect_kw("FROM")?;
        let expr = Box::new(self.expr()?);
        Ok(Expr::Extract { unit, expr })
    }

    /// `TRIM([BOTH | LEADING | TRAILING] [remove] FROM expr)` or
    /// `TRIM(expr)`, after the `(`.
    fn trim_args(&mut self) -> Result<Expr, ParseError> {
        // `TRIM(both)` trims a column named `both`.
        let mode = if self.is_punct_at(1, ")") {
            None
        } else if self.accept_kw("BOTH") {
            Some(TrimMode::Both)
        } else if self.accept_kw("LEADING") {
            Some(TrimMode::Leading)
        } else if self.accept_kw("TRAILING") {
            Some(TrimMode::Trailing)
        } else {
            None
        };
        let (mode, remove) = match mode {
            Some(mode) if self.accept_kw("FROM") => (mode, None),
            Some(mode) => {
                let remove = self.expr()?;
                self.expect_kw("FROM")?;
                (mode, Some(remove))
            }
            None => {
                let first = self.expr()?;
                if !self.accept_kw("FROM") {
                    return Ok(Expr::Trim {
                        mode: TrimMode::Both,
                        remove: None,
                        expr: Box::new(first),
                    });
                }
                (TrimMode::Both, Some(first))
            }
        };
        let expr = Box::new(self.expr()?);
        Ok(Expr::Trim {
            mode,
            remove: remove.map(Box::new),
            expr,
        })
    }

    /// `POSITION(needle IN haystack)`, after the `(`. The needle is parsed
    /// below `IN` so the keyword is not taken as the `IN` predicate.
    fn position_args(&mut self, name: &str) -> Result<Expr, ParseError> {
        let needle = self.additive()?;
        self.expect_kw("IN")?;
        let haystack = self.expr()?;
        Ok(Expr::Function {
            name: name.to_string(),
            args: vec![needle, haystack],
        })
    }

    /// `CASE [operand] WHEN .. THEN .. [ELSE ..] END`; the current token is `CASE`.
    fn case_expr(&mut self) -> Result<Expr, ParseError> {
        self.advance();
        self.enter()?;
        let parsed = self.case_body();
        self.depth -= 1;
        parsed
    }

    fn case_body(&mut self) -> Result<Expr, ParseError> {
        let operand = if self.is_kw("WHEN") {
            None
        } else {
            Some(Box::new(self.expr()?))
        };
        let mut whens = Vec::new();
        while self.accept_kw("WHEN") {
            let when = self.expr()?;
            self.expect_kw("THEN")?;
            whens.push((when, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.err());
        }
        let else_ = if self.accept_kw("ELSE") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        self.expect_kw("END")?;
        Ok(Expr::Case {
            operand,
            whens,
            else_,
        })
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        match self.peek().clone() {
            Tok::Number(s) => {
                let lit = number_literal(&s).ok_or_else(|| self.err())?;
                self.advance();
                Ok(Expr::Literal(lit))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Literal(Literal::Str(s)))
            }
            Tok::Punct("(") if self.is_kw_at(1, "SELECT") => {
                self.paren_select().map(Expr::Subquery)
            }
            Tok::Punct("(") => {
                self.advance();
                self.enter()?;
                let inner = self.expr();
                self.depth -= 1;
                let inner = inner?;
                self.expect_punct(")")?;
                Ok(inner)
            }
            Tok::SysVar(s) => {
                let (scope, name) = sysvar_parts(&s).ok_or_else(|| self.err())?;
                self.advance();
                Ok(Expr::SysVar { scope, name })
            }
            Tok::Word(w) if w.eq_ignore_ascii_case("NULL") => {
                self.advance();
                Ok(Expr::Literal(Literal::Null))
            }
            Tok::Word(w) if w.eq_ignore_ascii_case("TRUE") => {
                self.advance();
                Ok(Expr::Literal(Literal::Bool(true)))
            }
            Tok::Word(w) if w.eq_ignore_ascii_case("FALSE") => {
                self.advance();
                Ok(Expr::Literal(Literal::Bool(false)))
            }
            Tok::Word(w)
                if w.eq_ignore_ascii_case("EXISTS")
                    && self.is_punct_at(1, "(")
                    && self.is_kw_at(2, "SELECT") =>
            {
                self.advance();
                let select = self.paren_select()?;
                Ok(Expr::Exists {
                    select,
                    negated: false,
                })
            }
            Tok::Word(w) if w.eq_ignore_ascii_case("CASE") && self.operand_at(1) => {
                self.case_expr()
            }
            // Typed literals: `DATE '...'` and `TIMESTAMP '...'`.
            Tok::Word(w)
                if (w.eq_ignore_ascii_case("DATE") || w.eq_ignore_ascii_case("TIMESTAMP"))
                    && matches!(self.peek_at(1), Tok::Str(_)) =>
            {
                self.advance();
                let Tok::Str(text) = self.peek().clone() else {
                    return Err(self.err());
                };
                self.advance();
                let target = if w.eq_ignore_ascii_case("DATE") {
                    CastType::Date
                } else {
                    CastType::DateTime
                };
                Ok(Expr::Cast {
                    expr: Box::new(Expr::Literal(Literal::Str(text))),
                    target,
                })
            }
            Tok::Word(w) if is_niladic_keyword(&w) && !self.is_punct_at(1, "(") => {
                self.advance();
                Ok(Expr::Function {
                    name: w,
                    args: Vec::new(),
                })
            }
            Tok::Word(w)
                if (!is_reserved(&w) || is_reserved_function(&w))
                    && matches!(self.peek_at(1), Tok::Punct("(")) =>
            {
                self.call(&w)
            }
            Tok::Word(_) | Tok::QuotedIdent(_) => {
                let first = self.ident()?;
                if self.accept_punct(".") {
                    let second = self.ident()?;
                    if self.accept_punct(".") {
                        let name = self.ident()?;
                        return Ok(Expr::Column {
                            db: Some(first),
                            table: Some(second),
                            name,
                        });
                    }
                    Ok(Expr::Column {
                        db: None,
                        table: Some(first),
                        name: second,
                    })
                } else {
                    Ok(Expr::Column {
                        db: None,
                        table: None,
                        name: first,
                    })
                }
            }
            _ => Err(self.err()),
        }
    }
}

/// Splits the text after `@@` into scope and lowercased name:
/// `session.x` / `local.x` / `x` are session, `global.x` is global.
/// `None` (a syntax error) when the name is empty, as in `@@session.`.
fn sysvar_parts(text: &str) -> Option<(VarScope, String)> {
    let (scope, name) = match text.split_once('.') {
        Some((scope, name)) if scope.eq_ignore_ascii_case("GLOBAL") => (VarScope::Global, name),
        Some((scope, name))
            if scope.eq_ignore_ascii_case("SESSION") || scope.eq_ignore_ascii_case("LOCAL") =>
        {
            (VarScope::Session, name)
        }
        _ => (VarScope::Session, text),
    };
    (!name.is_empty()).then(|| (scope, name.to_ascii_lowercase()))
}

/// Numbers with `.` or an exponent are doubles; integers that overflow i64 become doubles.
fn number_literal(s: &str) -> Option<Literal> {
    if !s.contains(['.', 'e', 'E'])
        && let Ok(i) = s.parse::<i64>()
    {
        return Some(Literal::Int(i));
    }
    s.parse::<f64>().ok().map(Literal::Double)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> Expr {
        Expr::Literal(Literal::Int(i))
    }
    fn col(n: &str) -> Expr {
        Expr::Column {
            db: None,
            table: None,
            name: n.into(),
        }
    }
    fn s(v: &str) -> Expr {
        Expr::Literal(Literal::Str(v.into()))
    }
    fn b(op: BinaryOp, l: Expr, r: Expr) -> Expr {
        bin(op, l, r)
    }
    fn un(op: UnaryOp, e: Expr) -> Expr {
        Expr::Unary {
            op,
            expr: Box::new(e),
        }
    }

    /// Parses `SELECT <expr>` and returns the single expression.
    fn expr_of(sql: &str) -> Expr {
        match parse(&format!("SELECT {sql}")).unwrap().remove(0) {
            Statement::Select(mut sel) => match sel.items.remove(0) {
                SelectItem::Expr { expr, .. } => expr,
                other => panic!("not an expr item: {other:?}"),
            },
            other => panic!("not a select: {other:?}"),
        }
    }

    fn tref(name: &str, alias: Option<&str>) -> TableRef {
        TableRef {
            source: TableSource::Named(name.into()),
            alias: alias.map(Into::into),
        }
    }

    fn from_t() -> TableWithJoins {
        TableWithJoins {
            base: tref("t", None),
            joins: vec![],
        }
    }

    fn select_of(sql: &str) -> Select {
        match parse(sql).unwrap().remove(0) {
            Statement::Select(s) => s,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn select_full_clauses() {
        let sel = select_of(
            "SELECT DISTINCT a, COUNT(*) AS n FROM t WHERE a > 1 GROUP BY a HAVING n > 2 \
             ORDER BY n DESC, a LIMIT 5 OFFSET 2",
        );
        assert!(sel.distinct);
        assert_eq!(sel.group_by, vec![col("a")]);
        assert_eq!(sel.having, Some(b(BinaryOp::Gt, col("n"), int(2))));
        assert_eq!(
            sel.order_by,
            vec![
                OrderItem {
                    expr: col("n"),
                    desc: true
                },
                OrderItem {
                    expr: col("a"),
                    desc: false
                }
            ]
        );
        assert_eq!(sel.limit, Some(5));
        assert_eq!(sel.offset, Some(2));
    }

    #[test]
    fn locking_clauses() {
        use LockStrength::{Share, Update};
        use LockWaitPolicy::{NoWait, SkipLocked, Wait};
        for (sql, mode, wait) in [
            ("SELECT a FROM t WHERE a = 1 FOR UPDATE", Update, Wait),
            ("SELECT a FROM t FOR UPDATE", Update, Wait),
            ("SELECT a FROM t for share nowait", Share, NoWait),
            ("SELECT a FROM t FOR SHARE NOWAIT", Share, NoWait),
            ("SELECT a FROM t FOR UPDATE NOWAIT", Update, NoWait),
            ("SELECT a FROM t LOCK IN SHARE MODE", Share, Wait),
            (
                "SELECT a FROM t ORDER BY a LIMIT 1 FOR UPDATE SKIP LOCKED",
                Update,
                SkipLocked,
            ),
            ("SELECT 1 FOR SHARE SKIP LOCKED", Share, SkipLocked),
        ] {
            let sel = select_of(sql);
            assert_eq!(sel.lock, Some(LockClause { mode, wait }), "{sql}");
        }
        assert_eq!(select_of("SELECT a FROM t LIMIT 1").lock, None);
        // The display form parses back to the same clause.
        for sql in [
            "SELECT 1 FOR UPDATE",
            "SELECT 1 FOR SHARE NOWAIT",
            "SELECT 1 FOR UPDATE SKIP LOCKED",
        ] {
            let lock = select_of(sql).lock.unwrap();
            assert_eq!(lock.to_string(), sql.strip_prefix("SELECT 1 ").unwrap());
            assert_eq!(select_of(&format!("SELECT 1 {lock}")).lock, Some(lock));
        }
        assert_eq!(
            select_of("SELECT 1 LOCK IN SHARE MODE")
                .lock
                .unwrap()
                .to_string(),
            "FOR SHARE"
        );
        let sel = select_of("SELECT a FROM t x FOR UPDATE");
        assert_eq!(sel.from[0].base.alias.as_deref(), Some("x"));
    }

    #[test]
    fn locking_clause_errors() {
        for sql in [
            "SELECT a FROM t LOCK IN SHARE MODE NOWAIT",
            "SELECT a FROM t FOR",
            "SELECT a FROM t FOR DELETE",
            "SELECT a FROM t FOR UPDATE SKIP",
            "SELECT a FROM t FOR UPDATE NOWAIT SKIP LOCKED",
            "SELECT a FROM t LOCK IN SHARE",
        ] {
            let e = parse(sql).unwrap_err();
            assert!(e.code.is_none() && e.unsupported.is_none(), "{sql}: {e:?}");
        }
        let e = parse("SELECT a FROM t FOR UPDATE OF t").unwrap_err();
        assert_eq!(e.unsupported, Some("FOR UPDATE/SHARE OF"));
    }

    #[test]
    fn limit_comma_form() {
        let sel = select_of("SELECT a FROM t LIMIT 3, 10");
        assert_eq!(sel.offset, Some(3));
        assert_eq!(sel.limit, Some(10));
    }

    #[test]
    fn joins_and_aliases() {
        let sel = select_of(
            "SELECT * FROM a x JOIN b AS y ON x.id = y.aid LEFT OUTER JOIN c ON c.k = y.k, d \
             CROSS JOIN e",
        );
        assert_eq!(sel.from.len(), 2);
        let c0 = &sel.from[0];
        assert_eq!(c0.base, tref("a", Some("x")));
        assert_eq!(c0.joins.len(), 2);
        assert_eq!(c0.joins[0].kind, JoinKind::Inner);
        assert_eq!(c0.joins[0].table, tref("b", Some("y")));
        assert!(c0.joins[0].on.is_some());
        assert_eq!(c0.joins[1].kind, JoinKind::Left);
        assert_eq!(c0.joins[1].table, tref("c", None));
        assert!(c0.joins[1].on.is_some());
        let c1 = &sel.from[1];
        assert_eq!(c1.base, tref("d", None));
        assert_eq!(
            c1.joins,
            vec![Join {
                kind: JoinKind::Cross,
                table: tref("e", None),
                on: None
            }]
        );
    }

    #[test]
    fn join_errors() {
        for sql in [
            "SELECT * FROM a JOIN b",
            "SELECT * FROM a CROSS JOIN b ON 1",
            "SELECT a FROM t LIMIT -1",
            "SELECT a FROM t LIMIT 1.5",
            "SELECT SUM(*) FROM t",
            "SELECT a FROM t order",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn offset_is_not_reserved() {
        let sel = select_of("SELECT offset FROM tz offset LIMIT 2 OFFSET 1");
        assert_eq!(sel.from[0].base, tref("tz", Some("offset")));
        assert_eq!((sel.limit, sel.offset), (Some(2), Some(1)));
        assert!(parse("CREATE TABLE tz (name TEXT, offset INT)").is_ok());
    }

    #[test]
    fn unsupported_joins() {
        for (sql, feature) in [
            ("SELECT * FROM a RIGHT JOIN b ON 1", "RIGHT JOIN"),
            ("SELECT * FROM a right outer join b ON 1", "RIGHT JOIN"),
            ("SELECT * FROM a NATURAL JOIN b", "NATURAL JOIN"),
            ("SELECT * FROM a NATURAL INNER JOIN b", "NATURAL JOIN"),
            ("SELECT * FROM a NATURAL LEFT OUTER JOIN b", "NATURAL JOIN"),
            ("SELECT * FROM a NATURAL RIGHT JOIN b", "NATURAL JOIN"),
            ("SELECT * FROM a JOIN b USING (x)", "JOIN ... USING"),
            (
                "SELECT * FROM a x LEFT JOIN b y USING (p, q)",
                "JOIN ... USING",
            ),
        ] {
            let e = parse(sql).unwrap_err();
            assert_eq!(e.unsupported, Some(feature), "{sql}");
            assert_eq!(
                e.message,
                format!("This version of RustQL doesn't yet support '{feature}'")
            );
        }
        // Malformed forms and bare keywords as aliases stay syntax errors.
        for sql in [
            "SELECT * FROM a RIGHT b",
            "SELECT * FROM a NATURAL OUTER JOIN b",
            "SELECT * FROM a NATURAL INNER OUTER JOIN b",
            "SELECT * FROM a JOIN b USING x",
            "SELECT * FROM a JOIN b USING ()",
            "SELECT * FROM a right",
            "SELECT * FROM a natural",
            "SELECT * FROM a using",
        ] {
            assert_eq!(parse(sql).unwrap_err().unsupported, None, "{sql}");
        }
        // FULL stays an ordinary identifier.
        assert!(parse("SELECT * FROM a full").is_ok());
    }

    #[test]
    fn aggregates_and_functions() {
        let agg = |func, distinct, arg: Option<Expr>| Expr::Aggregate {
            func,
            distinct,
            arg: arg.map(Box::new),
        };
        assert_eq!(expr_of("COUNT(*)"), agg(AggFunc::Count, false, None));
        assert_eq!(
            expr_of("count(DISTINCT x)"),
            agg(AggFunc::Count, true, Some(col("x")))
        );
        assert_eq!(
            expr_of("max(a+1)"),
            agg(
                AggFunc::Max,
                false,
                Some(b(BinaryOp::Add, col("a"), int(1)))
            )
        );
        assert_eq!(
            expr_of("foo(1, b)"),
            Expr::Function {
                name: "foo".into(),
                args: vec![int(1), col("b")]
            }
        );
        assert!(parse("SELECT COUNT(DISTINCT *)").is_err());
    }

    #[test]
    fn explain_select() {
        assert!(matches!(
            parse("EXPLAIN SELECT 1").unwrap().remove(0),
            Statement::Explain { analyze: false, .. }
        ));
        assert!(matches!(
            parse("EXPLAIN ANALYZE SELECT 1").unwrap().remove(0),
            Statement::Explain { analyze: true, .. }
        ));
        assert!(parse("EXPLAIN DELETE FROM t").is_err());
    }

    fn analyze_of(sql: &str) -> Analyze {
        match parse(sql).unwrap().remove(0) {
            Statement::Analyze(a) => a,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn analyze_forms() {
        let a = analyze_of("ANALYZE TABLE t");
        assert_eq!((a.tables, a.histogram), (vec![TableName::bare("t")], None));
        assert_eq!(
            analyze_of("ANALYZE TABLE a, b").tables,
            [TableName::bare("a"), TableName::bare("b")]
        );
        assert_eq!(
            analyze_of("ANALYZE LOCAL TABLE t").tables,
            [TableName::bare("t")]
        );
        assert_eq!(
            analyze_of("analyze no_write_to_binlog table t").tables,
            [TableName::bare("t")]
        );
        assert_eq!(
            analyze_of("ANALYZE TABLE t UPDATE HISTOGRAM ON c1, c2 WITH 16 BUCKETS").histogram,
            Some(HistogramOp::Update {
                columns: vec!["c1".into(), "c2".into()],
                buckets: Some(16)
            })
        );
        assert_eq!(
            analyze_of("ANALYZE TABLE t UPDATE HISTOGRAM ON c").histogram,
            Some(HistogramOp::Update {
                columns: vec!["c".into()],
                buckets: None
            })
        );
        assert_eq!(
            analyze_of("ANALYZE TABLE t DROP HISTOGRAM ON c").histogram,
            Some(HistogramOp::Drop {
                columns: vec!["c".into()]
            })
        );
        for bad in [
            "ANALYZE TABLE a, b DROP HISTOGRAM ON c",
            "ANALYZE TABLE a, b UPDATE HISTOGRAM ON c",
            "ANALYZE TABLE t UPDATE HISTOGRAM ON c WITH x BUCKETS",
            "ANALYZE TABLE t UPDATE HISTOGRAM ON c WITH 4",
            "ANALYZE TABLE t UPDATE HISTOGRAM",
            "ANALYZE t",
            "ANALYZE TABLE",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(
                e.message
                    .starts_with("You have an error in your SQL syntax"),
                "{bad}: {}",
                e.message
            );
        }
    }

    #[test]
    fn analyze_display_round_trips() {
        for sql in [
            "ANALYZE TABLE `t`",
            "ANALYZE TABLE `a`, `b`",
            "ANALYZE TABLE `t` UPDATE HISTOGRAM ON `c1`, `c2` WITH 16 BUCKETS",
            "ANALYZE TABLE `t` UPDATE HISTOGRAM ON `c`",
            "ANALYZE TABLE `t` DROP HISTOGRAM ON `c`",
        ] {
            let a = analyze_of(sql);
            assert_eq!(a.to_string(), sql);
            assert_eq!(analyze_of(&a.to_string()), a);
        }
    }

    #[test]
    fn analyze_words_stay_identifiers() {
        parse("CREATE TABLE t (analyze INT, histogram INT, buckets INT)").unwrap();
        parse("SELECT analyze, histogram, buckets FROM t").unwrap();
    }

    #[test]
    fn keywords_quoted_still_identifiers() {
        let sel = select_of("SELECT `order`, `limit` FROM `group`");
        assert_eq!(sel.items.len(), 2);
        assert_eq!(
            sel.from,
            vec![TableWithJoins {
                base: tref("group", None),
                joins: vec![]
            }]
        );
        assert!(parse("SELECT a limit FROM t").is_err());
    }

    #[test]
    fn precedence() {
        use BinaryOp::*;
        let expected = b(
            Or,
            b(
                And,
                b(Eq, b(Add, int(1), b(Mul, int(2), int(3))), int(7)),
                un(UnaryOp::Not, col("a")),
            ),
            col("b"),
        );
        assert_eq!(expr_of("1 + 2 * 3 = 7 AND NOT a OR b"), expected);
        assert_eq!(expr_of("1 + 2 * 3 = 7 && NOT a || b"), expected);
    }

    #[test]
    fn not_is_below_comparison() {
        assert_eq!(
            expr_of("NOT a = b"),
            un(UnaryOp::Not, b(BinaryOp::Eq, col("a"), col("b")))
        );
    }

    #[test]
    fn unary_minus_binds_tighter() {
        assert_eq!(
            expr_of("-2 * 3"),
            b(BinaryOp::Mul, un(UnaryOp::Neg, int(2)), int(3))
        );
    }

    #[test]
    fn predicates() {
        let a = || Box::new(col("a"));
        assert_eq!(
            expr_of("a IS NOT NULL"),
            Expr::IsNull {
                expr: a(),
                negated: true
            }
        );
        assert_eq!(
            expr_of("a IS FALSE"),
            Expr::IsBool {
                expr: a(),
                value: false,
                negated: false
            }
        );
        assert_eq!(
            expr_of("a NOT LIKE 'x%'"),
            Expr::Like {
                expr: a(),
                pattern: Box::new(s("x%")),
                negated: true
            }
        );
        assert_eq!(
            expr_of("a NOT IN (1, 2)"),
            Expr::InList {
                expr: a(),
                list: vec![int(1), int(2)],
                negated: true
            }
        );
        assert_eq!(
            expr_of("a NOT BETWEEN 1 AND 5 AND b"),
            b(
                BinaryOp::And,
                Expr::Between {
                    expr: a(),
                    low: Box::new(int(1)),
                    high: Box::new(int(5)),
                    negated: true
                },
                col("b")
            )
        );
    }

    #[test]
    fn create_table_full() {
        let got = parse(
            "CREATE TABLE IF NOT EXISTS `Users` (id INT(11) NOT NULL AUTO_INCREMENT, \
             name VARCHAR(20) DEFAULT 'x', ok BOOLEAN, PRIMARY KEY (id))",
        )
        .unwrap();
        let def = |name: &str, ty| ColumnDef {
            name: name.into(),
            ty,
            not_null: false,
            default: None,
            auto_increment: false,
            primary_key: false,
        };
        let expected = Statement::CreateTable(CreateTable {
            name: "Users".into(),
            if_not_exists: true,
            columns: vec![
                ColumnDef {
                    not_null: true,
                    auto_increment: true,
                    ..def("id", DataType::Int)
                },
                ColumnDef {
                    default: Some(s("x")),
                    ..def("name", DataType::Varchar(20))
                },
                def("ok", DataType::Boolean),
            ],
            primary_keys: vec![vec!["id".into()]],
            indexes: vec![],
            foreign_keys: vec![],
        });
        assert_eq!(got, vec![expected]);
    }

    #[test]
    fn column_constraints_any_order() {
        let got =
            parse("CREATE TABLE t (a TINYINT(1) PRIMARY KEY NOT NULL DEFAULT -1 NULL)").unwrap();
        let Statement::CreateTable(ct) = &got[0] else {
            panic!()
        };
        let c = &ct.columns[0];
        assert_eq!(c.ty, DataType::Boolean);
        assert!(c.primary_key && !c.not_null);
        assert_eq!(c.default, Some(un(UnaryOp::Neg, int(1))));
    }

    #[test]
    fn every_table_primary_key_clause_is_kept() {
        let got =
            parse("CREATE TABLE t (a INT, b INT, PRIMARY KEY (a), PRIMARY KEY (b, a))").unwrap();
        let Statement::CreateTable(ct) = &got[0] else {
            panic!()
        };
        assert_eq!(
            ct.primary_keys,
            vec![
                vec!["a".to_string()],
                vec!["b".to_string(), "a".to_string()]
            ]
        );
    }

    fn idx(name: Option<&str>, unique: bool, cols: &[&str]) -> IndexClause {
        IndexClause {
            name: name.map(String::from),
            unique,
            columns: cols.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn create_index_forms() {
        let got = parse("CREATE UNIQUE INDEX ux ON t (a, b); CREATE INDEX i ON t (a)").unwrap();
        assert_eq!(
            got,
            vec![
                Statement::CreateIndex(CreateIndex {
                    name: "ux".into(),
                    table: "t".into(),
                    unique: true,
                    columns: vec!["a".into(), "b".into()],
                }),
                Statement::CreateIndex(CreateIndex {
                    name: "i".into(),
                    table: "t".into(),
                    unique: false,
                    columns: vec!["a".into()],
                }),
            ]
        );
    }

    #[test]
    fn drop_index() {
        assert_eq!(
            parse("DROP INDEX i ON t").unwrap(),
            vec![Statement::DropIndex {
                name: "i".into(),
                table: "t".into()
            }]
        );
    }

    #[test]
    fn show_index_forms() {
        for sql in ["SHOW INDEX FROM t", "SHOW KEYS IN t", "SHOW INDEXES FROM t"] {
            assert_eq!(parse(sql).unwrap(), vec![Statement::ShowIndex("t".into())]);
        }
        assert!(parse("SHOW INDEX t").is_err());
    }

    #[test]
    fn create_table_index_clauses_in_source_order() {
        let got =
            parse("CREATE TABLE t (a INT UNIQUE, b INT, INDEX ib (b), UNIQUE KEY (a, b), KEY (b))")
                .unwrap();
        let Statement::CreateTable(ct) = &got[0] else {
            panic!()
        };
        assert_eq!(
            ct.indexes,
            vec![
                idx(None, true, &["a"]),
                idx(Some("ib"), false, &["b"]),
                idx(None, true, &["a", "b"]),
                idx(None, false, &["b"]),
            ]
        );
    }

    #[test]
    fn index_errors() {
        assert!(parse("CREATE INDEX ON t (a)").is_err());
        assert!(parse("CREATE INDEX i ON t ()").is_err());
        assert!(parse("CREATE INDEX i t (a)").is_err());
    }

    #[test]
    fn index_is_reserved() {
        assert!(parse("CREATE TABLE t (index INT)").is_err());
        assert!(parse("CREATE TABLE t (`index` INT)").is_ok());
    }

    #[test]
    fn insert_multi_row() {
        let got = parse("INSERT INTO t (a, b) VALUES (1, 'x'), (2, NULL)").unwrap();
        assert_eq!(
            got,
            vec![Statement::Insert(Insert {
                table: "t".into(),
                columns: Some(vec!["a".into(), "b".into()]),
                source: InsertSource::Values(vec![
                    vec![int(1), s("x")],
                    vec![int(2), Expr::Literal(Literal::Null)]
                ]),
            })]
        );
    }

    #[test]
    fn select_forms() {
        let sel = |sql: &str| match parse(sql).unwrap().remove(0) {
            Statement::Select(s) => s,
            other => panic!("{other:?}"),
        };
        let st = sel("SELECT * FROM t");
        assert_eq!(
            st.items,
            vec![SelectItem::Wildcard {
                db: None,
                table: None
            }]
        );
        assert_eq!(st.from, vec![from_t()]);

        let st = sel("SELECT t.*, a AS x, b y FROM t WHERE a > 1");
        assert_eq!(
            st.items,
            vec![
                SelectItem::Wildcard {
                    db: None,
                    table: Some("t".into())
                },
                SelectItem::Expr {
                    expr: col("a"),
                    alias: Some("x".into()),
                    text: "a".into()
                },
                SelectItem::Expr {
                    expr: col("b"),
                    alias: Some("y".into()),
                    text: "b".into()
                },
            ]
        );
        assert_eq!(st.selection, Some(b(BinaryOp::Gt, col("a"), int(1))));

        let st = sel("SELECT 1+1");
        assert!(st.from.is_empty());
        assert_eq!(
            st.items,
            vec![SelectItem::Expr {
                expr: b(BinaryOp::Add, int(1), int(1)),
                alias: None,
                text: "1+1".into()
            }]
        );
        // FROM is not mistaken for an alias; a trailing comment is not part of the text.
        let st = sel("SELECT a /* c */ FROM t");
        assert_eq!(st.from, vec![from_t()]);
        assert!(matches!(&st.items[0], SelectItem::Expr { alias: None, text, .. } if text == "a"));
    }

    #[test]
    fn update_delete_show_describe() {
        let got = parse(
            "UPDATE t SET a = 1, b = a + 1 WHERE c; DELETE FROM t WHERE a = 1; DELETE FROM u; \
             SHOW TABLES; DESCRIBE t; DESC u; DROP TABLE IF EXISTS a, b",
        )
        .unwrap();
        assert_eq!(
            got[0],
            Statement::Update(Update {
                table: "t".into(),
                assignments: vec![
                    ("a".into(), int(1)),
                    ("b".into(), b(BinaryOp::Add, col("a"), int(1)))
                ],
                selection: Some(col("c")),
            })
        );
        assert_eq!(
            got[1],
            Statement::Delete(Delete {
                table: "t".into(),
                selection: Some(b(BinaryOp::Eq, col("a"), int(1)))
            })
        );
        assert_eq!(
            got[2],
            Statement::Delete(Delete {
                table: "u".into(),
                selection: None
            })
        );
        assert_eq!(got[3], Statement::ShowTables { from: None });
        assert_eq!(got[4], Statement::Describe("t".into()));
        assert_eq!(got[5], Statement::Describe("u".into()));
        assert_eq!(
            got[6],
            Statement::DropTable {
                names: vec!["a".into(), "b".into()],
                if_exists: true
            }
        );
    }

    #[test]
    fn transaction_statements() {
        let got = parse(
            "BEGIN; begin work; START TRANSACTION; COMMIT; Commit Work; ROLLBACK; rollback work",
        )
        .unwrap();
        assert_eq!(
            got,
            [
                Statement::Begin,
                Statement::Begin,
                Statement::Begin,
                Statement::Commit,
                Statement::Commit,
                Statement::Rollback,
                Statement::Rollback,
            ]
        );
        for sql in [
            "START",
            "START WORK",
            "BEGIN TRANSACTION",
            "COMMIT TRANSACTION",
            "ROLLBACK TO x",
            "BEGIN 1",
        ] {
            let e = parse(sql).unwrap_err();
            assert_eq!((e.code, e.unsupported), (None, None), "{sql}");
        }
    }

    #[test]
    fn set_isolation() {
        let levels = [
            ("READ UNCOMMITTED", IsolationLevel::ReadUncommitted),
            ("READ COMMITTED", IsolationLevel::ReadCommitted),
            ("REPEATABLE READ", IsolationLevel::RepeatableRead),
            ("SERIALIZABLE", IsolationLevel::Serializable),
        ];
        for (text, level) in levels {
            for (prefix, scope) in [
                ("SET SESSION", IsolationScope::Session),
                ("SET", IsolationScope::Next),
            ] {
                let sql = format!("{prefix} TRANSACTION ISOLATION LEVEL {text}");
                assert_eq!(
                    parse(&sql).unwrap(),
                    [Statement::SetIsolation { scope, level }],
                    "{sql}"
                );
                let lower = sql.to_lowercase();
                assert!(parse(&lower).is_ok(), "{lower}");
            }
        }
        for sql in [
            "SET TRANSACTION ISOLATION LEVEL READ",
            "SET TRANSACTION ISOLATION LEVEL",
            "SET TRANSACTION ISOLATION READ COMMITTED",
            "SET SESSION ISOLATION LEVEL READ COMMITTED",
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE",
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED x",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn set_autocommit() {
        for (sql, on) in [
            ("SET autocommit = 0", false),
            ("SET AUTOCOMMIT = 1", true),
            ("set AutoCommit = on", true),
            ("SET autocommit = OFF", false),
            ("SET autocommit=0", false),
        ] {
            assert_eq!(parse(sql).unwrap(), [Statement::SetAutocommit(on)], "{sql}");
        }
        for sql in ["SET autocommit", "SET autocommit = ", "SET = 1", "SET"] {
            let e = parse(sql).unwrap_err();
            assert_eq!(e.code, None, "{sql}");
        }
        let e = parse("SET autocommit = 2").unwrap_err();
        assert_eq!(e.code, Some(1231));
        assert_eq!(
            e.message,
            "Variable 'autocommit' can't be set to the value of '2'"
        );
        let e = parse("SET autocommit = maybe").unwrap_err();
        assert_eq!(e.code, Some(1231));
        assert_eq!(
            e.message,
            "Variable 'autocommit' can't be set to the value of 'maybe'"
        );
        // Other names are assignments now; the engine refuses unknown ones (1193).
        assert!(matches!(
            parse("SET names = 1").unwrap().as_slice(),
            [Statement::SetVariables(a)] if a[0].name == "names"
        ));
        assert!(matches!(
            parse("SET `Foo` = 'x'").unwrap().as_slice(),
            [Statement::SetVariables(a)] if a[0].name == "foo"
        ));
    }

    fn first_of(sql: &str) -> Statement {
        parse(sql).unwrap().remove(0)
    }

    #[test]
    fn account_statements_parse() {
        let ana = |h: &str| Account {
            user: "ana".into(),
            host: h.into(),
        };
        assert_eq!(
            first_of("CREATE USER ana"),
            Statement::CreateUser {
                account: ana("%"),
                password: None,
                if_not_exists: false
            }
        );
        assert_eq!(
            first_of("create user if not exists 'ana'@'localhost' identified by 'pw'"),
            Statement::CreateUser {
                account: ana("localhost"),
                password: Some("pw".into()),
                if_not_exists: true
            }
        );
        assert_eq!(
            first_of("DROP USER IF EXISTS `ana`@`%`"),
            Statement::DropUser {
                account: ana("%"),
                if_exists: true
            }
        );
        assert_eq!(
            first_of("ALTER USER ana IDENTIFIED BY 'x'"),
            Statement::AlterUserPassword {
                account: ana("%"),
                password: "x".into()
            }
        );
        assert_eq!(
            first_of("RENAME USER ana TO 'bo'@'localhost'"),
            Statement::RenameUser {
                from: ana("%"),
                to: Account {
                    user: "bo".into(),
                    host: "localhost".into()
                }
            }
        );
        assert_eq!(
            first_of("SET PASSWORD = 'x'"),
            Statement::SetPassword {
                account: None,
                password: "x".into()
            }
        );
        assert_eq!(
            first_of("SET PASSWORD FOR ana = 'x'"),
            Statement::SetPassword {
                account: Some(ana("%")),
                password: "x".into()
            }
        );
        assert_eq!(
            first_of("GRANT SELECT, INSERT ON shop.* TO ana WITH GRANT OPTION"),
            Statement::Grant {
                privileges: vec![Privilege::Select, Privilege::Insert],
                level: PrivLevel::Database("shop".into()),
                account: ana("%"),
                grant_option: true
            }
        );
        assert_eq!(
            first_of("GRANT ALL PRIVILEGES ON *.* TO ana"),
            Statement::Grant {
                privileges: vec![Privilege::All],
                level: PrivLevel::Global,
                account: ana("%"),
                grant_option: false
            }
        );
        assert_eq!(
            first_of("GRANT CREATE USER, RELOAD ON *.* TO ana"),
            Statement::Grant {
                privileges: vec![Privilege::CreateUser, Privilege::Reload],
                level: PrivLevel::Global,
                account: ana("%"),
                grant_option: false
            }
        );
        assert_eq!(
            first_of("REVOKE GRANT OPTION ON t FROM ana"),
            Statement::Revoke {
                privileges: vec![Privilege::GrantOption],
                level: PrivLevel::Table {
                    db: None,
                    table: "t".into()
                },
                account: ana("%")
            }
        );
        assert_eq!(
            first_of("REVOKE DELETE ON `shop`.`orders` FROM ana"),
            Statement::Revoke {
                privileges: vec![Privilege::Delete],
                level: PrivLevel::Table {
                    db: Some("shop".into()),
                    table: "orders".into()
                },
                account: ana("%")
            }
        );
        assert_eq!(
            first_of("GRANT USAGE ON * TO ana"),
            Statement::Grant {
                privileges: vec![Privilege::Usage],
                level: PrivLevel::CurrentDb,
                account: ana("%"),
                grant_option: false
            }
        );
        assert_eq!(
            first_of("REVOKE ALL PRIVILEGES, GRANT OPTION FROM ana"),
            Statement::RevokeAll { account: ana("%") }
        );
        assert_eq!(
            first_of("SHOW GRANTS"),
            Statement::ShowGrants { account: None }
        );
        assert_eq!(
            first_of("SHOW GRANTS FOR ana@localhost"),
            Statement::ShowGrants {
                account: Some(ana("localhost"))
            }
        );
        assert_eq!(first_of("FLUSH PRIVILEGES"), Statement::FlushPrivileges);
        assert_eq!(
            first_of("SHOW TABLES IN shop"),
            Statement::ShowTables {
                from: Some("shop".into())
            }
        );
        assert_eq!(
            first_of("SHOW TABLES"),
            Statement::ShowTables { from: None }
        );
        assert!(parse("GRANT SELECT ON shop.* ana").is_err());
        assert!(parse("CREATE USER ana, bo").is_err());
        assert!(parse("GRANT FLY ON *.* TO ana").is_err());
    }

    fn assign(scope: VarScope, name: &str, value: Expr) -> SetAssignment {
        SetAssignment {
            scope,
            name: name.to_string(),
            value,
        }
    }

    #[test]
    fn parses_sysvar_expr() {
        let sel = select_of("SELECT @@Version_Comment LIMIT 1");
        let SelectItem::Expr { expr, text, .. } = &sel.items[0] else {
            panic!("{sel:?}");
        };
        assert_eq!(
            *expr,
            Expr::SysVar {
                scope: VarScope::Session,
                name: "version_comment".into()
            }
        );
        assert_eq!(text, "@@Version_Comment");
        assert_eq!(sel.limit, Some(1));
        let sel = select_of("SELECT @@global.max_allowed_packet");
        let SelectItem::Expr { expr, .. } = &sel.items[0] else {
            panic!("{sel:?}");
        };
        assert_eq!(
            *expr,
            Expr::SysVar {
                scope: VarScope::Global,
                name: "max_allowed_packet".into()
            }
        );
    }

    #[test]
    fn parses_set_variables() {
        assert_eq!(
            first_of("SET SESSION sql_mode = 'TRADITIONAL', time_zone = '+00:00'"),
            Statement::SetVariables(vec![
                assign(VarScope::Session, "sql_mode", s("TRADITIONAL")),
                assign(VarScope::Session, "time_zone", s("+00:00")),
            ])
        );
        assert_eq!(
            first_of("SET @@session.wait_timeout = 10"),
            Statement::SetVariables(vec![assign(VarScope::Session, "wait_timeout", int(10))])
        );
        assert_eq!(
            first_of("SET GLOBAL Max_Connections := 5, LOCAL x = 1, @@global.y = 2"),
            Statement::SetVariables(vec![
                assign(VarScope::Global, "max_connections", int(5)),
                assign(VarScope::Session, "x", int(1)),
                assign(VarScope::Global, "y", int(2)),
            ])
        );
        assert_eq!(
            first_of("SET autocommit = 0"),
            Statement::SetAutocommit(false)
        );
        assert_eq!(
            first_of("SET sql_mode = ON"),
            Statement::SetVariables(vec![assign(VarScope::Session, "sql_mode", s("ON"))])
        );
        assert_eq!(
            first_of("SET autocommit = 0, sql_mode = OFF"),
            Statement::SetVariables(vec![
                assign(VarScope::Session, "autocommit", int(0)),
                assign(VarScope::Session, "sql_mode", s("OFF")),
            ])
        );
        for sql in ["SET", "SET x", "SET x =", "SET x = 1,", "SET @@ = 1"] {
            assert!(parse(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn empty_sysvar_name_is_a_syntax_error() {
        for sql in [
            "SELECT @@",
            "SELECT @@session.",
            "SELECT @@GLOBAL.",
            "SET @@local. = 1",
        ] {
            let e = parse(sql).unwrap_err();
            assert!(e.code.is_none() && e.unsupported.is_none(), "{sql}: {e:?}");
        }
    }

    #[test]
    fn parses_set_names() {
        let names = |charset: &str, collation: Option<&str>| Statement::SetNames {
            charset: charset.into(),
            collation: collation.map(Into::into),
        };
        assert_eq!(first_of("SET NAMES utf8mb4"), names("utf8mb4", None));
        assert_eq!(
            first_of("set names 'utf8mb4' collate 'utf8mb4_unicode_ci'"),
            names("utf8mb4", Some("utf8mb4_unicode_ci"))
        );
        assert_eq!(first_of("SET CHARACTER SET latin1"), names("latin1", None));
        assert_eq!(first_of("SET CHARSET Latin1"), names("latin1", None));
        assert_eq!(first_of("SET NAMES DEFAULT"), names("default", None));
    }

    #[test]
    fn database_statements_parse() {
        let db = |n: &str| n.to_string();
        let cases = [
            (
                "CREATE DATABASE shop",
                Statement::CreateDatabase {
                    name: db("shop"),
                    if_not_exists: false,
                },
            ),
            (
                "create schema if not exists `Shop`",
                Statement::CreateDatabase {
                    name: db("Shop"),
                    if_not_exists: true,
                },
            ),
            (
                "DROP DATABASE IF EXISTS shop",
                Statement::DropDatabase {
                    name: db("shop"),
                    if_exists: true,
                },
            ),
            (
                "RENAME DATABASE a TO b",
                Statement::RenameDatabase {
                    from: db("a"),
                    to: db("b"),
                },
            ),
            (
                "SHOW DATABASES LIKE 'sh%'",
                Statement::ShowDatabases {
                    like: Some(db("sh%")),
                },
            ),
            ("SHOW SCHEMAS", Statement::ShowDatabases { like: None }),
            (
                "SHOW CREATE DATABASE IF NOT EXISTS shop",
                Statement::ShowCreateDatabase {
                    name: db("shop"),
                    if_not_exists: true,
                },
            ),
            (
                "SHOW DATABASE STATUS LIKE 's%'",
                Statement::ShowDatabaseStatus {
                    like: Some(db("s%")),
                },
            ),
            (
                "SHOW DATABASE STATUS",
                Statement::ShowDatabaseStatus { like: None },
            ),
        ];
        for (sql, want) in cases {
            assert_eq!(first_of(sql), want, "{sql}");
        }
        assert!(parse("RENAME DATABASE a b").is_err());
        assert!(parse("SHOW DATABASE").is_err());
    }

    #[test]
    fn parses_use_and_show_databases() {
        assert_eq!(first_of("USE shop"), Statement::Use("shop".into()));
        assert_eq!(first_of("USE `shop`"), Statement::Use("shop".into()));
        assert_eq!(
            first_of("SHOW DATABASES"),
            Statement::ShowDatabases { like: None }
        );
        assert_eq!(
            first_of("show schemas"),
            Statement::ShowDatabases { like: None }
        );
        assert!(parse("USE").is_err());
    }

    #[test]
    fn parse_first_steps_through_batch() {
        let sql = "SELECT 1; ; SELECT 2;";
        let (st, end) = parse_first(sql, 0).unwrap().unwrap();
        assert_eq!(st, first_of("SELECT 1"));
        assert_eq!(end, 9);
        let (st, end) = parse_first(sql, 9).unwrap().unwrap();
        assert_eq!(st, first_of("SELECT 2"));
        assert_eq!(end, 21);
        assert_eq!(parse_first(sql, 21), Ok(None));
        // No trailing `;`.
        assert_eq!(
            parse_first("SELECT 1", 0).unwrap().unwrap().1,
            "SELECT 1".len()
        );
    }

    #[test]
    fn parse_first_error_in_later_statement_does_not_affect_earlier() {
        let sql = "SELECT 1; SELCT 2; SELECT 'unterminated";
        let (_, end) = parse_first(sql, 0).unwrap().unwrap();
        let e = parse_first(sql, end).unwrap_err();
        assert!(
            e.message
                .starts_with("You have an error in your SQL syntax")
        );
        assert!(e.message.contains("near 'SELCT 2"), "{}", e.message);
        let e = parse_first(sql, 18).unwrap_err();
        assert!(e.message.contains("near ''unterminated"), "{}", e.message);
        assert_eq!(parse_first("SELECT 1 2; SELECT 3", 0).unwrap_err().col, 10);
    }

    #[test]
    fn parse_first_empty_input_is_none() {
        for sql in ["", "  ", ";", "-- c\n", "/* c */ ;"] {
            assert_eq!(parse_first(sql, 0), Ok(None), "{sql:?}");
        }
    }

    #[test]
    fn transaction_words_are_not_reserved() {
        let got = parse("CREATE TABLE begin_t (begin INT, commit INT, rollback INT, start INT, transaction INT, work INT, autocommit INT)").unwrap();
        let Statement::CreateTable(ct) = &got[0] else {
            panic!("{got:?}");
        };
        let names: Vec<&str> = ct.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "begin",
                "commit",
                "rollback",
                "start",
                "transaction",
                "work",
                "autocommit"
            ]
        );
        let sel = select_of("SELECT begin, work FROM begin_t begin WHERE commit = 1");
        assert_eq!(sel.from[0].base, tref("begin_t", Some("begin")));
        assert!(parse("INSERT INTO begin (begin) VALUES (1)").is_ok());
        assert!(parse("UPDATE t SET begin = 1, autocommit = 2").is_ok());
    }

    #[test]
    fn multiple_statements() {
        assert_eq!(parse("SELECT 1; SELECT 2;").unwrap().len(), 2);
        assert_eq!(parse(";; SELECT 1;;").unwrap().len(), 1);
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn syntax_error_points_at_token() {
        let e = parse("SELECT * FORM t").unwrap_err();
        assert!(
            e.message.contains("near 'FORM t' at line 1"),
            "{}",
            e.message
        );
        assert_eq!(e.col, 10);
        let e = parse("SELECT 1 2").unwrap_err();
        assert!(e.message.contains("near '2' at line 1"), "{}", e.message);
    }

    #[test]
    fn big_integer_literal() {
        assert_eq!(
            expr_of("18446744073709551615"),
            Expr::Literal(Literal::Double(18446744073709551615.0))
        );
        assert_eq!(expr_of("9223372036854775807"), int(i64::MAX));
        assert_eq!(expr_of("1.5e3"), Expr::Literal(Literal::Double(1500.0)));
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_crash() {
        // The engine parses on a 64 MB worker; the default test stack is too small.
        on_big_stack(|| {
            let sql = format!("SELECT {}1{}", "(".repeat(500), ")".repeat(500));
            assert!(parse(&sql).is_err());
            assert!(parse(&format!("SELECT {}1", "-".repeat(500))).is_err());
            let nested_in = format!("SELECT {}1{}", "1 IN (".repeat(500), ")".repeat(500));
            assert!(parse(&nested_in).is_err());
        });
    }

    #[test]
    fn long_operator_chains_are_bounded() {
        let plus = |n: usize| format!("1{}", "+1".repeat(n));
        assert!(parse(&format!("SELECT {}", plus(5000))).is_err());
        assert!(parse(&format!("SELECT {}", plus(1000))).is_ok());
        // The error points at the operator that exceeds the limit.
        let e = parse(&format!("SELECT {}", plus(1001))).unwrap_err();
        assert!(e.message.contains("near '+1' at line 1"), "{}", e.message);
        assert_eq!(e.col, 2009);
        // 500 comparisons joined by 499 ORs: 999 operators.
        let terms: Vec<String> = (1..=500).map(|i| format!("id={i}")).collect();
        let sql = format!("SELECT * FROM t WHERE {}", terms.join(" OR "));
        assert!(parse(&sql).is_ok());
        // Postfix operators count too.
        assert!(parse(&format!("SELECT 1{}", " IS NULL".repeat(1001))).is_err());
        // The budget is per top-level expression.
        let p = plus(1000);
        assert!(parse(&format!("SELECT {p}, {p} FROM t WHERE {p}")).is_ok());
        assert!(parse(&format!("INSERT INTO t VALUES ({p}, {p}), ({p})")).is_ok());
        assert!(parse(&format!("UPDATE t SET a = {p}, b = {p} WHERE {p}")).is_ok());
    }

    // ---- subqueries, derived tables, INSERT ... SELECT, qualified names ----

    /// Runs `f` on a thread with a 64 MB stack, as the engine's statement
    /// worker has; the default 2 MiB test stack is too small for the deepest
    /// nesting the parser accepts.
    fn on_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap();
    }

    fn one() -> Select {
        select_of("SELECT 1")
    }

    fn sel_x_from_t() -> Select {
        select_of("SELECT x FROM t")
    }

    fn qcol(db: Option<&str>, table: Option<&str>, name: &str) -> Expr {
        Expr::Column {
            db: db.map(Into::into),
            table: table.map(Into::into),
            name: name.into(),
        }
    }

    #[test]
    fn scalar_subquery_in_select_list() {
        let sel = select_of("SELECT (SELECT 1), a + (SELECT x FROM t) FROM u");
        let SelectItem::Expr { expr, text, .. } = &sel.items[0] else {
            panic!("{:?}", sel.items[0]);
        };
        assert_eq!(*expr, Expr::Subquery(Box::new(one())));
        assert_eq!(text, "(SELECT 1)");
        let SelectItem::Expr { expr, .. } = &sel.items[1] else {
            panic!("{:?}", sel.items[1]);
        };
        assert_eq!(
            *expr,
            b(
                BinaryOp::Add,
                col("a"),
                Expr::Subquery(Box::new(sel_x_from_t()))
            )
        );
        // A parenthesized expression is still just an expression.
        assert_eq!(expr_of("(1)"), int(1));
        assert_eq!(expr_of("((SELECT 1))"), Expr::Subquery(Box::new(one())));
    }

    #[test]
    fn in_and_not_in_subquery() {
        assert_eq!(
            expr_of("a IN (SELECT x FROM t)"),
            Expr::InSubquery {
                expr: Box::new(col("a")),
                select: Box::new(sel_x_from_t()),
                negated: false,
            }
        );
        assert_eq!(
            expr_of("a NOT IN (SELECT x FROM t)"),
            Expr::InSubquery {
                expr: Box::new(col("a")),
                select: Box::new(sel_x_from_t()),
                negated: true,
            }
        );
        assert_eq!(
            expr_of("a IN (1, 2)"),
            Expr::InList {
                expr: Box::new(col("a")),
                list: vec![int(1), int(2)],
                negated: false,
            }
        );
        // `(SELECT ...)` as a list element is a scalar subquery.
        assert_eq!(
            expr_of("a IN ((SELECT 1), 2)"),
            Expr::InList {
                expr: Box::new(col("a")),
                list: vec![Expr::Subquery(Box::new(one())), int(2)],
                negated: false,
            }
        );
    }

    #[test]
    fn exists_is_not_a_function() {
        assert_eq!(
            expr_of("EXISTS (SELECT 1)"),
            Expr::Exists {
                select: Box::new(one()),
                negated: false,
            }
        );
        assert_eq!(
            expr_of("NOT EXISTS (SELECT 1)"),
            Expr::Exists {
                select: Box::new(one()),
                negated: true,
            }
        );
        assert_eq!(
            expr_of("a AND NOT EXISTS (SELECT 1)"),
            b(
                BinaryOp::And,
                col("a"),
                Expr::Exists {
                    select: Box::new(one()),
                    negated: true,
                }
            )
        );
        // Not reserved elsewhere.
        assert_eq!(expr_of("exists"), col("exists"));
        assert!(matches!(expr_of("exists(1)"), Expr::Function { .. }));
        assert_eq!(
            select_of("SELECT any, some, all FROM t").items.len(),
            3,
            "ANY/SOME/ALL stay identifiers"
        );
    }

    #[test]
    fn quantified_comparisons() {
        let q = |op, quantifier| Expr::Quantified {
            op,
            quantifier,
            expr: Box::new(col("a")),
            select: Box::new(sel_x_from_t()),
        };
        assert_eq!(
            expr_of("a > ANY (SELECT x FROM t)"),
            q(BinaryOp::Gt, Quantifier::Any)
        );
        assert_eq!(
            expr_of("a = SOME (SELECT x FROM t)"),
            q(BinaryOp::Eq, Quantifier::Any)
        );
        assert_eq!(
            expr_of("a <> ALL (SELECT x FROM t)"),
            q(BinaryOp::NotEq, Quantifier::All)
        );
        assert_eq!(
            expr_of("a <= all (SELECT x FROM t)"),
            q(BinaryOp::LtEq, Quantifier::All)
        );
        // Plain comparisons with a subquery operand are unchanged.
        assert_eq!(
            expr_of("a > (SELECT 1)"),
            b(BinaryOp::Gt, col("a"), Expr::Subquery(Box::new(one())))
        );
    }

    #[test]
    fn derived_table_with_alias() {
        let derived = |alias: &str| TableRef {
            source: TableSource::Derived(Box::new(select_of("SELECT 1 AS x"))),
            alias: Some(alias.into()),
        };
        let sel = select_of("SELECT d.x FROM (SELECT 1 AS x) AS d");
        assert_eq!(sel.from[0].base, derived("d"));
        let sel = select_of("SELECT d.x FROM (SELECT 1 AS x) d");
        assert_eq!(sel.from[0].base, derived("d"));
        let sel = select_of("SELECT 1 FROM t JOIN (SELECT 1 AS x) d ON d.x = t.a");
        assert_eq!(sel.from[0].joins[0].table, derived("d"));
        let sel = select_of("SELECT 1 FROM t, (SELECT 1 AS x) d");
        assert_eq!(sel.from[1].base, derived("d"));
    }

    #[test]
    fn derived_table_without_alias_is_1248() {
        for sql in [
            "SELECT 1 FROM (SELECT 1)",
            "SELECT 1 FROM (SELECT 1) WHERE 1",
            "SELECT 1 FROM t JOIN (SELECT 1) ON 1",
        ] {
            let e = parse(sql).unwrap_err();
            assert_eq!(e.code, Some(1248), "{sql}");
            assert_eq!(e.message, "Every derived table must have its own alias");
        }
        // A reserved word is not an alias.
        assert!(parse("SELECT 1 FROM (SELECT 1) WHERE").is_err());
    }

    #[test]
    fn insert_select() {
        let ins = |sql: &str| match parse(sql).unwrap().remove(0) {
            Statement::Insert(i) => i,
            other => panic!("{other:?}"),
        };
        let i = ins("INSERT INTO t SELECT x FROM u");
        assert_eq!(i.table, TableName::bare("t"));
        assert_eq!(i.columns, None);
        assert_eq!(
            i.source,
            InsertSource::Select(Box::new(select_of("SELECT x FROM u")))
        );
        let i = ins("INSERT INTO t (a, b) SELECT x, y FROM u");
        assert_eq!(i.columns, Some(vec!["a".into(), "b".into()]));
        assert_eq!(
            i.source,
            InsertSource::Select(Box::new(select_of("SELECT x, y FROM u")))
        );
        // A parenthesized SELECT is a source, not a column list.
        let i = ins("INSERT INTO t (SELECT x FROM u)");
        assert_eq!(i.columns, None);
        assert_eq!(
            i.source,
            InsertSource::Select(Box::new(select_of("SELECT x FROM u")))
        );
        let i = ins("INSERT INTO t (a) (SELECT x FROM u)");
        assert_eq!(i.columns, Some(vec!["a".into()]));
        assert!(matches!(i.source, InsertSource::Select(_)));
        let i = ins("INSERT INTO t VALUES (1)");
        assert_eq!(i.source, InsertSource::Values(vec![vec![int(1)]]));
        assert!(parse("INSERT INTO t (SELECT 1").is_err());
        assert!(parse("INSERT INTO t").is_err());
    }

    #[test]
    fn qualified_table_names() {
        let q = |db: &str, name: &str| TableName {
            db: Some(db.into()),
            name: name.into(),
        };
        let one_stmt = |sql: &str| parse(sql).unwrap().remove(0);
        let my = || q("my db", "t");
        assert_eq!(
            one_stmt("SELECT 1 FROM `my db`.`t` AS x"),
            Statement::Select(Select {
                from: vec![TableWithJoins {
                    base: TableRef {
                        source: TableSource::Named(my()),
                        alias: Some("x".into()),
                    },
                    joins: vec![],
                }],
                ..one()
            })
        );
        let sel = select_of("SELECT 1 FROM a.t JOIN b.u ON 1 = 1");
        assert_eq!(
            sel.from[0].joins[0].table.source,
            TableSource::Named(q("b", "u"))
        );
        let Statement::Insert(i) = one_stmt("INSERT INTO `my db`.`t` VALUES (1)") else {
            panic!()
        };
        assert_eq!(i.table, my());
        let Statement::Update(u) = one_stmt("UPDATE `my db`.`t` SET a = 1") else {
            panic!()
        };
        assert_eq!(u.table, my());
        let Statement::Delete(d) = one_stmt("DELETE FROM `my db`.`t`") else {
            panic!()
        };
        assert_eq!(d.table, my());
        let Statement::CreateTable(c) = one_stmt("CREATE TABLE `my db`.`t` (a INT)") else {
            panic!()
        };
        assert_eq!(c.name, my());
        let Statement::CreateIndex(c) = one_stmt("CREATE INDEX i ON `my db`.`t` (a)") else {
            panic!()
        };
        assert_eq!(c.table, my());
        assert_eq!(
            one_stmt("DROP TABLE `my db`.`t`, u"),
            Statement::DropTable {
                names: vec![my(), TableName::bare("u")],
                if_exists: false
            }
        );
        assert_eq!(
            one_stmt("DROP INDEX i ON `my db`.`t`"),
            Statement::DropIndex {
                name: "i".into(),
                table: my()
            }
        );
        assert_eq!(one_stmt("DESCRIBE `my db`.`t`"), Statement::Describe(my()));
        assert_eq!(
            one_stmt("SHOW INDEX FROM `my db`.`t`"),
            Statement::ShowIndex(my())
        );
        let Statement::Analyze(a) = one_stmt("ANALYZE TABLE `my db`.`t`, u") else {
            panic!()
        };
        assert_eq!(a.tables, vec![my(), TableName::bare("u")]);
        assert!(parse("SELECT 1 FROM a.b.c").is_err());
        assert!(parse("SELECT 1 FROM a.").is_err());
    }

    #[test]
    fn three_part_column_and_wildcard() {
        assert_eq!(expr_of("shop.t.c"), qcol(Some("shop"), Some("t"), "c"));
        assert_eq!(expr_of("t.c"), qcol(None, Some("t"), "c"));
        assert_eq!(expr_of("c"), qcol(None, None, "c"));
        let sel = select_of("SELECT shop.t.*, t.*, * FROM shop.t");
        assert_eq!(
            sel.items,
            vec![
                SelectItem::Wildcard {
                    db: Some("shop".into()),
                    table: Some("t".into())
                },
                SelectItem::Wildcard {
                    db: None,
                    table: Some("t".into())
                },
                SelectItem::Wildcard {
                    db: None,
                    table: None
                },
            ]
        );
        assert!(parse("SELECT a.b.c.d").is_err());
    }

    /// `n` nested scalar subqueries around `1`.
    fn nested(n: usize) -> String {
        format!("SELECT {}1{}", "(SELECT ".repeat(n), ")".repeat(n))
    }

    #[test]
    fn subquery_nesting_shares_depth() {
        on_big_stack(|| {
            assert!(parse(&nested(64)).is_ok());
            assert!(parse(&nested(127)).is_ok());
            // Subqueries and parentheses draw on the same depth budget.
            let mixed = format!(
                "SELECT {}{}1{}{}",
                "(".repeat(60),
                "(SELECT ".repeat(60),
                ")".repeat(60),
                ")".repeat(60)
            );
            assert!(parse(&mixed).is_ok());
            let too_deep = format!(
                "SELECT {}{}1{}{}",
                "(".repeat(70),
                "(SELECT ".repeat(70),
                ")".repeat(70),
                ")".repeat(70)
            );
            assert!(parse(&too_deep).is_err());
            assert!(parse(&nested(500)).is_err());
            // Derived tables count too.
            let derived = format!(
                "SELECT 1 FROM {}t{}",
                "(SELECT 1 FROM ".repeat(300),
                ") d".repeat(300)
            );
            assert!(parse(&derived).is_err());
        });
    }

    #[test]
    fn subquery_resets_node_budget() {
        let plus = |n: usize| format!("1{}", "+1".repeat(n));
        let sql = format!("SELECT {} + (SELECT {})", plus(900), plus(900));
        assert!(parse(&sql).is_ok(), "900 outer + 900 inner operators");
        // The outer budget resumes after the subquery.
        let sql = format!("SELECT (SELECT {}) + {}", plus(900), plus(1000));
        assert!(parse(&sql).is_err(), "outer exceeds 1000");
        let sql = format!("SELECT (SELECT {}) + {}", plus(900), plus(900));
        assert!(parse(&sql).is_ok());
        // The inner budget is still enforced.
        let sql = format!("SELECT 1 + (SELECT {})", plus(1001));
        assert!(parse(&sql).is_err());
    }

    #[test]
    fn display_round_trips() {
        for sql in [
            "(SELECT 1)",
            "a + (SELECT x FROM t)",
            "a IN (SELECT x FROM t)",
            "a NOT IN (SELECT x FROM t WHERE x > 1)",
            "EXISTS (SELECT 1)",
            "NOT EXISTS (SELECT 1 FROM t)",
            "a > ANY (SELECT x FROM t)",
            "a = SOME (SELECT x FROM t)",
            "a <> ALL (SELECT x FROM t)",
            "shop.t.c",
            "(SELECT d.x FROM (SELECT 1 AS x) AS d)",
            "(SELECT shop.t.* FROM `my db`.t AS a JOIN u ON a.x = u.x)",
            "(SELECT x FROM t WHERE x > 1 GROUP BY x HAVING x > 2 ORDER BY x DESC LIMIT 5 OFFSET 1)",
            "(SELECT DISTINCT x FROM t, u LEFT JOIN v ON 1 = 1 CROSS JOIN w FOR UPDATE)",
            "a IN (SELECT x FROM t WHERE EXISTS (SELECT 1 WHERE b = (SELECT 2)))",
        ] {
            let e1 = expr_of(sql);
            let printed = e1.to_string();
            assert_eq!(expr_of(&printed), e1, "{sql} -> {printed}");
            assert_eq!(expr_of(&printed).to_string(), printed);
        }
    }

    // ---- milestone 11: special function syntax ----

    fn func(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function {
            name: name.into(),
            args,
        }
    }

    fn cast(e: Expr, target: CastType) -> Expr {
        Expr::Cast {
            expr: Box::new(e),
            target,
        }
    }

    fn interval(v: Expr, unit: IntervalUnit) -> Expr {
        Expr::Interval {
            value: Box::new(v),
            unit,
        }
    }

    fn unsupported_of(sql: &str) -> Option<&'static str> {
        parse(&format!("SELECT {sql}")).unwrap_err().unsupported
    }

    fn is_syntax_error(sql: &str) -> bool {
        match parse(sql) {
            Err(e) => e.unsupported.is_none() && e.code.is_none(),
            Ok(_) => false,
        }
    }

    #[test]
    fn case_searched_and_simple() {
        assert_eq!(
            expr_of("CASE WHEN a > 1 THEN 'x' WHEN b THEN 'y' ELSE 'z' END"),
            Expr::Case {
                operand: None,
                whens: vec![
                    (b(BinaryOp::Gt, col("a"), int(1)), s("x")),
                    (col("b"), s("y")),
                ],
                else_: Some(Box::new(s("z"))),
            }
        );
        assert_eq!(
            expr_of("case a when 1 then 2 end"),
            Expr::Case {
                operand: Some(Box::new(col("a"))),
                whens: vec![(int(1), int(2))],
                else_: None,
            }
        );
        // A negative operand and a nested CASE.
        assert_eq!(
            expr_of("CASE -a WHEN 1 THEN CASE WHEN b THEN 1 END END"),
            Expr::Case {
                operand: Some(Box::new(un(UnaryOp::Neg, col("a")))),
                whens: vec![(
                    int(1),
                    Expr::Case {
                        operand: None,
                        whens: vec![(col("b"), int(1))],
                        else_: None,
                    }
                )],
                else_: None,
            }
        );
        for sql in [
            "SELECT CASE END",
            "SELECT CASE WHEN 1 THEN 2",
            "SELECT CASE WHEN 1 END",
            "SELECT CASE a ELSE 1 END",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
        // `case` and `end` stay usable as column names.
        assert_eq!(expr_of("case"), col("case"));
        assert_eq!(expr_of("end"), col("end"));
        assert_eq!(
            expr_of("case = end"),
            b(BinaryOp::Eq, col("case"), col("end"))
        );
        let sel = select_of("SELECT case, end FROM t WHERE case IS NULL ORDER BY end");
        assert_eq!(sel.items.len(), 2);
        assert!(parse("SELECT a AS case, b end FROM t GROUP BY case").is_ok());
    }

    #[test]
    fn cast_targets() {
        for (target, want) in [
            ("SIGNED", CastType::Signed),
            ("SIGNED INTEGER", CastType::Signed),
            ("signed int", CastType::Signed),
            ("CHAR", CastType::Char(None)),
            ("CHAR(10)", CastType::Char(Some(10))),
            ("DATE", CastType::Date),
            ("DATETIME", CastType::DateTime),
            ("DOUBLE", CastType::Double),
            ("FLOAT", CastType::Double),
            ("REAL", CastType::Double),
        ] {
            assert_eq!(
                expr_of(&format!("CAST(a AS {target})")),
                cast(col("a"), want),
                "{target}"
            );
        }
        assert_eq!(
            expr_of("cast(a + 1 as char)"),
            cast(b(BinaryOp::Add, col("a"), int(1)), CastType::Char(None))
        );
        for sql in [
            "SELECT CAST(a AS)",
            "SELECT CAST(a)",
            "SELECT CAST(a AS VARCHAR(10))",
            "SELECT CAST(a AS CHAR(x))",
            "SELECT CAST(a, SIGNED)",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
    }

    #[test]
    fn cast_unsupported_targets_are_1235_features() {
        for (target, feature) in [
            ("DECIMAL", "CAST to DECIMAL"),
            ("DECIMAL(10,2)", "CAST to DECIMAL"),
            ("UNSIGNED", "CAST to UNSIGNED"),
            ("UNSIGNED INTEGER", "CAST to UNSIGNED"),
            ("TIME", "CAST to TIME"),
            ("BINARY", "CAST to BINARY"),
            ("JSON", "CAST to JSON"),
            ("YEAR", "CAST to YEAR"),
        ] {
            assert_eq!(
                unsupported_of(&format!("CAST(a AS {target})")),
                Some(feature),
                "{target}"
            );
            assert_eq!(
                unsupported_of(&format!("CONVERT(a, {target})")),
                Some(feature),
                "{target}"
            );
        }
        let e = parse("SELECT CAST(a AS JSON)").unwrap_err();
        assert_eq!(
            e.message,
            "This version of RustQL doesn't yet support 'CAST to JSON'"
        );
    }

    #[test]
    fn convert_comma_form() {
        assert_eq!(
            expr_of("CONVERT(a, SIGNED)"),
            cast(col("a"), CastType::Signed)
        );
        assert_eq!(
            expr_of("convert('5', char(3))"),
            cast(s("5"), CastType::Char(Some(3)))
        );
        assert_eq!(
            unsupported_of("CONVERT(a USING utf8mb4)"),
            Some("CONVERT ... USING")
        );
        assert!(is_syntax_error("SELECT CONVERT(a)"));
        assert!(is_syntax_error("SELECT CONVERT(a AS SIGNED)"));
    }

    #[test]
    fn typed_date_literals() {
        assert_eq!(
            expr_of("DATE '2024-03-15'"),
            cast(s("2024-03-15"), CastType::Date)
        );
        assert_eq!(
            expr_of("timestamp '2024-03-15 10:30:00'"),
            cast(s("2024-03-15 10:30:00"), CastType::DateTime)
        );
        assert_eq!(
            expr_of("d = DATE '2024-01-01'"),
            b(
                BinaryOp::Eq,
                col("d"),
                cast(s("2024-01-01"), CastType::Date)
            )
        );
        // `date` and `timestamp` are still column names.
        assert_eq!(expr_of("date"), col("date"));
        assert_eq!(
            expr_of("timestamp + 1"),
            b(BinaryOp::Add, col("timestamp"), int(1))
        );
    }

    #[test]
    fn interval_in_additive_and_args() {
        let day1 = interval(int(1), IntervalUnit::Day);
        assert_eq!(
            expr_of("d + INTERVAL 1 DAY"),
            b(BinaryOp::Add, col("d"), day1.clone())
        );
        assert_eq!(
            expr_of("d - interval 2 month"),
            b(
                BinaryOp::Sub,
                col("d"),
                interval(int(2), IntervalUnit::Month)
            )
        );
        assert_eq!(
            expr_of("INTERVAL 1 DAY + d"),
            b(BinaryOp::Add, day1.clone(), col("d"))
        );
        // The value is an expression; the interval binds before a following `+`.
        assert_eq!(
            expr_of("d + INTERVAL -1 + n HOUR + 1"),
            b(
                BinaryOp::Add,
                b(
                    BinaryOp::Add,
                    col("d"),
                    interval(
                        b(BinaryOp::Add, un(UnaryOp::Neg, int(1)), col("n")),
                        IntervalUnit::Hour
                    )
                ),
                int(1)
            )
        );
        assert_eq!(
            expr_of("DATE_ADD(d, INTERVAL 1 DAY)"),
            func("DATE_ADD", vec![col("d"), day1.clone()])
        );
        assert_eq!(
            expr_of("f(INTERVAL 1 DAY + d, x)"),
            func(
                "f",
                vec![b(BinaryOp::Add, day1.clone(), col("d")), col("x")]
            )
        );
        assert_eq!(
            expr_of("d > INTERVAL 1 YEAR + e"),
            b(
                BinaryOp::Gt,
                col("d"),
                b(
                    BinaryOp::Add,
                    interval(int(1), IntervalUnit::Year),
                    col("e")
                )
            )
        );
        for (unit, want) in [
            ("SECOND", IntervalUnit::Second),
            ("MINUTE", IntervalUnit::Minute),
            ("HOUR", IntervalUnit::Hour),
            ("DAY", IntervalUnit::Day),
            ("WEEK", IntervalUnit::Week),
            ("MONTH", IntervalUnit::Month),
            ("QUARTER", IntervalUnit::Quarter),
            ("YEAR", IntervalUnit::Year),
        ] {
            assert_eq!(
                expr_of(&format!("d + INTERVAL 3 {unit}")),
                b(BinaryOp::Add, col("d"), interval(int(3), want)),
                "{unit}"
            );
        }
        // A column named `interval` still works where it did.
        assert_eq!(expr_of("interval"), col("interval"));
        assert_eq!(
            expr_of("interval = 1"),
            b(BinaryOp::Eq, col("interval"), int(1))
        );
    }

    #[test]
    fn interval_sum_takes_part_in_precedence() {
        let day1 = interval(int(1), IntervalUnit::Day);
        // As in MySQL: `(d + INTERVAL 1 DAY) * 2`.
        assert_eq!(
            expr_of("d + INTERVAL 1 DAY * 2"),
            b(
                BinaryOp::Mul,
                b(BinaryOp::Add, col("d"), day1.clone()),
                int(2)
            )
        );
        assert_eq!(
            expr_of("a * 3 - INTERVAL 1 DAY DIV 2 + 1"),
            b(
                BinaryOp::Add,
                b(
                    BinaryOp::IntDiv,
                    b(
                        BinaryOp::Sub,
                        b(BinaryOp::Mul, col("a"), int(3)),
                        day1.clone()
                    ),
                    int(2)
                ),
                int(1)
            )
        );
        // A product after a plain `+` still binds first.
        assert_eq!(
            expr_of("INTERVAL 1 DAY + d * 2"),
            b(BinaryOp::Add, day1, b(BinaryOp::Mul, col("d"), int(2)))
        );
    }

    #[test]
    fn timestampdiff_takes_a_unit() {
        assert_eq!(
            expr_of("TIMESTAMPDIFF(MONTH, a, b)"),
            func("TIMESTAMPDIFF", vec![s("month"), col("a"), col("b")])
        );
        assert_eq!(
            expr_of("timestampdiff(second, a, b + 1)"),
            func(
                "timestampdiff",
                vec![s("second"), col("a"), b(BinaryOp::Add, col("b"), int(1))]
            )
        );
        for sql in [
            "SELECT TIMESTAMPDIFF('month', a, b)",
            "SELECT TIMESTAMPDIFF(MONTHS, a, b)",
            "SELECT TIMESTAMPDIFF(MONTH a, b)",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
        assert_eq!(
            unsupported_of("TIMESTAMPDIFF(MICROSECOND, a, b)"),
            Some("INTERVAL unit MICROSECOND")
        );
    }

    #[test]
    fn interval_elsewhere_is_parse_error() {
        for sql in [
            "SELECT INTERVAL 1 DAY",
            "SELECT INTERVAL 1 DAY - d",
            "SELECT d * INTERVAL 1 DAY",
            "SELECT INTERVAL 1 DAY = d",
            "SELECT f(NOT INTERVAL 1 DAY)",
            "SELECT f((INTERVAL 1 DAY))",
            "SELECT d + INTERVAL 1",
            "SELECT d + INTERVAL 1 DAYS",
            "SELECT 1 FROM t WHERE INTERVAL 1 DAY",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
    }

    #[test]
    fn interval_unsupported_unit() {
        for unit in [
            "MICROSECOND",
            "SECOND_MICROSECOND",
            "MINUTE_MICROSECOND",
            "MINUTE_SECOND",
            "HOUR_MICROSECOND",
            "HOUR_SECOND",
            "HOUR_MINUTE",
            "DAY_MICROSECOND",
            "DAY_SECOND",
            "DAY_MINUTE",
            "DAY_HOUR",
            "YEAR_MONTH",
        ] {
            let feature = format!("INTERVAL unit {unit}");
            assert_eq!(
                unsupported_of(&format!("d + INTERVAL 1 {unit}")).map(String::from),
                Some(feature.clone()),
                "{unit}"
            );
            assert_eq!(
                unsupported_of(&format!("EXTRACT({} FROM d)", unit.to_lowercase()))
                    .map(String::from),
                Some(feature),
                "{unit}"
            );
        }
    }

    #[test]
    fn extract_units() {
        for (unit, want) in [
            ("SECOND", IntervalUnit::Second),
            ("MINUTE", IntervalUnit::Minute),
            ("HOUR", IntervalUnit::Hour),
            ("day", IntervalUnit::Day),
            ("WEEK", IntervalUnit::Week),
            ("MONTH", IntervalUnit::Month),
            ("QUARTER", IntervalUnit::Quarter),
            ("YEAR", IntervalUnit::Year),
        ] {
            assert_eq!(
                expr_of(&format!("EXTRACT({unit} FROM d)")),
                Expr::Extract {
                    unit: want,
                    expr: Box::new(col("d")),
                },
                "{unit}"
            );
        }
        for sql in [
            "SELECT EXTRACT(DAY d)",
            "SELECT EXTRACT(FROM d)",
            "SELECT EXTRACT(DAYS FROM d)",
            "SELECT EXTRACT(DAY FROM)",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
    }

    #[test]
    fn trim_forms() {
        let trim = |mode, remove: Option<Expr>, e: Expr| Expr::Trim {
            mode,
            remove: remove.map(Box::new),
            expr: Box::new(e),
        };
        assert_eq!(expr_of("TRIM(a)"), trim(TrimMode::Both, None, col("a")));
        assert_eq!(
            expr_of("TRIM('x' FROM a)"),
            trim(TrimMode::Both, Some(s("x")), col("a"))
        );
        for (word, mode) in [
            ("BOTH", TrimMode::Both),
            ("leading", TrimMode::Leading),
            ("TRAILING", TrimMode::Trailing),
        ] {
            assert_eq!(
                expr_of(&format!("TRIM({word} FROM a)")),
                trim(mode, None, col("a")),
                "{word}"
            );
            assert_eq!(
                expr_of(&format!("TRIM({word} 'x' FROM a)")),
                trim(mode, Some(s("x")), col("a")),
                "{word}"
            );
        }
        for sql in [
            "SELECT TRIM()",
            "SELECT TRIM(LEADING a)",
            "SELECT TRIM('x' FROM)",
            "SELECT TRIM(a, b)",
        ] {
            assert!(is_syntax_error(sql), "{sql}");
        }
    }

    #[test]
    fn substring_from_for() {
        assert_eq!(
            expr_of("SUBSTRING(a FROM 2)"),
            func("SUBSTRING", vec![col("a"), int(2)])
        );
        assert_eq!(
            expr_of("SUBSTRING(a FROM 2 FOR 3)"),
            func("SUBSTRING", vec![col("a"), int(2), int(3)])
        );
        assert_eq!(
            expr_of("SUBSTRING(a, 2, 3)"),
            func("SUBSTRING", vec![col("a"), int(2), int(3)])
        );
        assert_eq!(
            expr_of("SUBSTR(a FROM 1)"),
            func("SUBSTR", vec![col("a"), int(1)])
        );
        assert!(is_syntax_error("SELECT SUBSTRING(a FROM 2, 3)"));
        assert!(is_syntax_error("SELECT SUBSTRING(a FOR 3)"));
    }

    #[test]
    fn position_in() {
        assert_eq!(
            expr_of("POSITION('b' IN a)"),
            func("POSITION", vec![s("b"), col("a")])
        );
        assert_eq!(
            expr_of("POSITION(x + 1 IN concat(a, b))"),
            func(
                "POSITION",
                vec![
                    b(BinaryOp::Add, col("x"), int(1)),
                    func("concat", vec![col("a"), col("b")])
                ]
            )
        );
        assert!(is_syntax_error("SELECT POSITION(a, b)"));
        assert!(is_syntax_error("SELECT POSITION(a)"));
        // A column named `position` is still a column.
        assert_eq!(expr_of("position"), col("position"));
    }

    #[test]
    fn current_keywords_without_parens() {
        for name in [
            "CURRENT_DATE",
            "CURRENT_TIMESTAMP",
            "LOCALTIME",
            "LOCALTIMESTAMP",
        ] {
            assert_eq!(expr_of(name), func(name, vec![]), "{name}");
            assert_eq!(
                expr_of(&format!("{name}()")),
                func(name, vec![]),
                "{name}()"
            );
        }
        assert_eq!(
            expr_of("current_date + 1"),
            b(BinaryOp::Add, func("current_date", vec![]), int(1))
        );
    }

    #[test]
    fn left_right_mod_still_functions() {
        assert_eq!(expr_of("LEFT(a, 2)"), func("LEFT", vec![col("a"), int(2)]));
        assert_eq!(
            expr_of("right(a, 2)"),
            func("right", vec![col("a"), int(2)])
        );
        assert_eq!(expr_of("MOD(a, 2)"), func("MOD", vec![col("a"), int(2)]));
        // MOD is still the operator after an operand, and LEFT still joins.
        assert_eq!(expr_of("a MOD 2"), b(BinaryOp::Mod, col("a"), int(2)));
        assert_eq!(expr_of("a MOD (2)"), b(BinaryOp::Mod, col("a"), int(2)));
        let sel = select_of("SELECT LEFT(x, 1) FROM t LEFT JOIN u ON t.a = u.a");
        assert_eq!(sel.from[0].joins.len(), 1);
        // A bare reserved word is still not a column.
        assert!(is_syntax_error("SELECT left"));
    }

    #[test]
    fn display_round_trips_new_nodes() {
        for sql in [
            "CASE WHEN a > 1 THEN 'x' WHEN b THEN 'y' ELSE 'z' END",
            "CASE a WHEN 1 THEN 2 END",
            "CASE -a WHEN -1 THEN 2 ELSE CASE WHEN b THEN 3 END END",
            "CASE (SELECT 1) WHEN 1 THEN 2 END + 1",
            "CAST(a AS SIGNED)",
            "CAST(a + 1 AS CHAR)",
            "CAST(a AS CHAR(10))",
            "CAST(a AS DATE)",
            "CAST(a AS DATETIME)",
            "CAST(a AS FLOAT)",
            "CONVERT(a, SIGNED INTEGER)",
            "DATE '2024-03-15'",
            "TIMESTAMP '2024-03-15 10:30:00'",
            "d + INTERVAL 1 DAY",
            "d - INTERVAL -n * 2 MONTH",
            "INTERVAL 1 QUARTER + d",
            "d + INTERVAL 1 WEEK + INTERVAL 2 SECOND",
            "DATE_ADD(d, INTERVAL 1 YEAR)",
            "f(INTERVAL 1 MINUTE + d, INTERVAL 2 HOUR)",
            "EXTRACT(MONTH FROM d)",
            "EXTRACT(year FROM d + INTERVAL 1 DAY)",
            "d + INTERVAL 1 DAY * 2",
            "TIMESTAMPDIFF(MONTH, a, b)",
            "timestampdiff(quarter, a + INTERVAL 1 DAY, b)",
            "TRIM(a)",
            "TRIM(BOTH FROM a)",
            "TRIM('x' FROM a)",
            "TRIM(LEADING 'x' FROM a)",
            "TRIM(TRAILING FROM a)",
            "TRIM(leading FROM a)",
            "TRIM(`leading` FROM a)",
            "TRIM(both)",
            "SUBSTRING(a FROM 2 FOR 3)",
            "SUBSTRING(a FROM 2)",
            "POSITION('b' IN a)",
            "POSITION((a = b) IN c)",
            "CURRENT_DATE",
            "LOCALTIMESTAMP",
            "LEFT(a, 2)",
            "RIGHT(a, 2)",
            "MOD(a, 2)",
        ] {
            let e1 = expr_of(sql);
            let printed = e1.to_string();
            assert_eq!(expr_of(&printed), e1, "{sql} -> {printed}");
            assert_eq!(expr_of(&printed).to_string(), printed);
        }
    }

    #[test]
    fn special_forms_nesting_is_bounded() {
        on_big_stack(|| {
            for prefix in [
                "CASE ",
                "d + INTERVAL ",
                "CAST(",
                "TRIM(",
                "EXTRACT(DAY FROM ",
            ] {
                let sql = format!("SELECT {}", prefix.repeat(50_000));
                assert!(parse(&sql).is_err(), "{prefix}");
            }
        });
    }

    fn alter(sql: &str) -> (TableName, Vec<AlterItem>) {
        match parse(sql).unwrap().remove(0) {
            Statement::AlterTable { table, items } => (table, items),
            other => panic!("{other:?}"),
        }
    }

    fn cdef(name: &str, ty: DataType) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            ty,
            not_null: false,
            default: None,
            auto_increment: false,
            primary_key: false,
        }
    }

    fn after(c: &str) -> Option<ColumnPosition> {
        Some(ColumnPosition::After(c.into()))
    }

    #[test]
    fn alter_table_forms() {
        let t = TableName::bare("t");
        let add = |name: &str, ty| AlterItem::AddColumn {
            def: cdef(name, ty),
            position: None,
        };

        let mut d = cdef("c", DataType::Int);
        d.not_null = true;
        d.default = Some(int(0));
        assert_eq!(
            alter("ALTER TABLE t ADD COLUMN c INT NOT NULL DEFAULT 0 AFTER b"),
            (
                t.clone(),
                vec![AlterItem::AddColumn {
                    def: d,
                    position: after("b")
                }]
            )
        );
        assert_eq!(
            alter("ALTER TABLE t ADD (x INT, y TEXT)").1,
            vec![add("x", DataType::Int), add("y", DataType::Text)]
        );
        let (table, items) = alter("ALTER TABLE db.t DROP c, MODIFY d VARCHAR(10) FIRST");
        assert_eq!(
            table,
            TableName {
                db: Some("db".into()),
                name: "t".into()
            }
        );
        assert_eq!(
            items,
            vec![
                AlterItem::DropColumn("c".into()),
                AlterItem::ModifyColumn {
                    def: cdef("d", DataType::Varchar(10)),
                    position: Some(ColumnPosition::First)
                }
            ]
        );
        assert_eq!(
            alter("ALTER TABLE t CHANGE COLUMN a b BIGINT UNIQUE").1,
            vec![
                AlterItem::ChangeColumn {
                    old: "a".into(),
                    def: cdef("b", DataType::BigInt),
                    position: None
                },
                AlterItem::AddIndex {
                    name: None,
                    unique: true,
                    columns: vec!["b".into()]
                }
            ]
        );
        assert_eq!(
            alter("ALTER TABLE t RENAME COLUMN a TO b, ALTER COLUMN c SET DEFAULT 'x', ALTER d DROP DEFAULT").1,
            vec![
                AlterItem::RenameColumn {
                    from: "a".into(),
                    to: "b".into()
                },
                AlterItem::SetDefault {
                    column: "c".into(),
                    default: s("x")
                },
                AlterItem::DropDefault("d".into())
            ]
        );
        assert_eq!(
            alter("ALTER TABLE t ADD INDEX (a), ADD UNIQUE KEY u (a, b), ADD PRIMARY KEY (id), DROP KEY k, DROP PRIMARY KEY, RENAME INDEX i TO j").1,
            vec![
                AlterItem::AddIndex {
                    name: None,
                    unique: false,
                    columns: vec!["a".into()]
                },
                AlterItem::AddIndex {
                    name: Some("u".into()),
                    unique: true,
                    columns: vec!["a".into(), "b".into()]
                },
                AlterItem::AddPrimaryKey(vec!["id".into()]),
                AlterItem::DropIndex("k".into()),
                AlterItem::DropPrimaryKey,
                AlterItem::RenameIndex {
                    from: "i".into(),
                    to: "j".into()
                }
            ]
        );
        for sql in [
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE t RENAME AS u",
            "ALTER TABLE t RENAME u",
        ] {
            assert_eq!(
                alter(sql).1,
                vec![AlterItem::RenameTable(TableName::bare("u"))],
                "{sql}"
            );
        }
        assert_eq!(
            alter("ALTER TABLE t AUTO_INCREMENT = 100, ALGORITHM=INPLACE, LOCK EXCLUSIVE").1,
            vec![
                AlterItem::AutoIncrement(100),
                AlterItem::Algorithm(AlterAlgorithm::Inplace),
                AlterItem::Lock(AlterLock::Exclusive)
            ]
        );
        assert_eq!(alter("ALTER TABLE t"), (t, vec![]));

        for sql in [
            "ALTER TABLE t ALGORITHM=COPY, ALGORITHM=COPY",
            "ALTER TABLE t LOCK=NONE, LOCK=NONE",
            "ALTER TABLE t ADD FULLTEXT (a)",
            "ALTER TABLE t ENGINE=InnoDB",
        ] {
            let e = parse(sql).unwrap_err();
            assert!(
                e.unsupported.is_none() && e.code.is_none_or(|c| c == 1064),
                "{sql}"
            );
        }
    }

    #[test]
    fn rename_table_forms() {
        let pair = |a: &str, b: &str| (TableName::bare(a), TableName::bare(b));
        assert_eq!(
            parse("RENAME TABLE a TO b, c TO d").unwrap(),
            vec![Statement::RenameTable(vec![pair("a", "b"), pair("c", "d")])]
        );
        assert!(parse("RENAME TABLE a b").is_err());
    }

    #[test]
    fn alter_display_round_trips() {
        for sql in [
            "ALTER TABLE t ADD COLUMN c INT NOT NULL DEFAULT 0 AFTER b",
            "ALTER TABLE t ADD (x INT, y TEXT)",
            "ALTER TABLE db.t DROP c, MODIFY d VARCHAR(10) FIRST",
            "ALTER TABLE t CHANGE COLUMN a b BIGINT UNIQUE",
            "ALTER TABLE t ADD c INT AUTO_INCREMENT PRIMARY KEY, ADD d DATE, ADD e DOUBLE",
            "ALTER TABLE t RENAME COLUMN a TO b, ALTER COLUMN c SET DEFAULT 'x', ALTER d DROP DEFAULT",
            "ALTER TABLE t ADD INDEX (a), ADD UNIQUE KEY u (a, b), ADD PRIMARY KEY (id), DROP KEY k, DROP PRIMARY KEY, RENAME INDEX i TO j",
            "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY ix (a, b) REFERENCES db.p (x, y) MATCH FULL ON UPDATE SET NULL ON DELETE CASCADE, ADD FOREIGN KEY (a) REFERENCES p (x) ON DELETE SET DEFAULT, DROP FOREIGN KEY fk",
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE t RENAME AS db.u",
            "ALTER TABLE t AUTO_INCREMENT = 100, ALGORITHM=INPLACE, LOCK EXCLUSIVE",
            "ALTER TABLE t ALGORITHM=DEFAULT, LOCK=NONE",
            "ALTER TABLE t",
            "RENAME TABLE a TO b, c TO d",
            "RENAME TABLE db.a TO db2.b",
        ] {
            let stmt = parse(sql).unwrap().remove(0);
            let printed = stmt.to_string();
            assert_eq!(
                parse(&printed).unwrap().remove(0),
                stmt,
                "{sql} -> {printed}"
            );
        }
    }

    fn fk(
        name: Option<&str>,
        index: Option<&str>,
        cols: &[&str],
        parent: TableName,
        pcols: &[&str],
    ) -> ForeignKeyClause {
        ForeignKeyClause {
            name: name.map(String::from),
            index_name: index.map(String::from),
            columns: cols.iter().map(|s| s.to_string()).collect(),
            parent,
            parent_columns: pcols.iter().map(|s| s.to_string()).collect(),
            on_delete: RefAction::NoAction,
            on_update: RefAction::NoAction,
            has_match: false,
        }
    }

    fn create_fks(sql: &str) -> Vec<ForeignKeyClause> {
        match first_of(sql) {
            Statement::CreateTable(c) => c.foreign_keys,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn foreign_key_clauses() {
        let mut want = fk(
            Some("fk"),
            Some("ix"),
            &["pid"],
            TableName::bare("p"),
            &["id"],
        );
        want.on_delete = RefAction::Cascade;
        want.on_update = RefAction::SetNull;
        assert_eq!(
            create_fks(
                "CREATE TABLE c (id INT, pid INT, CONSTRAINT fk FOREIGN KEY ix (pid) REFERENCES p (id) ON UPDATE SET NULL ON DELETE CASCADE)"
            ),
            vec![want]
        );
        let parent = TableName {
            db: Some("db".into()),
            name: "p".into(),
        };
        assert_eq!(
            create_fks("CREATE TABLE c (a INT, b INT, FOREIGN KEY (a, b) REFERENCES db.p (x, y))"),
            vec![fk(None, None, &["a", "b"], parent, &["x", "y"])]
        );
        assert!(
            create_fks("CREATE TABLE c (pid INT REFERENCES p(id) ON DELETE CASCADE)").is_empty()
        );

        let mut d = fk(None, None, &["pid"], TableName::bare("p"), &["id"]);
        d.on_delete = RefAction::SetDefault;
        let (_, items) = alter(
            "ALTER TABLE c ADD CONSTRAINT FOREIGN KEY (pid) REFERENCES p (id) ON DELETE SET DEFAULT, DROP FOREIGN KEY old",
        );
        assert_eq!(
            items,
            vec![
                AlterItem::AddForeignKey(d),
                AlterItem::DropForeignKey("old".into())
            ]
        );
        let mut m = fk(None, None, &["pid"], TableName::bare("p"), &["id"]);
        m.has_match = true;
        let (_, items) = alter("ALTER TABLE c ADD FOREIGN KEY (pid) REFERENCES p (id) MATCH FULL");
        assert_eq!(items, vec![AlterItem::AddForeignKey(m)]);

        for sql in [
            "CREATE TABLE c (pid INT, FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE ON DELETE RESTRICT)",
            "ALTER TABLE c ADD FOREIGN KEY (pid) REFERENCES p (id) ON UPDATE CASCADE ON UPDATE RESTRICT",
            "CREATE TABLE constraint (a INT)",
            "CREATE TABLE c (a INT, CONSTRAINT x CHECK (a > 0))",
        ] {
            let e = parse(sql).unwrap_err();
            assert!(
                e.unsupported.is_none() && e.code.is_none_or(|c| c == 1064),
                "{sql}"
            );
        }
    }

    #[test]
    fn show_create_table_form() {
        assert_eq!(
            first_of("SHOW CREATE TABLE db.t"),
            Statement::ShowCreateTable(TableName {
                db: Some("db".into()),
                name: "t".into()
            })
        );
    }

    #[test]
    fn references_privilege() {
        assert_eq!(
            first_of("GRANT REFERENCES ON db.* TO 'u'@'%'"),
            Statement::Grant {
                privileges: vec![Privilege::References],
                level: PrivLevel::Database("db".into()),
                account: Account {
                    user: "u".into(),
                    host: "%".into()
                },
                grant_option: false
            }
        );
    }
}
