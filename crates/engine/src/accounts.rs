//! The grant tables of database `mysql`: creating and validating them,
//! reading them into a `Grants` snapshot, and the root bootstrap.
//!
//! Writes go through SQL on a session of `mysql` (see
//! `Instance::with_accounts`); this module only builds the statements.

use crate::database::QueryResult;
use crate::error::{Error, Result};
use crate::grants::{AccountKey, AccountRow, DbRow, Grants, Priv, PrivSet, TableRow};
use crate::password::hash_password;
use crate::session::Session;
use crate::value::Value;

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
        vec!["Grant_priv"],
    ]
    .concat();
    let db_cols = [
        vec!["Host", "Db", "User"],
        GLOBAL_PRIVS[..DB_PRIVS].iter().map(|(_, c)| *c).collect(),
        vec!["Grant_priv"],
    ]
    .concat();
    [
        (
            "user",
            user_cols,
            format!(
                "CREATE TABLE user (Host VARCHAR(64), User VARCHAR(32), authentication_string VARCHAR(41), {}, Grant_priv VARCHAR(1), PRIMARY KEY (Host, User))",
                yn(&GLOBAL_PRIVS)
            ),
        ),
        (
            "db",
            db_cols,
            format!(
                "CREATE TABLE db (Host VARCHAR(64), Db VARCHAR(64), User VARCHAR(32), {}, Grant_priv VARCHAR(1), PRIMARY KEY (Host, Db, User))",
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
        let all_y = vec!["'Y'"; GLOBAL_PRIVS.len() + 1].join(",");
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
                .chain(["Grant_priv"])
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
            let global = priv_columns(&r[3..14], &privs)?;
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
            let p = priv_columns(&r[3..11], &privs[..DB_PRIVS])?;
            let grant = flag(&r[11]).ok_or("Grant_priv must be 'Y' or 'N'")?;
            Ok(DbRow {
                key,
                db: text(&r[1]).ok_or("Db is not text")?.to_lowercase(),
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
            let mut set = PrivSet::default();
            let mut grant = false;
            let list = text(&r[4]).ok_or("Table_priv is not text")?;
            for name in list.split(',').filter(|n| !n.is_empty()) {
                match TABLE_PRIV_NAMES.iter().position(|n| *n == name) {
                    Some(i) if i < DB_PRIVS => set.insert(privs[i]),
                    Some(_) => grant = true,
                    None => return Err(format!("unknown privilege '{name}' in Table_priv")),
                }
            }
            Ok(TableRow {
                key,
                db: text(&r[1]).ok_or("Db is not text")?.to_lowercase(),
                table: text(&r[3]).ok_or("Table_name is not text")?.to_lowercase(),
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
