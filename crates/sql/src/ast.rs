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
        db: Option<String>,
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
    /// A scalar subquery: `(SELECT ...)`.
    Subquery(Box<Select>),
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        select: Box<Select>,
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        expr: Box<Expr>,
        select: Box<Select>,
        negated: bool,
    },
    /// `expr op {ANY | SOME | ALL} (SELECT ...)`; `SOME` is `Any`.
    Quantified {
        op: BinaryOp,
        quantifier: Quantifier,
        expr: Box<Expr>,
        select: Box<Select>,
    },
    /// `CASE [operand] WHEN .. THEN .. [ELSE ..] END`; `operand` is set for
    /// the simple form.
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_: Option<Box<Expr>>,
    },
    /// `CAST(expr AS target)` or `CONVERT(expr, target)`; also the typed
    /// literals `DATE '...'` and `TIMESTAMP '...'`.
    Cast {
        expr: Box<Expr>,
        target: CastType,
    },
    /// `INTERVAL value unit`: only an operand of `+`/`-` or a function argument.
    Interval {
        value: Box<Expr>,
        unit: IntervalUnit,
    },
    /// `EXTRACT(unit FROM expr)`.
    Extract {
        unit: IntervalUnit,
        expr: Box<Expr>,
    },
    /// `TRIM([BOTH | LEADING | TRAILING] [remove] FROM expr)` or `TRIM(expr)`.
    Trim {
        mode: TrimMode,
        remove: Option<Box<Expr>>,
        expr: Box<Expr>,
    },
}

/// The target type of `CAST`/`CONVERT` (`FLOAT` and `REAL` are `Double`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastType {
    Signed,
    Char(Option<u32>),
    Date,
    DateTime,
    Double,
}

/// A unit of `INTERVAL` and `EXTRACT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntervalUnit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl IntervalUnit {
    /// The unit's name, lowercase.
    pub fn name(self) -> &'static str {
        match self {
            IntervalUnit::Second => "second",
            IntervalUnit::Minute => "minute",
            IntervalUnit::Hour => "hour",
            IntervalUnit::Day => "day",
            IntervalUnit::Week => "week",
            IntervalUnit::Month => "month",
            IntervalUnit::Quarter => "quarter",
            IntervalUnit::Year => "year",
        }
    }

    /// The unit named `name` (any case).
    pub fn from_name(name: &str) -> Option<IntervalUnit> {
        [
            IntervalUnit::Second,
            IntervalUnit::Minute,
            IntervalUnit::Hour,
            IntervalUnit::Day,
            IntervalUnit::Week,
            IntervalUnit::Month,
            IntervalUnit::Quarter,
            IntervalUnit::Year,
        ]
        .into_iter()
        .find(|u| u.name().eq_ignore_ascii_case(name))
    }
}

/// Which ends `TRIM` removes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    Both,
    Leading,
    Trailing,
}

/// The quantifier of a quantified comparison (`SOME` is `Any`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
}

/// A table name, optionally qualified by its database: `[db.]name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableName {
    pub db: Option<String>,
    pub name: String,
}

impl TableName {
    /// An unqualified table name.
    pub fn bare(name: impl Into<String>) -> TableName {
        TableName {
            db: None,
            name: name.into(),
        }
    }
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

/// Where `ADD`/`MODIFY`/`CHANGE COLUMN` places a column.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnPosition {
    First,
    After(String),
}

/// The `ALGORITHM=` clause of `ALTER TABLE`, ordered by how much work it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlterAlgorithm {
    Default,
    Instant,
    Inplace,
    Copy,
}

/// The `LOCK=` clause of `ALTER TABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterLock {
    Default,
    None,
    Shared,
    Exclusive,
}

/// One comma-separated change of an `ALTER TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterItem {
    /// `position: None` means at the end.
    AddColumn {
        def: ColumnDef,
        position: Option<ColumnPosition>,
    },
    DropColumn(String),
    /// `position: None` means the column stays in place.
    ModifyColumn {
        def: ColumnDef,
        position: Option<ColumnPosition>,
    },
    ChangeColumn {
        old: String,
        def: ColumnDef,
        position: Option<ColumnPosition>,
    },
    RenameColumn {
        from: String,
        to: String,
    },
    SetDefault {
        column: String,
        default: Expr,
    },
    DropDefault(String),
    AddIndex {
        name: Option<String>,
        unique: bool,
        columns: Vec<String>,
    },
    AddPrimaryKey(Vec<String>),
    DropIndex(String),
    DropPrimaryKey,
    RenameIndex {
        from: String,
        to: String,
    },
    RenameTable(TableName),
    AddForeignKey(ForeignKeyClause),
    DropForeignKey(String),
    AutoIncrement(u64),
    Algorithm(AlterAlgorithm),
    Lock(AlterLock),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub name: TableName,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    /// Columns of each table-level `PRIMARY KEY (...)` clause, in order.
    /// More than one clause is kept so the engine can reject it (1068).
    pub primary_keys: Vec<Vec<String>>,
    /// Index clauses in source order; a column-level `UNIQUE` is recorded as
    /// an unnamed unique clause on that column when its definition is parsed.
    pub indexes: Vec<IndexClause>,
    /// Table-level `FOREIGN KEY` clauses in source order.
    pub foreign_keys: Vec<ForeignKeyClause>,
}

/// A referential action of `ON DELETE` / `ON UPDATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefAction {
    Restrict,
    Cascade,
    SetNull,
    NoAction,
    SetDefault,
}

/// A `FOREIGN KEY` clause of `CREATE TABLE` or `ALTER TABLE ... ADD`.
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKeyClause {
    /// The `CONSTRAINT symbol`.
    pub name: Option<String>,
    /// The index name written after `FOREIGN KEY`.
    pub index_name: Option<String>,
    pub columns: Vec<String>,
    pub parent: TableName,
    pub parent_columns: Vec<String>,
    /// `NoAction` when omitted.
    pub on_delete: RefAction,
    pub on_update: RefAction,
    /// A `MATCH` clause was written (the engine refuses any).
    pub has_match: bool,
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
    pub table: TableName,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`, `t.*` or `db.t.*`.
    Wildcard {
        db: Option<String>,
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
    pub source: TableSource,
    pub alias: Option<String>,
}

/// What a `FROM` item reads: a named table or a derived table `(SELECT ...)`.
#[derive(Debug, Clone, PartialEq)]
pub enum TableSource {
    Named(TableName),
    Derived(Box<Select>),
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
    pub table: TableName,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
}

/// The rows an `INSERT` writes.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<Select>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: TableName,
    pub assignments: Vec<(String, Expr)>,
    pub selection: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: TableName,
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
    pub tables: Vec<TableName>,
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
    References,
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
        names: Vec<TableName>,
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
    /// `ALTER TABLE t item [, item ...]`; `items` is empty for a bare `ALTER TABLE t`.
    AlterTable {
        table: TableName,
        items: Vec<AlterItem>,
    },
    /// `RENAME TABLE a TO b [, c TO d ...]`.
    RenameTable(Vec<(TableName, TableName)>),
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
    Describe(TableName),
    ShowCreateTable(TableName),
    CreateIndex(CreateIndex),
    DropIndex {
        name: String,
        table: TableName,
    },
    ShowIndex(TableName),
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

impl From<&str> for TableName {
    fn from(name: &str) -> TableName {
        TableName::bare(name)
    }
}
