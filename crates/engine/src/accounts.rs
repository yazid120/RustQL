//! The grant tables of database `mysql`: creating and validating them,
//! reading them into a `Grants` snapshot, and the root bootstrap.
//!
//! Writes go through SQL on a session of `mysql` (see
//! `Instance::with_accounts`); this module only builds the statements.

use crate::database::QueryResult;
use crate::error::{Error, Result};
use crate::grants::{AccountKey, AccountRow, DbRow, Grants, Level, Priv, PrivSet, TableRow};
use crate::instance::Instance;
use crate::password::hash_password;
use crate::session::Session;
use crate::value::Value;
use rustql_sql::{Account, PrivLevel, Privilege, Statement};

/// The privilege columns of `user`, in table order (then `Grant_priv`).
const GLOBAL_PRIVS: [(Priv, &str); 11] = [
    (Priv::Select, "Select_priv"),
    (Priv::Insert, "Insert_priv"),
    (Priv::Update, "Update_priv"),
    (Priv::Delete, "Delete_priv"),
    (Priv::Create, "Create_priv"),
    (Priv::Drop, "Drop_priv"),
    (Priv::Alter, "Alter_priv"),
    (Priv::Index, "Index_priv"),
    (Priv::CreateUser, "Create_user_priv"),
    (Priv::Reload, "Reload_priv"),
    (Priv::Super, "Super_priv"),
];

/// The privilege columns of `db` (the first eight of `user`).
const DB_PRIVS: usize = 8;

/// The names in `Table_priv`, in order (`Grant` is the grant option).
const TABLE_PRIV_NAMES: [&str; 9] = [
    "Select", "Insert", "Update", "Delete", "Create", "Drop", "Alter", "Index", "Grant",
];

/// The grant tables with their DDL. `Host` is `VARCHAR(64)`, not the
/// spec's 255: the engine caps a key at 1024 bytes (4 bytes per character
/// plus 2 per column), and only `%` and `localhost` are ever valid hosts.
fn tables() -> [(&'static str, Vec<&'static str>, String); 3] {
    let yn = |cols: &[(Priv, &str)]| -> String {
        cols.iter()
            .map(|(_, c)| format!("{c} VARCHAR(1)"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let user_cols = [
        vec!["Host", "User", "authentication_string"],
        GLOBAL_PRIVS.iter().map(|(_, c)| *c).collect(),
        vec!["Grant_priv", "References_priv"],
    ]
    .concat();
    let db_cols = [
        vec!["Host", "Db", "User"],
        GLOBAL_PRIVS[..DB_PRIVS].iter().map(|(_, c)| *c).collect(),
        vec!["Grant_priv", "References_priv"],
    ]
    .concat();
    [
        (
            "user",
            user_cols,
            format!(
                "CREATE TABLE user (Host VARCHAR(64), User VARCHAR(32), authentication_string VARCHAR(41), {}, Grant_priv VARCHAR(1), References_priv VARCHAR(1), PRIMARY KEY (Host, User))",
                yn(&GLOBAL_PRIVS)
            ),
        ),
        (
            "db",
            db_cols,
            format!(
                "CREATE TABLE db (Host VARCHAR(64), Db VARCHAR(64), User VARCHAR(32), {}, Grant_priv VARCHAR(1), References_priv VARCHAR(1), PRIMARY KEY (Host, Db, User))",
                yn(&GLOBAL_PRIVS[..DB_PRIVS])
            ),
        ),
        (
            "tables_priv",
            vec!["Host", "Db", "User", "Table_name", "Table_priv"],
            "CREATE TABLE tables_priv (Host VARCHAR(64), Db VARCHAR(64), User VARCHAR(32), Table_name VARCHAR(64), Table_priv VARCHAR(255), PRIMARY KEY (Host, Db, User, Table_name))".to_string(),
        ),
    ]
}

/// ERROR 3552.
pub(crate) fn system_schema_error() -> Error {
    Error::sql(3552, "Access to system schema 'mysql' is rejected.")
}

/// ERROR 1105 for accounts used before `enable_accounts`.
pub(crate) fn not_enabled_error() -> Error {
    Error::sql(1105, "Accounts are not enabled on this instance")
}

/// A SQL string literal: `'` and `\` doubled.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

fn rows_of(mut results: Vec<QueryResult>) -> Vec<Vec<Value>> {
    match results.pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        _ => Vec::new(),
    }
}

/// Creates each missing grant table; a present one must have exactly the
/// expected columns.
pub(crate) fn ensure_tables(s: &mut Session<'_>) -> Result<()> {
    let present: Vec<String> = rows_of(s.execute("SHOW TABLES")?)
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .map(|v| v.to_string().to_lowercase())
        .collect();
    let all = tables();
    for (name, cols, _) in &all {
        if !present.iter().any(|p| p == name) {
            continue;
        }
        let have: Vec<String> = rows_of(s.execute(&format!("DESCRIBE {name}"))?)
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .map(|v| v.to_string())
            .collect();
        if have != *cols {
            return Err(Error::sql(
                1105,
                format!("mysql.{name} has unexpected columns; move mysql.db aside to recreate it"),
            ));
        }
    }
    for (name, _, ddl) in &all {
        if !present.iter().any(|p| p == name) {
            s.execute(ddl)?;
        }
    }
    Ok(())
}

/// The root bootstrap and recovery (see `Instance::enable_accounts`).
pub(crate) fn bootstrap(s: &mut Session<'_>, root_password: Option<&str>) -> Result<()> {
    let existing = rows_of(s.execute("SELECT Host, User FROM user")?);
    let hash = quote(&hash_password(root_password.unwrap_or("")));
    let insert = |s: &mut Session<'_>, host: &str| -> Result<()> {
        let all_y = vec!["'Y'"; GLOBAL_PRIVS.len() + 2].join(",");
        s.execute(&format!(
            "INSERT INTO user VALUES ({}, 'root', {hash}, {all_y})",
            quote(host)
        ))
        .map(drop)
    };
    if existing.is_empty() {
        return insert(s, "%");
    }
    if root_password.is_none() {
        return Ok(());
    }
    for host in ["%", "localhost"] {
        let present = existing
            .iter()
            .any(|r| r[0].to_string() == host && r[1].to_string() == "root");
        if present {
            let sets: String = GLOBAL_PRIVS
                .iter()
                .map(|(_, c)| *c)
                .chain(["Grant_priv", "References_priv"])
                .map(|c| format!(", {c} = 'Y'"))
                .collect();
            s.execute(&format!(
                "UPDATE user SET authentication_string = {hash}{sets} WHERE Host = {} AND User = 'root'",
                quote(host)
            ))?;
        } else if host == "%" {
            insert(s, host)?;
        }
    }
    Ok(())
}

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Text(t) => Some(t),
        _ => None,
    }
}

fn flag(v: &Value) -> Option<bool> {
    match text(v)? {
        "Y" => Some(true),
        "N" => Some(false),
        _ => None,
    }
}

/// `set` plus `References` when the `References_priv` value is `'Y'`.
fn with_references(mut set: PrivSet, v: &Value) -> std::result::Result<PrivSet, String> {
    match flag(v) {
        Some(true) => set.insert(Priv::References),
        Some(false) => {}
        None => return Err("References_priv must be 'Y' or 'N'".to_string()),
    }
    Ok(set)
}

/// Adds `References_priv` to a `user` or `db` table made before the
/// `REFERENCES` privilege existed, as an instant `ADD COLUMN`, and gives it
/// the value of `Create_priv` on every row (MySQL's upgrade rule, so `ALL`
/// stays `ALL`). Idempotent; runs before the accounts load.
pub(crate) fn upgrade_tables(s: &mut Session<'_>) -> Result<()> {
    let present: Vec<String> = rows_of(s.execute("SHOW TABLES")?)
        .into_iter()
        .filter_map(|r| r.into_iter().next())
        .map(|v| v.to_string().to_lowercase())
        .collect();
    for name in ["user", "db"] {
        if !present.iter().any(|p| p == name) {
            continue;
        }
        let have: Vec<String> = rows_of(s.execute(&format!("DESCRIBE {name}"))?)
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .map(|v| v.to_string())
            .collect();
        if have.iter().any(|c| c == "References_priv") || !have.iter().any(|c| c == "Create_priv") {
            continue;
        }
        s.execute(&format!(
            "ALTER TABLE {name} ADD COLUMN References_priv VARCHAR(1) DEFAULT 'N', ALGORITHM=INSTANT"
        ))?;
        s.execute("BEGIN")?;
        let set = s.execute(&format!("UPDATE {name} SET References_priv = Create_priv"));
        match set {
            Ok(_) => {
                s.execute("COMMIT")?;
            }
            Err(e) => {
                let _ = s.execute("ROLLBACK");
                return Err(e);
            }
        }
    }
    Ok(())
}

/// The account of a row's first columns, or why the row is bad.
fn account(host: &Value, user: &Value) -> std::result::Result<AccountKey, String> {
    let host = text(host).ok_or("host is not text")?;
    let user = text(user).ok_or("user is not text")?;
    if host != "%" && host != "localhost" {
        return Err(format!("host '{host}' is not '%' or 'localhost'"));
    }
    if user.chars().count() > 32 {
        return Err("user is longer than 32 characters".to_string());
    }
    Ok(AccountKey {
        user: user.to_string(),
        host: host.to_string(),
    })
}

fn priv_columns(cols: &[Value], privs: &[Priv]) -> std::result::Result<PrivSet, String> {
    let mut set = PrivSet::default();
    for (p, v) in privs.iter().zip(cols) {
        match flag(v) {
            Some(true) => set.insert(*p),
            Some(false) => {}
            None => return Err(format!("{} must be 'Y' or 'N'", p.name())),
        }
    }
    Ok(set)
}

/// Reads the three tables into a snapshot. A bad row is skipped with a
/// line in the returned warnings, naming its table and key.
pub(crate) fn read_grants(s: &mut Session<'_>) -> Result<(Grants, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut users = Vec::new();
    let mut dbs = Vec::new();
    let mut tabs = Vec::new();
    let privs: Vec<Priv> = GLOBAL_PRIVS.iter().map(|(p, _)| *p).collect();

    for r in rows_of(s.execute("SELECT * FROM user")?) {
        let label = format!("'{}'@'{}'", r[1], r[0]);
        let row = account(&r[0], &r[1]).and_then(|key| {
            let global = with_references(priv_columns(&r[3..14], &privs)?, &r[15])?;
            let grant = flag(&r[14]).ok_or("Grant_priv must be 'Y' or 'N'")?;
            Ok(AccountRow {
                key,
                auth: text(&r[2]).unwrap_or("").to_string(),
                global,
                global_grant: grant,
            })
        });
        match row {
            Ok(row) => users.push(row),
            Err(why) => warnings.push(format!("mysql.user: skipped {label}: {why}")),
        }
    }

    for r in rows_of(s.execute("SELECT * FROM db")?) {
        let label = format!("'{}'@'{}' on '{}'", r[2], r[0], r[1]);
        let row = account(&r[0], &r[2]).and_then(|key| {
            let p = with_references(priv_columns(&r[3..11], &privs[..DB_PRIVS])?, &r[12])?;
            let grant = flag(&r[11]).ok_or("Grant_priv must be 'Y' or 'N'")?;
            Ok(DbRow {
                key,
                db: text(&r[1]).ok_or("Db is not text")?.to_ascii_lowercase(),
                privs: p,
                grant,
            })
        });
        match row {
            Ok(row) => dbs.push(row),
            Err(why) => warnings.push(format!("mysql.db: skipped {label}: {why}")),
        }
    }

    for r in rows_of(s.execute("SELECT * FROM tables_priv")?) {
        let label = format!("'{}'@'{}' on '{}'.'{}'", r[2], r[0], r[1], r[3]);
        let row = account(&r[0], &r[2]).and_then(|key| {
            let list = text(&r[4]).ok_or("Table_priv is not text")?;
            let (set, grant) = parse_table_priv(list)?;
            Ok(TableRow {
                key,
                db: text(&r[1]).ok_or("Db is not text")?.to_ascii_lowercase(),
                table: text(&r[3])
                    .ok_or("Table_name is not text")?
                    .to_ascii_lowercase(),
                privs: set,
                grant,
            })
        });
        match row {
            Ok(row) => tabs.push(row),
            Err(why) => warnings.push(format!("mysql.tables_priv: skipped {label}: {why}")),
        }
    }

    Ok((Grants::from_rows(users, dbs, tabs), warnings))
}

/// Whether `table` is one of the three grant tables (any case).
pub(crate) fn is_grant_table(table: &str) -> bool {
    ["user", "db", "tables_priv"]
        .iter()
        .any(|t| t.eq_ignore_ascii_case(table))
}

/// A `Table_priv` list as a set and its grant option.
fn parse_table_priv(list: &str) -> std::result::Result<(PrivSet, bool), String> {
    let privs: Vec<Priv> = GLOBAL_PRIVS.iter().map(|(p, _)| *p).collect();
    let mut set = PrivSet::default();
    let mut grant = false;
    for name in list.split(',').filter(|n| !n.is_empty()) {
        if name == "References" {
            set.insert(Priv::References);
            continue;
        }
        match TABLE_PRIV_NAMES.iter().position(|n| *n == name) {
            Some(i) if i < DB_PRIVS => set.insert(privs[i]),
            Some(_) => grant = true,
            None => return Err(format!("unknown privilege '{name}' in Table_priv")),
        }
    }
    Ok((set, grant))
}

// ---- running the account and privilege statements ----

/// What an account statement answers.
pub(crate) enum Outcome {
    /// OK, no rows.
    Done,
    /// `SHOW GRANTS`: the column name and the lines.
    Grants { header: String, lines: Vec<String> },
}

/// Who runs a statement and where.
pub(crate) struct Actor<'a> {
    pub(crate) instance: &'a Instance,
    pub(crate) grants: &'a Grants,
    /// `None` is the built-in all-powerful account.
    pub(crate) me: Option<&'a AccountKey>,
    pub(crate) client_host: &'a str,
    pub(crate) current_db: Option<&'a str>,
}

/// The statement's name in "needs the server" and ERROR 1396.
fn what(stmt: &Statement) -> &'static str {
    match stmt {
        Statement::CreateUser { .. } => "CREATE USER",
        Statement::DropUser { .. } => "DROP USER",
        Statement::AlterUserPassword { .. } => "ALTER USER",
        Statement::RenameUser { .. } => "RENAME USER",
        Statement::SetPassword { .. } => "SET PASSWORD",
        Statement::Grant { .. } => "GRANT",
        Statement::Revoke { .. } | Statement::RevokeAll { .. } => "REVOKE",
        Statement::ShowGrants { .. } => "SHOW GRANTS",
        _ => "FLUSH PRIVILEGES",
    }
}

/// Whether the connection (not the session) runs `stmt`.
pub(crate) fn is_account_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::CreateUser { .. }
            | Statement::DropUser { .. }
            | Statement::AlterUserPassword { .. }
            | Statement::RenameUser { .. }
            | Statement::SetPassword { .. }
            | Statement::Grant { .. }
            | Statement::Revoke { .. }
            | Statement::RevokeAll { .. }
            | Statement::ShowGrants { .. }
            | Statement::FlushPrivileges
    )
}

/// ERROR 1105 for an account statement on an instance without accounts.
pub(crate) fn needs_server(stmt: &Statement) -> Error {
    Error::sql(1105, format!("{} needs the server (--serve)", what(stmt)))
}

fn key_of(a: &Account) -> AccountKey {
    AccountKey {
        user: a.user.clone(),
        host: a.host.clone(),
    }
}

fn failed(what: &str, k: &AccountKey) -> Error {
    Error::sql(
        1396,
        format!("Operation {what} failed for '{}'@'{}'", k.user, k.host),
    )
}

fn no_grant(k: &AccountKey, table: Option<&str>) -> Error {
    let mut m = format!(
        "There is no such grant defined for user '{}' on host '{}'",
        k.user, k.host
    );
    if let Some(t) = table {
        m.push_str(&format!(" on table '{t}'"));
    }
    Error::sql(if table.is_some() { 1147 } else { 1141 }, m)
}

fn need_priv(name: &str) -> Error {
    Error::sql(
        1227,
        format!(
            "Access denied; you need (at least one of) the {name} privilege(s) for this operation"
        ),
    )
}

impl Actor<'_> {
    fn user_label(&self) -> String {
        format!(
            "'{}'@'{}'",
            self.me.map_or("root", |m| m.user.as_str()),
            self.client_host
        )
    }

    fn denied_db(&self, db: &str) -> Error {
        Error::sql(
            1044,
            format!(
                "Access denied for user {} to database '{db}'",
                self.user_label()
            ),
        )
    }

    /// A global privilege, for the statements that need one.
    fn require(&self, p: Priv) -> Result<()> {
        match self.me {
            Some(me) if !self.grants.allows(me, p, None, None) => Err(need_priv(p.name())),
            _ => Ok(()),
        }
    }

    fn is_me(&self, k: &AccountKey) -> bool {
        self.me == Some(k)
    }

    /// `CREATE USER`, unless `k` is the actor's own account.
    fn require_unless_me(&self, k: &AccountKey) -> Result<()> {
        if self.is_me(k) {
            Ok(())
        } else {
            self.require(Priv::CreateUser)
        }
    }

    fn require_grant(&self, level: &Level, privs: PrivSet) -> Result<()> {
        let Some(me) = self.me else { return Ok(()) };
        if self.grants.can_grant(me, level, privs) {
            return Ok(());
        }
        Err(match level {
            Level::Global => need_priv("GRANT OPTION"),
            Level::Database(d) => self.denied_db(d),
            Level::Table(_, t) => Error::sql(
                1142,
                format!(
                    "GRANT command denied to user {} for table '{t}'",
                    self.user_label()
                ),
            ),
        })
    }

    /// The level a statement names, lowercased; ERROR 1046 for the
    /// current database when there is none.
    fn level(&self, l: &PrivLevel) -> Result<Level> {
        let current = || {
            self.current_db
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| Error::sql(1046, "No database selected"))
        };
        Ok(match l {
            PrivLevel::Global => Level::Global,
            PrivLevel::CurrentDb => Level::Database(current()?),
            PrivLevel::Database(d) => Level::Database(d.to_ascii_lowercase()),
            PrivLevel::Table { db, table } => Level::Table(
                match db {
                    Some(d) => d.to_ascii_lowercase(),
                    None => current()?,
                },
                table.to_ascii_lowercase(),
            ),
        })
    }

    /// ERROR 1146 unless `db.table` exists.
    fn require_table(&self, db: &str, table: &str) -> Result<()> {
        let missing = || Error::sql(1146, format!("Table '{db}.{table}' doesn't exist"));
        let lease = self.instance.lease(db).map_err(|_| missing())?;
        let mut s = lease.database().owned_session();
        s.select_db(lease.name())?;
        let found = rows_of(s.execute("SHOW TABLES")?)
            .iter()
            .any(|r| r[0].to_string().eq_ignore_ascii_case(table));
        if found { Ok(()) } else { Err(missing()) }
    }
}

fn check_host(a: &Account) -> Result<()> {
    if a.host == "%" || a.host == "localhost" {
        Ok(())
    } else {
        Err(Error::sql(
            1105,
            "Only '%' and 'localhost' hosts are supported",
        ))
    }
}

fn check_user(what: &str, k: &AccountKey) -> Result<()> {
    if k.user.is_empty() || k.user.chars().count() > 32 {
        Err(failed(what, k))
    } else {
        Ok(())
    }
}

fn who(k: &AccountKey) -> String {
    format!("Host = {} AND User = {}", quote(&k.host), quote(&k.user))
}

fn exists_now(s: &mut Session<'_>, k: &AccountKey) -> Result<bool> {
    Ok(!rows_of(s.execute(&format!("SELECT User FROM user WHERE {}", who(k)))?).is_empty())
}

fn bad_row(why: String) -> Error {
    Error::sql(1105, format!("bad row in a grant table: {why}"))
}

/// The privileges and grant option at exactly `level` in the tables as
/// they are now, and whether the level has a row.
fn read_level(s: &mut Session<'_>, k: &AccountKey, level: &Level) -> Result<(PrivSet, bool, bool)> {
    let privs: Vec<Priv> = GLOBAL_PRIVS.iter().map(|(p, _)| *p).collect();
    let rows = match level {
        Level::Global => rows_of(s.execute(&format!("SELECT * FROM user WHERE {}", who(k)))?),
        Level::Database(d) => rows_of(s.execute(&format!(
            "SELECT * FROM db WHERE {} AND Db = {}",
            who(k),
            quote(d)
        ))?),
        Level::Table(d, t) => rows_of(s.execute(&format!(
            "SELECT * FROM tables_priv WHERE {} AND Db = {} AND Table_name = {}",
            who(k),
            quote(d),
            quote(t)
        ))?),
    };
    let Some(r) = rows.first() else {
        return Ok((PrivSet::default(), false, false));
    };
    let (set, grant) = match level {
        Level::Global => (
            priv_columns(&r[3..14], &privs)
                .and_then(|s| with_references(s, &r[15]))
                .map_err(bad_row)?,
            flag(&r[14]).ok_or_else(|| bad_row("Grant_priv".into()))?,
        ),
        Level::Database(_) => (
            priv_columns(&r[3..11], &privs[..DB_PRIVS])
                .and_then(|s| with_references(s, &r[12]))
                .map_err(bad_row)?,
            flag(&r[11]).ok_or_else(|| bad_row("Grant_priv".into()))?,
        ),
        Level::Table(..) => parse_table_priv(text(&r[4]).unwrap_or("")).map_err(bad_row)?,
    };
    Ok((set, grant, true))
}

fn yn(b: bool) -> &'static str {
    if b { "'Y'" } else { "'N'" }
}

/// Writes the privileges at `level`: updates the row, inserts it, or
/// deletes it when nothing is left (the `user` row stays).
fn write_level(
    s: &mut Session<'_>,
    k: &AccountKey,
    level: &Level,
    set: PrivSet,
    grant: bool,
    had_row: bool,
) -> Result<()> {
    let flags = |n: usize| -> Vec<&'static str> {
        GLOBAL_PRIVS[..n]
            .iter()
            .map(|(p, _)| yn(set.contains(*p)))
            .collect()
    };
    let sets = |n: usize| -> String {
        GLOBAL_PRIVS[..n]
            .iter()
            .map(|(p, c)| format!("{c} = {}", yn(set.contains(*p))))
            .chain([
                format!("Grant_priv = {}", yn(grant)),
                format!("References_priv = {}", yn(set.contains(Priv::References))),
            ])
            .collect::<Vec<_>>()
            .join(", ")
    };
    let empty = set.is_empty() && !grant;
    match level {
        Level::Global => {
            s.execute(&format!(
                "UPDATE user SET {} WHERE {}",
                sets(GLOBAL_PRIVS.len()),
                who(k)
            ))?;
        }
        Level::Database(d) => {
            let at = format!("{} AND Db = {}", who(k), quote(d));
            if empty {
                s.execute(&format!("DELETE FROM db WHERE {at}"))?;
            } else if had_row {
                s.execute(&format!("UPDATE db SET {} WHERE {at}", sets(DB_PRIVS)))?;
            } else {
                s.execute(&format!(
                    "INSERT INTO db VALUES ({}, {}, {}, {}, {}, {})",
                    quote(&k.host),
                    quote(d),
                    quote(&k.user),
                    flags(DB_PRIVS).join(", "),
                    yn(grant),
                    yn(set.contains(Priv::References))
                ))?;
            }
        }
        Level::Table(d, t) => {
            let at = format!(
                "{} AND Db = {} AND Table_name = {}",
                who(k),
                quote(d),
                quote(t)
            );
            let mut names: Vec<&str> = GLOBAL_PRIVS[..DB_PRIVS]
                .iter()
                .enumerate()
                .filter(|(_, (p, _))| set.contains(*p))
                .map(|(i, _)| TABLE_PRIV_NAMES[i])
                .collect();
            if set.contains(Priv::References) {
                names.push("References");
            }
            if grant {
                names.push("Grant");
            }
            let list = quote(&names.join(","));
            if empty {
                s.execute(&format!("DELETE FROM tables_priv WHERE {at}"))?;
            } else if had_row {
                s.execute(&format!(
                    "UPDATE tables_priv SET Table_priv = {list} WHERE {at}"
                ))?;
            } else {
                s.execute(&format!(
                    "INSERT INTO tables_priv VALUES ({}, {}, {}, {}, {list})",
                    quote(&k.host),
                    quote(d),
                    quote(&k.user),
                    quote(t)
                ))?;
            }
        }
    }
    Ok(())
}

/// The privileges a statement's list names at `level`, its `GRANT OPTION`
/// flag and whether it holds `ALL`; ERROR 1221 for a global-only privilege
/// below the global level.
fn expand(list: &[Privilege], level: &Level) -> Result<(PrivSet, bool, bool)> {
    let mut set = PrivSet::default();
    let (mut grant, mut all) = (false, false);
    for p in list {
        let one = match p {
            Privilege::Select => Priv::Select,
            Privilege::Insert => Priv::Insert,
            Privilege::Update => Priv::Update,
            Privilege::Delete => Priv::Delete,
            Privilege::Create => Priv::Create,
            Privilege::Drop => Priv::Drop,
            Privilege::Alter => Priv::Alter,
            Privilege::Index => Priv::Index,
            Privilege::References => Priv::References,
            Privilege::CreateUser => Priv::CreateUser,
            Privilege::Reload => Priv::Reload,
            Privilege::Super => Priv::Super,
            Privilege::GrantOption => {
                grant = true;
                continue;
            }
            Privilege::All => {
                all = true;
                continue;
            }
            Privilege::Usage => continue,
        };
        if !matches!(level, Level::Global)
            && matches!(one, Priv::CreateUser | Priv::Reload | Priv::Super)
        {
            return Err(Error::sql(
                1221,
                "Incorrect usage of DB GRANT and GLOBAL PRIVILEGES",
            ));
        }
        set.insert(one);
    }
    Ok((set, grant, all))
}

/// Runs an account or privilege statement: the rules of `Actor`, then
/// `commit` (the open transaction), then the change inside
/// `Instance::with_accounts`, which reads the current rows.
pub(crate) fn run(
    stmt: &Statement,
    who_is: &Actor<'_>,
    commit: &mut dyn FnMut() -> Result<()>,
) -> Result<Outcome> {
    let name = what(stmt);
    let done = |r: Result<()>| r.map(|()| Outcome::Done);
    match stmt {
        Statement::CreateUser {
            account,
            password,
            if_not_exists,
        } => {
            check_host(account)?;
            let k = key_of(account);
            check_user(name, &k)?;
            who_is.require(Priv::CreateUser)?;
            commit()?;
            done(who_is.instance.with_accounts(|s| {
                if exists_now(s, &k)? {
                    return if *if_not_exists {
                        Ok(())
                    } else {
                        Err(failed(name, &k))
                    };
                }
                let all_n = vec!["'N'"; GLOBAL_PRIVS.len() + 2].join(", ");
                let hash = hash_password(password.as_deref().unwrap_or(""));
                s.execute(&format!(
                    "INSERT INTO user VALUES ({}, {}, {}, {all_n})",
                    quote(&k.host),
                    quote(&k.user),
                    quote(&hash)
                ))
                .map(drop)
            }))
        }
        Statement::DropUser { account, if_exists } => {
            check_host(account)?;
            let k = key_of(account);
            who_is.require(Priv::CreateUser)?;
            commit()?;
            done(who_is.instance.with_accounts(|s| {
                if !exists_now(s, &k)? {
                    return if *if_exists {
                        Ok(())
                    } else {
                        Err(failed(name, &k))
                    };
                }
                for t in ["user", "db", "tables_priv"] {
                    s.execute(&format!("DELETE FROM {t} WHERE {}", who(&k)))?;
                }
                Ok(())
            }))
        }
        Statement::AlterUserPassword { account, password } => {
            check_host(account)?;
            let k = key_of(account);
            check_user(name, &k)?;
            who_is.require_unless_me(&k)?;
            commit()?;
            done(set_password(who_is.instance, name, &k, password))
        }
        Statement::SetPassword { account, password } => {
            let k = match account {
                Some(a) => {
                    check_host(a)?;
                    key_of(a)
                }
                None => who_is
                    .me
                    .cloned()
                    .ok_or_else(|| Error::sql(1105, "SET PASSWORD needs a logged-in account"))?,
            };
            check_user("ALTER USER", &k)?;
            who_is.require_unless_me(&k)?;
            commit()?;
            done(set_password(who_is.instance, "ALTER USER", &k, password))
        }
        Statement::RenameUser { from, to } => {
            check_host(from)?;
            check_host(to)?;
            let (from, to) = (key_of(from), key_of(to));
            check_user(name, &to)?;
            who_is.require(Priv::CreateUser)?;
            commit()?;
            done(who_is.instance.with_accounts(|s| {
                if !exists_now(s, &from)? || exists_now(s, &to)? {
                    return Err(failed(name, &from));
                }
                s.execute(&format!(
                    "UPDATE user SET Host = {}, User = {} WHERE {}",
                    quote(&to.host),
                    quote(&to.user),
                    who(&from)
                ))?;
                for t in ["db", "tables_priv"] {
                    s.execute(&format!(
                        "UPDATE {t} SET Host = {}, User = {} WHERE {}",
                        quote(&to.host),
                        quote(&to.user),
                        who(&from)
                    ))?;
                }
                Ok(())
            }))
        }
        Statement::Grant {
            privileges,
            level,
            account,
            grant_option,
        } => {
            check_host(account)?;
            let k = key_of(account);
            let level = who_is.level(level)?;
            let (set, grant, all) = expand(privileges, &level)?;
            let set = if all {
                let mut s = set;
                PrivSet::all_for(level.clone())
                    .iter()
                    .for_each(|p| s.insert(p));
                s
            } else {
                set
            };
            let grant = grant || *grant_option;
            who_is.require_grant(&level, set)?;
            if let Level::Table(d, t) = &level {
                who_is.require_table(d, t)?;
            }
            commit()?;
            done(who_is.instance.with_accounts(|s| {
                if !exists_now(s, &k)? {
                    return Err(Error::sql(
                        1410,
                        "You are not allowed to create a user with GRANT",
                    ));
                }
                let (mut have, had_grant, row) = read_level(s, &k, &level)?;
                set.iter().for_each(|p| have.insert(p));
                write_level(s, &k, &level, have, had_grant || grant, row)
            }))
        }
        Statement::Revoke {
            privileges,
            level,
            account,
        } => {
            check_host(account)?;
            let k = key_of(account);
            let level = who_is.level(level)?;
            let (set, grant, all) = expand(privileges, &level)?;
            let needed = if all {
                PrivSet::all_for(level.clone())
            } else {
                set
            };
            who_is.require_grant(&level, needed)?;
            commit()?;
            let table = match &level {
                Level::Table(_, t) => Some(t.clone()),
                _ => None,
            };
            done(who_is.instance.with_accounts(|s| {
                let missing = || no_grant(&k, table.as_deref());
                if !exists_now(s, &k)? {
                    return Err(missing());
                }
                let (mut have, had_grant, row) = read_level(s, &k, &level)?;
                let nothing = all && have.is_empty() && !had_grant;
                if nothing || set.iter().any(|p| !have.contains(p)) || (grant && !had_grant) {
                    return Err(missing());
                }
                if all {
                    have = PrivSet::default();
                }
                set.iter().for_each(|p| have.remove(p));
                write_level(s, &k, &level, have, had_grant && !grant, row)
            }))
        }
        Statement::RevokeAll { account } => {
            check_host(account)?;
            let k = key_of(account);
            who_is.require(Priv::CreateUser)?;
            commit()?;
            done(who_is.instance.with_accounts(|s| {
                if !exists_now(s, &k)? {
                    return Err(no_grant(&k, None));
                }
                for t in ["db", "tables_priv"] {
                    s.execute(&format!("DELETE FROM {t} WHERE {}", who(&k)))?;
                }
                write_level(s, &k, &Level::Global, PrivSet::default(), false, true)
            }))
        }
        Statement::ShowGrants { account } => {
            let k = match account {
                Some(a) => {
                    check_host(a)?;
                    key_of(a)
                }
                None => who_is
                    .me
                    .cloned()
                    .ok_or_else(|| Error::sql(1105, "SHOW GRANTS needs a logged-in account"))?,
            };
            if !who_is.is_me(&k)
                && let Some(me) = who_is.me
                && !who_is.grants.allows(me, Priv::Select, Some("mysql"), None)
            {
                return Err(who_is.denied_db("mysql"));
            }
            let lines = who_is
                .grants
                .show_grants(&k)
                .ok_or_else(|| no_grant(&k, None))?;
            Ok(Outcome::Grants {
                header: format!("Grants for {}@{}", k.user, k.host),
                lines,
            })
        }
        Statement::FlushPrivileges => {
            who_is.require(Priv::Reload)?;
            commit()?;
            done(who_is.instance.with_accounts(|_| Ok(())))
        }
        _ => unreachable!("not an account statement: {stmt:?}"),
    }
}

fn set_password(instance: &Instance, what: &str, k: &AccountKey, password: &str) -> Result<()> {
    instance.with_accounts(|s| {
        if !exists_now(s, k)? {
            return Err(failed(what, k));
        }
        s.execute(&format!(
            "UPDATE user SET authentication_string = {} WHERE {}",
            quote(&hash_password(password)),
            who(k)
        ))
        .map(drop)
    })
}
