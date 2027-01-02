//! The session-context SQL a MySQL client sends on its own: system variables
//! (`@@name`, `SET name = value`), `SET NAMES`, `USE`, `SHOW DATABASES` and
//! the session functions (`VERSION()`, `DATABASE()`, `LAST_INSERT_ID()`...).
//!
//! A query reads them through `rewrite_session_exprs`, which replaces each
//! one by a literal before planning, so the planner and the evaluator never
//! see them.

use rustql_sql::{
    DataType, Expr, IsolationLevel, IsolationScope, Join, Literal, OrderItem, Select, SelectItem,
    SetAssignment, Statement, TableRef, TableSource, TableWithJoins, VarScope,
};

use crate::database::QueryResult;
use crate::error::{Error, Result};
use crate::eval::{Scope, eval};
use crate::query::aggregate::map_expr;
use crate::query::exec::{DEFAULT_BATCH_SIZE, MAX_BATCH_SIZE};
use crate::query::subquery::has_subquery;
use crate::session::{Exec, check_isolation, unsupported};
use crate::value::Value;
use std::time::Duration;

/// The server version (`@@version`, `VERSION()`).
pub(crate) const SERVER_VERSION: &str = "8.0.30-RustQL";

/// The one user (`USER()`, `CURRENT_USER()`).
const USER: &str = "root@localhost";

/// `@@wait_timeout`'s default, in seconds.
pub(crate) const DEFAULT_WAIT_TIMEOUT: u64 = 28800;

/// `@@innodb_lock_wait_timeout`'s default and range, in seconds.
const MAX_LOCK_WAIT_TIMEOUT_SECS: i64 = 1_073_741_824;

/// The character sets `SET NAMES` accepts (all of them handled as utf8mb4).
const CHARSETS: [&str; 5] = ["utf8", "utf8mb3", "utf8mb4", "latin1", "default"];

/// What the session functions and session variables read, built by
/// `Exec::session_ctx`.
pub(crate) struct SessionCtx<'a> {
    pub(crate) autocommit: bool,
    pub(crate) isolation: IsolationLevel,
    /// The database `USE` selected, as written there.
    pub(crate) current_db: Option<&'a str>,
    pub(crate) connection_id: u64,
    pub(crate) user: &'a str,
    pub(crate) current_user: &'a str,
    pub(crate) last_insert_id: u64,
    pub(crate) wait_timeout: u64,
    pub(crate) lock_wait_timeout: u64,
    /// `@@global.innodb_lock_wait_timeout`, in seconds.
    pub(crate) global_lock_wait_timeout: u64,
    /// `@@innodb_stats_auto_recalc` (global only).
    pub(crate) stats_auto_recalc: bool,
    pub(crate) vectorized: bool,
    pub(crate) batch_size: usize,
    pub(crate) foreign_key_checks: bool,
}

/// The variables only `SET GLOBAL` sets (any other `SET GLOBAL` is refused
/// with ERROR 1227).
const GLOBAL_ONLY: [&str; 1] = ["innodb_stats_auto_recalc"];

/// Session variables `SET GLOBAL` sets too (the server-wide value new
/// sessions start from).
const ALSO_GLOBAL: [&str; 1] = ["innodb_lock_wait_timeout"];

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn isolation_name(level: IsolationLevel) -> &'static str {
    match level {
        IsolationLevel::RepeatableRead => "REPEATABLE-READ",
        IsolationLevel::ReadCommitted => "READ-COMMITTED",
        IsolationLevel::ReadUncommitted => "READ-UNCOMMITTED",
        IsolationLevel::Serializable => "SERIALIZABLE",
    }
}

fn int(n: u64) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// The value of system variable `name` (lowercased) in `scope`, or `None`
/// if there is no such variable. The global value of a variable a session
/// can set is its default.
fn read_var(scope: VarScope, name: &str, ctx: &SessionCtx<'_>) -> Option<Value> {
    let session = scope == VarScope::Session;
    Some(match name {
        "version" => text(SERVER_VERSION),
        "version_comment" => text("RustQL"),
        "autocommit" => Value::Int(i64::from(!session || ctx.autocommit)),
        "transaction_isolation" | "tx_isolation" => text(isolation_name(if session {
            ctx.isolation
        } else {
            IsolationLevel::RepeatableRead
        })),
        "sql_mode" => text(""),
        "max_allowed_packet" => Value::Int(67_108_864),
        "character_set_client"
        | "character_set_connection"
        | "character_set_results"
        | "character_set_server"
        | "character_set_database" => text("utf8mb4"),
        "collation_connection" | "collation_server" | "collation_database" => {
            text("utf8mb4_general_ci")
        }
        "lower_case_table_names" => Value::Int(0),
        "time_zone" => text("SYSTEM"),
        "system_time_zone" => text("UTC"),
        "wait_timeout" => int(if session {
            ctx.wait_timeout
        } else {
            DEFAULT_WAIT_TIMEOUT
        }),
        "innodb_lock_wait_timeout" => int(if session {
            ctx.lock_wait_timeout
        } else {
            ctx.global_lock_wait_timeout
        }),
        "innodb_stats_auto_recalc" => Value::Int(i64::from(ctx.stats_auto_recalc)),
        "rustql_vectorized" => Value::Int(i64::from(!session || ctx.vectorized)),
        "foreign_key_checks" => Value::Int(i64::from(!session || ctx.foreign_key_checks)),
        "rustql_batch_size" => int(if session {
            ctx.batch_size as u64
        } else {
            DEFAULT_BATCH_SIZE as u64
        }),
        "interactive_timeout" => int(DEFAULT_WAIT_TIMEOUT),
        "net_write_timeout" => Value::Int(60),
        "auto_increment_increment" => Value::Int(1),
        "license" => text("MIT"),
        _ => return None,
    })
}

/// The type of system variable `name` (lowercased) in `scope`: `Text` or
/// `BigInt`, by the kind of its value; `None` if there is no such variable.
pub(crate) fn var_type(scope: VarScope, name: &str) -> Option<DataType> {
    // Only the kind of the value is read: any session's will do.
    let ctx = SessionCtx {
        autocommit: true,
        isolation: IsolationLevel::RepeatableRead,
        current_db: None,
        connection_id: 0,
        user: USER,
        current_user: USER,
        last_insert_id: 0,
        wait_timeout: DEFAULT_WAIT_TIMEOUT,
        lock_wait_timeout: 0,
        global_lock_wait_timeout: 0,
        stats_auto_recalc: true,
        vectorized: true,
        batch_size: DEFAULT_BATCH_SIZE,
        foreign_key_checks: true,
    };
    Some(match read_var(scope, name, &ctx)? {
        Value::Text(_) => DataType::Text,
        _ => DataType::BigInt,
    })
}

fn unknown_variable(name: &str) -> Error {
    Error::sql(1193, format!("Unknown system variable '{name}'"))
}

/// The value of a session function call (no arguments), or `None` if
/// `name` is not one.
fn session_function(name: &str, ctx: &SessionCtx<'_>) -> Option<Value> {
    Some(match name.to_ascii_uppercase().as_str() {
        "VERSION" => text(SERVER_VERSION),
        "DATABASE" | "SCHEMA" => ctx.current_db.map_or(Value::Null, text),
        "CONNECTION_ID" => int(ctx.connection_id),
        "LAST_INSERT_ID" => int(ctx.last_insert_id),
        "USER" => text(ctx.user),
        "CURRENT_USER" => text(ctx.current_user),
        _ => return None,
    })
}

fn literal(v: Value) -> Expr {
    Expr::Literal(match v {
        Value::Int(i) => Literal::Int(i),
        Value::Double(d) => Literal::Double(d),
        Value::Text(s) => Literal::Str(s),
        // Session values are never anything else.
        _ => Literal::Null,
    })
}

/// `e` with every system variable and session function replaced by its
/// value, in its subqueries too; ERROR 1193 for an unknown variable. Any
/// other function is kept.
fn rewrite_expr(e: &Expr, ctx: &SessionCtx<'_>) -> Result<Expr> {
    let sub = |s: &Select| rewrite_session_exprs(s, ctx).map(Box::new);
    map_expr(e, &mut |x| match x {
        Expr::SysVar { scope, name } => read_var(*scope, name, ctx)
            .map(|v| Some(literal(v)))
            .ok_or_else(|| unknown_variable(name)),
        Expr::Function { name, args } if args.is_empty() => {
            Ok(session_function(name, ctx).map(literal))
        }
        Expr::Subquery(s) => Ok(Some(Expr::Subquery(sub(s)?))),
        Expr::Exists { select, negated } => Ok(Some(Expr::Exists {
            select: sub(select)?,
            negated: *negated,
        })),
        Expr::InSubquery {
            expr,
            select,
            negated,
        } => Ok(Some(Expr::InSubquery {
            expr: Box::new(rewrite_expr(expr, ctx)?),
            select: sub(select)?,
            negated: *negated,
        })),
        Expr::Quantified {
            op,
            quantifier,
            expr,
            select,
        } => Ok(Some(Expr::Quantified {
            op: op.clone(),
            quantifier: *quantifier,
            expr: Box::new(rewrite_expr(expr, ctx)?),
            select: sub(select)?,
        })),
        _ => Ok(None),
    })
}

fn rewrite_opt(e: Option<&Expr>, ctx: &SessionCtx<'_>) -> Result<Option<Expr>> {
    e.map(|e| rewrite_expr(e, ctx)).transpose()
}

/// A copy of `sel` with every system variable (`@@name`) and session
/// function call (`VERSION()`, `DATABASE()`, `SCHEMA()`, `CONNECTION_ID()`,
/// `LAST_INSERT_ID()`, `USER()`, `CURRENT_USER()`, no arguments, any case)
/// replaced by a literal of its value. Column headers stay as written: a
/// changed select item without an alias gets its source text as alias (a
/// bare string literal would otherwise be headed by its value). ERROR 1193
/// for an unknown variable.
pub(crate) fn rewrite_session_exprs(sel: &Select, ctx: &SessionCtx<'_>) -> Result<Select> {
    let items = sel
        .items
        .iter()
        .map(|item| {
            Ok(match item {
                SelectItem::Wildcard { .. } => item.clone(),
                SelectItem::Expr { expr, alias, text } => {
                    let new = rewrite_expr(expr, ctx)?;
                    let alias = match alias {
                        None if new != *expr => Some(text.clone()),
                        _ => alias.clone(),
                    };
                    SelectItem::Expr {
                        expr: new,
                        alias,
                        text: text.clone(),
                    }
                }
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let from = sel
        .from
        .iter()
        .map(|twj| {
            let joins = twj
                .joins
                .iter()
                .map(|j| {
                    Ok(Join {
                        kind: j.kind,
                        table: rewrite_table(&j.table, ctx)?,
                        on: rewrite_opt(j.on.as_ref(), ctx)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(TableWithJoins {
                base: rewrite_table(&twj.base, ctx)?,
                joins,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let group_by = sel
        .group_by
        .iter()
        .map(|e| rewrite_expr(e, ctx))
        .collect::<Result<Vec<_>>>()?;
    let order_by = sel
        .order_by
        .iter()
        .map(|o| {
            Ok(OrderItem {
                expr: rewrite_expr(&o.expr, ctx)?,
                desc: o.desc,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Select {
        distinct: sel.distinct,
        items,
        from,
        selection: rewrite_opt(sel.selection.as_ref(), ctx)?,
        group_by,
        having: rewrite_opt(sel.having.as_ref(), ctx)?,
        order_by,
        limit: sel.limit,
        offset: sel.offset,
        lock: sel.lock,
    })
}

/// `t` with a derived table's query rewritten by `rewrite_session_exprs`.
fn rewrite_table(t: &TableRef, ctx: &SessionCtx<'_>) -> Result<TableRef> {
    Ok(match &t.source {
        TableSource::Derived(sel) => TableRef {
            source: TableSource::Derived(Box::new(rewrite_session_exprs(sel, ctx)?)),
            alias: t.alias.clone(),
        },
        TableSource::Named(_) => t.clone(),
    })
}

/// `SET NAMES cs` / `SET CHARACTER SET cs`: a no-op for the character sets
/// the server takes (everything is utf8mb4), else ERROR 1115.
pub(crate) fn set_names(charset: &str) -> Result<()> {
    if CHARSETS.contains(&charset.to_ascii_lowercase().as_str()) {
        Ok(())
    } else {
        Err(Error::sql(
            1115,
            format!("Unknown character set: '{charset}'"),
        ))
    }
}

/// What one validated `SET` assignment does.
enum SetAction {
    Autocommit(bool),
    Isolation(IsolationLevel),
    WaitTimeout(u64),
    LockWaitTimeout(u64),
    GlobalLockWaitTimeout(u64),
    StatsAutoRecalc(bool),
    Vectorized(bool),
    ForeignKeyChecks(bool),
    BatchSize(usize),
    /// A known variable the server accepts and ignores.
    Ignore,
}

fn cannot_set(name: &str, v: &Value) -> Error {
    Error::sql(
        1231,
        format!("Variable '{name}' can't be set to the value of '{v}'"),
    )
}

/// The value of a boolean variable: 0, 1, ON, OFF, TRUE or FALSE (any
/// case), else ERROR 1231.
fn bool_value(name: &str, v: &Value) -> Result<bool> {
    match v {
        Value::Int(0) => Ok(false),
        Value::Int(1) => Ok(true),
        Value::Text(s) if s.eq_ignore_ascii_case("ON") || s.eq_ignore_ascii_case("TRUE") => {
            Ok(true)
        }
        Value::Text(s) if s.eq_ignore_ascii_case("OFF") || s.eq_ignore_ascii_case("FALSE") => {
            Ok(false)
        }
        _ => Err(cannot_set(name, v)),
    }
}

/// Validates the value of a variable assignment.
fn set_action(name: &str, v: &Value) -> Result<SetAction> {
    match name {
        "autocommit" => Ok(SetAction::Autocommit(bool_value(name, v)?)),
        "innodb_stats_auto_recalc" => Ok(SetAction::StatsAutoRecalc(bool_value(name, v)?)),
        "rustql_vectorized" => Ok(SetAction::Vectorized(bool_value(name, v)?)),
        "foreign_key_checks" => Ok(SetAction::ForeignKeyChecks(bool_value(name, v)?)),
        "rustql_batch_size" => match v {
            Value::Int(n) if (1..=MAX_BATCH_SIZE as i64).contains(n) => {
                Ok(SetAction::BatchSize(n.unsigned_abs() as usize))
            }
            _ => Err(cannot_set(name, v)),
        },
        "transaction_isolation" | "tx_isolation" => {
            let level = match v {
                Value::Text(s) => [
                    IsolationLevel::RepeatableRead,
                    IsolationLevel::ReadCommitted,
                    IsolationLevel::ReadUncommitted,
                    IsolationLevel::Serializable,
                ]
                .into_iter()
                .find(|l| s.eq_ignore_ascii_case(isolation_name(*l))),
                _ => None,
            };
            let level = level.ok_or_else(|| cannot_set(name, v))?;
            check_isolation(level)?;
            Ok(SetAction::Isolation(level))
        }
        "wait_timeout" => match v {
            Value::Int(n) if *n >= 1 => Ok(SetAction::WaitTimeout(n.unsigned_abs())),
            _ => Err(cannot_set(name, v)),
        },
        "innodb_lock_wait_timeout" => match v {
            Value::Int(n) if (1..=MAX_LOCK_WAIT_TIMEOUT_SECS).contains(n) => {
                Ok(SetAction::LockWaitTimeout(n.unsigned_abs()))
            }
            _ => Err(cannot_set(name, v)),
        },
        _ => Ok(SetAction::Ignore),
    }
}

impl Exec<'_> {
    /// The session values the session functions and variables read.
    pub(crate) fn session_ctx(&self) -> SessionCtx<'_> {
        SessionCtx {
            autocommit: self.st.autocommit,
            isolation: self.st.isolation,
            current_db: self.st.current_db.as_deref(),
            connection_id: self.st.connection_id.unwrap_or(self.st.id),
            user: self.st.user_values.as_ref().map_or(USER, |v| v.0.as_str()),
            current_user: self.st.user_values.as_ref().map_or(USER, |v| v.1.as_str()),
            last_insert_id: self.st.last_insert_id,
            wait_timeout: self.st.wait_timeout,
            lock_wait_timeout: self.st.lock_wait_timeout.as_secs(),
            global_lock_wait_timeout: self.shared.globals.lock_wait_timeout().as_secs(),
            stats_auto_recalc: self.shared.recalc.auto(),
            vectorized: self.st.vectorized,
            batch_size: self.st.batch_size,
            foreign_key_checks: self.st.foreign_key_checks,
        }
    }

    /// `SET [SESSION|GLOBAL] name = value, ...`: every assignment is
    /// validated before any is applied, so a failed statement changes
    /// nothing. ERROR 1193 for an unknown variable, 1227 for `SET GLOBAL`
    /// of a session variable, 1229 for `SET [SESSION]` of a global-only
    /// one (`GLOBAL_ONLY`), 1231 for a bad value. Values are constant
    /// expressions (no columns); a bare word as the whole value is the
    /// string of its text.
    pub(crate) fn set_variables(&mut self, list: &[SetAssignment]) -> Result<()> {
        let mut actions = Vec::with_capacity(list.len());
        {
            let ctx = self.session_ctx();
            for a in list {
                if read_var(VarScope::Session, &a.name, &ctx).is_none() {
                    return Err(unknown_variable(&a.name));
                }
                let global_only = GLOBAL_ONLY.contains(&a.name.as_str());
                if global_only && a.scope == VarScope::Session {
                    return Err(Error::sql(
                        1229,
                        format!(
                            "Variable '{}' is a GLOBAL variable and should be set with SET GLOBAL",
                            a.name
                        ),
                    ));
                }
                if !global_only
                    && a.scope == VarScope::Global
                    && !ALSO_GLOBAL.contains(&a.name.as_str())
                {
                    return Err(Error::sql(
                        1227,
                        "Access denied; you need (at least one of) the SUPER privilege(s) for this operation",
                    ));
                }
                if has_subquery(&a.value) {
                    return Err(unsupported("subqueries in SET"));
                }
                let value = match &a.value {
                    // A bare word is the string of its text, as in MySQL
                    // (`SET sql_mode = TRADITIONAL`).
                    Expr::Column {
                        table: None, name, ..
                    } => Value::Text(name.clone()),
                    e => eval(&rewrite_expr(e, &ctx)?, &Scope::default(), &[])?,
                };
                let mut action = set_action(&a.name, &value)?;
                if let (SetAction::LockWaitTimeout(n), VarScope::Global) = (&action, a.scope) {
                    action = SetAction::GlobalLockWaitTimeout(*n);
                }
                actions.push(action);
            }
        }
        for action in actions {
            match action {
                SetAction::Autocommit(on) => self.set_autocommit(on)?,
                SetAction::Isolation(level) => {
                    self.set_isolation(IsolationScope::Session, level)?;
                }
                SetAction::WaitTimeout(n) => self.st.wait_timeout = n,
                SetAction::LockWaitTimeout(n) => {
                    self.st.lock_wait_timeout = Duration::from_secs(n);
                }
                SetAction::GlobalLockWaitTimeout(n) => {
                    self.shared
                        .globals
                        .set_lock_wait_timeout(Duration::from_secs(n));
                }
                SetAction::StatsAutoRecalc(on) => self.shared.recalc.set_auto(on),
                SetAction::Vectorized(on) => self.st.vectorized = on,
                SetAction::ForeignKeyChecks(on) => self.st.foreign_key_checks = on,
                SetAction::BatchSize(n) => self.st.batch_size = n,
                SetAction::Ignore => {}
            }
        }
        Ok(())
    }

    /// `USE name`: the database's own name, compared case-insensitively,
    /// becomes the current one; else ERROR 1049.
    pub(crate) fn use_db(&mut self, name: &str) -> Result<()> {
        if !name.eq_ignore_ascii_case(&self.shared.name) {
            return Err(Error::sql(1049, format!("Unknown database '{name}'")));
        }
        self.st.current_db = Some(name.to_string());
        Ok(())
    }

    /// The database statements, as the single-database shell answers them:
    /// `SHOW DATABASES` and `SHOW CREATE DATABASE` for the one database, the
    /// rest need the server. `None` for any other statement.
    pub(crate) fn database_statement(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        let needs_server = |what: &str| {
            Some(Err(Error::sql(
                1105,
                format!("{what} needs the server (--serve)"),
            )))
        };
        match stmt {
            Statement::ShowDatabases { like } => Some(Ok(self.show_databases(like.as_deref()))),
            Statement::ShowCreateDatabase {
                name,
                if_not_exists,
            } => Some(self.show_create_database(name, *if_not_exists)),
            Statement::CreateDatabase { .. } => needs_server("CREATE DATABASE"),
            Statement::DropDatabase { .. } => needs_server("DROP DATABASE"),
            Statement::RenameDatabase { .. } => needs_server("RENAME DATABASE"),
            Statement::ShowDatabaseStatus { .. } => needs_server("SHOW DATABASE STATUS"),
            Statement::CreateUser { .. } => needs_server("CREATE USER"),
            Statement::DropUser { .. } => needs_server("DROP USER"),
            Statement::AlterUserPassword { .. } => needs_server("ALTER USER"),
            Statement::RenameUser { .. } => needs_server("RENAME USER"),
            Statement::SetPassword { .. } => needs_server("SET PASSWORD"),
            Statement::Grant { .. } => needs_server("GRANT"),
            Statement::Revoke { .. } | Statement::RevokeAll { .. } => needs_server("REVOKE"),
            Statement::ShowGrants { .. } => needs_server("SHOW GRANTS"),
            Statement::FlushPrivileges => needs_server("FLUSH PRIVILEGES"),
            _ => None,
        }
    }

    /// `SHOW DATABASES [LIKE 'pat']`: the one database, if it matches
    /// (case-insensitively).
    fn show_databases(&self, like: Option<&str>) -> QueryResult {
        let name = &self.shared.name;
        let hit = like.is_none_or(|p| crate::eval::like(&name.to_lowercase(), &p.to_lowercase()));
        QueryResult::Rows {
            columns: vec!["Database".to_string()],
            rows: if hit { vec![vec![text(name)]] } else { vec![] },
        }
    }

    /// `SHOW CREATE DATABASE name`: the database's own name, compared
    /// case-insensitively; else ERROR 1049. `IF NOT EXISTS` shows in the text.
    fn show_create_database(&self, name: &str, if_not_exists: bool) -> Result<QueryResult> {
        let own = &self.shared.name;
        if !name.eq_ignore_ascii_case(own) {
            return Err(Error::sql(1049, format!("Unknown database '{name}'")));
        }
        Ok(create_database_result(own, if_not_exists))
    }
}

/// The `SHOW CREATE DATABASE` result for the database `name` (its stored
/// spelling); `IF NOT EXISTS` shows in the text when asked.
pub(crate) fn create_database_result(name: &str, if_not_exists: bool) -> QueryResult {
    QueryResult::Rows {
        columns: vec!["Database".to_string(), "Create Database".to_string()],
        rows: vec![vec![
            text(name),
            text(&format!(
                "CREATE DATABASE {}`{}` /*!40100 DEFAULT CHARACTER SET utf8mb4 */",
                if if_not_exists { "IF NOT EXISTS " } else { "" },
                name.replace('`', "``")
            )),
        ]],
    }
}

#[cfg(test)]
mod tests {
    use crate::database::{Database, QueryResult};
    use crate::error::Error;
    use crate::test_util::tmp;
    use crate::value::Value;

    fn one(db: &mut Database, sql: &str) -> QueryResult {
        db.execute(sql).unwrap().pop().unwrap()
    }

    #[test]
    fn header_is_the_variable_as_written() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(
            one(
                &mut db,
                "SELECT @@Version_Comment, @@GLOBAL.max_allowed_packet"
            ),
            QueryResult::Rows {
                columns: vec![
                    "@@Version_Comment".into(),
                    "@@GLOBAL.max_allowed_packet".into()
                ],
                rows: vec![vec![Value::Text("RustQL".into()), Value::Int(67_108_864)]],
            }
        );
    }

    #[test]
    fn failed_multi_assignment_changes_nothing() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let wait = |db: &mut Database| match one(db, "SELECT @@wait_timeout") {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            db.execute("SET wait_timeout = 5, nope = 1")
                .unwrap_err()
                .to_string(),
            "ERROR 1193: Unknown system variable 'nope'"
        );
        assert_eq!(wait(&mut db), vec![vec![Value::Int(28800)]]);
        // A bad value after a good autocommit change: autocommit stays on.
        assert!(db.execute("SET autocommit = 0, wait_timeout = 0").is_err());
        assert_eq!(
            one(&mut db, "SELECT @@autocommit"),
            QueryResult::Rows {
                columns: vec!["@@autocommit".into()],
                rows: vec![vec![Value::Int(1)]],
            }
        );
        assert!(!db.in_transaction());
    }

    #[test]
    fn session_lock_wait_timeout_bounds_schema_lock_wait() {
        use std::time::{Duration, Instant};
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        assert_eq!(
            one(&mut db, "SELECT @@innodb_lock_wait_timeout"),
            QueryResult::Rows {
                columns: vec!["@@innodb_lock_wait_timeout".into()],
                rows: vec![vec![Value::Int(50)]],
            }
        );
        // The shared value is only the starting point of a new session.
        db.set_lock_wait_timeout(Duration::from_secs(30));
        let mut a = db.session();
        a.execute("BEGIN; SELECT * FROM t").unwrap();
        let mut b = db.session();
        b.execute("SET innodb_lock_wait_timeout = 1").unwrap();
        let start = Instant::now();
        let e = b.execute("CREATE INDEX ix ON t (v)").unwrap_err();
        assert_eq!(
            e.to_string(),
            "ERROR 1205: Lock wait timeout exceeded; try restarting transaction"
        );
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(900) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        // A session that did not set it keeps the shared value.
        let mut c = db.session();
        let r = c
            .execute("SELECT @@innodb_lock_wait_timeout")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            r,
            QueryResult::Rows {
                columns: vec!["@@innodb_lock_wait_timeout".into()],
                rows: vec![vec![Value::Int(30)]],
            }
        );
    }

    #[test]
    fn set_lock_wait_timeout_after_open_applies_to_default_session() {
        use std::time::{Duration, Instant};
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        // A session opened before the call keeps its own value.
        let mut before = db.session();
        db.set_lock_wait_timeout(Duration::from_millis(300));
        let r = before
            .execute("SELECT @@innodb_lock_wait_timeout")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            r,
            QueryResult::Rows {
                columns: vec!["@@innodb_lock_wait_timeout".into()],
                rows: vec![vec![Value::Int(50)]],
            }
        );
        drop(before);
        // Another session's open transaction (its shared schema lock) makes
        // the default session's DDL wait.
        let owner = db.shared.next_session_id();
        db.shared
            .schema
            .lock_shared(owner, Duration::from_secs(1))
            .unwrap();
        let start = Instant::now();
        let e = db.execute("CREATE INDEX ix ON t (v)").unwrap_err();
        let waited = start.elapsed();
        db.shared.schema.unlock_shared(owner);
        assert_eq!(
            e.to_string(),
            "ERROR 1205: Lock wait timeout exceeded; try restarting transaction"
        );
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
        db.execute("CREATE INDEX ix ON t (v)").unwrap();
        // A SET in the default session wins over later shared changes.
        db.execute("SET innodb_lock_wait_timeout = 7").unwrap();
        db.set_lock_wait_timeout(Duration::from_millis(300));
        assert_eq!(
            one(&mut db, "SELECT @@innodb_lock_wait_timeout"),
            QueryResult::Rows {
                columns: vec!["@@innodb_lock_wait_timeout".into()],
                rows: vec![vec![Value::Int(7)]],
            }
        );
    }

    fn val(db: &mut Database, sql: &str) -> Value {
        match one(db, sql) {
            QueryResult::Rows { mut rows, .. } => rows.pop().unwrap().pop().unwrap(),
            other => panic!("{other:?}"),
        }
    }

    fn err(db: &mut Database, sql: &str) -> String {
        db.execute(sql).unwrap_err().code().to_string()
    }

    #[test]
    fn vectorized_switch_reads_and_sets() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_vectorized"), Value::Int(1));
        db.execute("SET rustql_vectorized = OFF").unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_vectorized"), Value::Int(0));
        db.execute("SET rustql_vectorized = 1").unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_vectorized"), Value::Int(1));
        assert_eq!(err(&mut db, "SET rustql_vectorized = 'maybe'"), "1231");
        assert_eq!(err(&mut db, "SET GLOBAL rustql_vectorized = OFF"), "1227");
        db.execute("SET rustql_vectorized = OFF").unwrap();
        assert_eq!(
            val(&mut db, "SELECT @@global.rustql_vectorized"),
            Value::Int(1)
        );
    }

    #[test]
    fn batch_size_reads_sets_and_bounds() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_batch_size"), Value::Int(1024));
        db.execute("SET rustql_batch_size = 7").unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_batch_size"), Value::Int(7));
        assert_eq!(err(&mut db, "SET rustql_batch_size = 0"), "1231");
        assert_eq!(err(&mut db, "SET rustql_batch_size = 65537"), "1231");
        db.execute("SET rustql_batch_size = 65536").unwrap();
        assert_eq!(
            val(&mut db, "SELECT @@rustql_batch_size"),
            Value::Int(65536)
        );
        db.execute("SET rustql_batch_size = 1").unwrap();
        assert_eq!(val(&mut db, "SELECT @@rustql_batch_size"), Value::Int(1));
        assert_eq!(err(&mut db, "SET GLOBAL rustql_batch_size = 2"), "1227");
    }

    #[test]
    fn switch_is_per_session() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut a = db.session();
        let mut b = db.session();
        a.execute("SET rustql_vectorized = OFF").unwrap();
        let read = |s: &mut crate::session::Session| match s
            .execute("SELECT @@rustql_vectorized")
            .unwrap()
            .pop()
            .unwrap()
        {
            QueryResult::Rows { mut rows, .. } => rows.pop().unwrap().pop().unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(read(&mut a), Value::Int(0));
        assert_eq!(read(&mut b), Value::Int(1));
    }

    #[test]
    fn sqlstates() {
        let state = |code| Error::sql(code, "x").sqlstate();
        assert_eq!(state(1146), "42S02");
        assert_eq!(state(1062), "23000");
        assert_eq!(state(1193), "HY000");
        assert_eq!(state(9999), "HY000");
        let parse = rustql_sql::parse("SELEC 1").unwrap_err();
        let e = Error::from(parse);
        assert_eq!((e.code(), e.sqlstate()), (1064, "42000"));
    }

    #[test]
    fn session_accessors() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        assert!(s.autocommit());
        assert_eq!(s.wait_timeout(), 28800);
        assert!(s.id() > 0);
        s.execute("SET autocommit = OFF, wait_timeout = 60")
            .unwrap();
        assert!(!s.autocommit());
        assert_eq!(s.wait_timeout(), 60);
        assert_eq!(
            s.select_db("nope").unwrap_err().to_string(),
            "ERROR 1049: Unknown database 'nope'"
        );
        s.select_db(&db.name().to_uppercase()).unwrap();
        let r = s.execute("SELECT DATABASE()").unwrap().pop().unwrap();
        assert_eq!(
            r,
            QueryResult::Rows {
                columns: vec!["DATABASE()".into()],
                rows: vec![vec![Value::Text(db.name().to_uppercase())]],
            }
        );
    }

    #[test]
    fn stmt_insert_id_is_per_statement() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        s.execute("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)")
            .unwrap();
        s.execute("INSERT INTO t (v) VALUES (1), (2)").unwrap();
        assert_eq!(s.stmt_insert_id(), 1);
        s.execute("INSERT INTO t (id, v) VALUES (7, 3)").unwrap();
        assert_eq!(s.stmt_insert_id(), 0);
        s.execute("SELECT 1").unwrap();
        assert_eq!(s.stmt_insert_id(), 0);
    }
}
