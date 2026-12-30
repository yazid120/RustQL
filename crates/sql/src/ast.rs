//! Abstract syntax tree produced by the parser.

#[derive(Debug, Clone, PartialEq)]
pub enum DataType {
    TinyInt,
    Boolean,
    Int,
    BigInt,
    Double,
    Varchar(u32),
    Text,
    Date,
    DateTime,
}

/// A literal value. Integer text beyond the i64 range becomes `Double`.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Int(i64),
    Double(f64),
    Str(String),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum UnaryOp {
    Neg,
    Plus,
    Not,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    NullSafeEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Add,
    Sub,
    Mul,
    Div,
    IntDiv,
    Mod,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Column {
        table: Option<String>,
        name: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    IsBool {
        expr: Box<Expr>,
        value: bool,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    /// `COUNT(*)` has `arg: None`.
    Aggregate {
        func: AggFunc,
        distinct: bool,
        arg: Option<Box<Expr>>,
    },
    /// Any call that is not an aggregate; the engine rejects it (1305).
    Function {
        name: String,
        args: Vec<Expr>,
    },
    /// `@@name`, `@@session.name` or `@@global.name`; `name` is lowercased.
    SysVar {
        scope: VarScope,
        name: String,
    },
}

/// The scope of a system variable (`LOCAL` and no scope mean `Session`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarScope {
    Session,
    Global,
}

/// One `name = value` assignment of a `SET` statement; `name` is lowercased.
#[derive(Debug, Clone, PartialEq)]
pub struct SetAssignment {
    pub scope: VarScope,
    pub name: String,
    pub value: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub default: Option<Expr>,
    pub auto_increment: bool,
    pub primary_key: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    /// Columns of each table-level `PRIMARY KEY (...)` clause, in order.
    /// More than one clause is kept so the engine can reject it (1068).
    pub primary_keys: Vec<Vec<String>>,
    /// Index clauses in source order; a column-level `UNIQUE` is recorded as
    /// an unnamed unique clause on that column when its definition is parsed.
    pub indexes: Vec<IndexClause>,
}

/// An index declared inside `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexClause {
    pub name: Option<String>,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub name: String,
    pub table: String,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard {
        table: Option<String>,
    },
    Expr {
        expr: Expr,
        alias: Option<String>,
        /// Source text of the expression, used as the default column header.
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
    /// `None` only for `Cross`.
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableWithJoins {
    pub base: TableRef,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    /// Comma-separated join chains; empty means no `FROM`.
    pub from: Vec<TableWithJoins>,
    pub selection: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// `FOR UPDATE` / `FOR SHARE` / `LOCK IN SHARE MODE`.
    pub lock: Option<LockClause>,
}

/// A locking read's clause: `FOR {UPDATE | SHARE} [NOWAIT | SKIP LOCKED]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockClause {
    pub mode: LockStrength,
    pub wait: LockWaitPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStrength {
    Share,
    Update,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockWaitPolicy {
    Wait,
    NoWait,
    SkipLocked,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: String,
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Expr>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: String,
    pub assignments: Vec<(String, Expr)>,
    pub selection: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: String,
    pub selection: Option<Expr>,
}

/// A transaction isolation level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    /// One read view per transaction, made at its first consistent read.
    #[default]
    RepeatableRead,
    /// A new read view for each statement.
    ReadCommitted,
    /// Parsed, but refused by the engine (ERROR 1235).
    ReadUncommitted,
    /// Parsed, but refused by the engine (ERROR 1235).
    Serializable,
}

/// How long a `SET TRANSACTION ISOLATION LEVEL` lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationScope {
    /// `SET SESSION TRANSACTION ...`: every later transaction of the session.
    Session,
    /// `SET TRANSACTION ...`: the next transaction only.
    Next,
}

/// `ANALYZE [NO_WRITE_TO_BINLOG | LOCAL] TABLE t[, ...] [<histogram op>]`.
/// A histogram op takes exactly one table.
#[derive(Debug, Clone, PartialEq)]
pub struct Analyze {
    pub tables: Vec<String>,
    pub histogram: Option<HistogramOp>,
}

/// `UPDATE HISTOGRAM ON c[, ...] [WITH n BUCKETS]` or `DROP HISTOGRAM ON c[, ...]`.
#[derive(Debug, Clone, PartialEq)]
pub enum HistogramOp {
    Update {
        columns: Vec<String>,
        buckets: Option<u64>,
    },
    Drop {
        columns: Vec<String>,
    },
}

/// A user account `'user'@'host'`; the host is `%` when omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub user: String,
    pub host: String,
}

/// The object a privilege applies to in `GRANT` / `REVOKE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivLevel {
    /// `*.*`
    Global,
    /// `*`: the current database.
    CurrentDb,
    /// `db.*`
    Database(String),
    /// `[db.]table`
    Table { db: Option<String>, table: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    Select,
    Insert,
    Update,
    Delete,
    Create,
    Drop,
    Alter,
    Index,
    CreateUser,
    Reload,
    Super,
    GrantOption,
    /// `ALL [PRIVILEGES]`.
    All,
    Usage,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable(CreateTable),
    DropTable {
        names: Vec<String>,
        if_exists: bool,
    },
    Insert(Insert),
    Select(Select),
    /// `EXPLAIN [ANALYZE] SELECT ...`.
    Explain {
        analyze: bool,
        select: Select,
    },
    /// `ANALYZE TABLE ...`, including the histogram forms.
    Analyze(Analyze),
    Update(Update),
    Delete(Delete),
    /// `SHOW TABLES [FROM|IN db]`.
    ShowTables {
        from: Option<String>,
    },
    /// `CREATE USER [IF NOT EXISTS] acct [IDENTIFIED BY 'pw']`.
    CreateUser {
        account: Account,
        password: Option<String>,
        if_not_exists: bool,
    },
    /// `DROP USER [IF EXISTS] acct`.
    DropUser {
        account: Account,
        if_exists: bool,
    },
    /// `ALTER USER acct IDENTIFIED BY 'pw'`.
    AlterUserPassword {
        account: Account,
        password: String,
    },
    /// `RENAME USER from TO to`.
    RenameUser {
        from: Account,
        to: Account,
    },
    /// `SET PASSWORD [FOR acct] = 'pw'`.
    SetPassword {
        account: Option<Account>,
        password: String,
    },
    /// `GRANT privs ON level TO acct [WITH GRANT OPTION]`.
    Grant {
        privileges: Vec<Privilege>,
        level: PrivLevel,
        account: Account,
        grant_option: bool,
    },
    /// `REVOKE privs ON level FROM acct`.
    Revoke {
        privileges: Vec<Privilege>,
        level: PrivLevel,
        account: Account,
    },
    /// `REVOKE ALL [PRIVILEGES], GRANT OPTION FROM acct`.
    RevokeAll {
        account: Account,
    },
    /// `SHOW GRANTS [FOR acct]`.
    ShowGrants {
        account: Option<Account>,
    },
    /// `FLUSH PRIVILEGES`.
    FlushPrivileges,
    /// `SHOW DATABASES|SCHEMAS [LIKE 'pat']`.
    ShowDatabases {
        like: Option<String>,
    },
    /// `CREATE DATABASE|SCHEMA [IF NOT EXISTS] name`.
    CreateDatabase {
        name: String,
        if_not_exists: bool,
    },
    /// `DROP DATABASE|SCHEMA [IF EXISTS] name`.
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    /// `RENAME DATABASE|SCHEMA from TO to`.
    RenameDatabase {
        from: String,
        to: String,
    },
    /// `SHOW CREATE DATABASE|SCHEMA [IF NOT EXISTS] name`.
    ShowCreateDatabase {
        name: String,
        if_not_exists: bool,
    },
    /// `SHOW DATABASE STATUS [LIKE 'pat']`.
    ShowDatabaseStatus {
        like: Option<String>,
    },
    /// `USE db`.
    Use(String),
    Describe(String),
    CreateIndex(CreateIndex),
    DropIndex {
        name: String,
        table: String,
    },
    ShowIndex(String),
    /// `BEGIN [WORK]` or `START TRANSACTION`.
    Begin,
    /// `COMMIT [WORK]`.
    Commit,
    /// `ROLLBACK [WORK]`.
    Rollback,
    /// `SET autocommit = 0|1|ON|OFF`.
    SetAutocommit(bool),
    /// `SET [SESSION] TRANSACTION ISOLATION LEVEL <level>`.
    SetIsolation {
        scope: IsolationScope,
        level: IsolationLevel,
    },
    /// `SET [SESSION|GLOBAL|LOCAL] name = expr [, ...]` or `SET @@[scope.]name = expr`
    /// (except a lone `SET autocommit`, which is `SetAutocommit`).
    SetVariables(Vec<SetAssignment>),
    /// `SET NAMES cs [COLLATE c]`, `SET CHARACTER SET cs`, `SET CHARSET cs`.
    SetNames {
        charset: String,
        collation: Option<String>,
    },
}
