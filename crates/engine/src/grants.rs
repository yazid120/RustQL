//! In-memory model of the grant tables.

use std::collections::BTreeMap;

/// A privilege.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priv {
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
}

const ALL_PRIVS: [Priv; 12] = [
    Priv::Select,
    Priv::Insert,
    Priv::Update,
    Priv::Delete,
    Priv::Create,
    Priv::Drop,
    Priv::Alter,
    Priv::Index,
    Priv::References,
    Priv::CreateUser,
    Priv::Reload,
    Priv::Super,
];

impl Priv {
    pub fn name(self) -> &'static str {
        match self {
            Priv::Select => "SELECT",
            Priv::Insert => "INSERT",
            Priv::Update => "UPDATE",
            Priv::Delete => "DELETE",
            Priv::Create => "CREATE",
            Priv::Drop => "DROP",
            Priv::Alter => "ALTER",
            Priv::Index => "INDEX",
            Priv::References => "REFERENCES",
            Priv::CreateUser => "CREATE USER",
            Priv::Reload => "RELOAD",
            Priv::Super => "SUPER",
        }
    }
    fn bit(self) -> u16 {
        1 << (self as u16)
    }
}

/// A set of privileges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrivSet(u16);

impl PrivSet {
    pub fn contains(self, p: Priv) -> bool {
        self.0 & p.bit() != 0
    }
    pub fn insert(&mut self, p: Priv) {
        self.0 |= p.bit();
    }
    pub fn remove(&mut self, p: Priv) {
        self.0 &= !p.bit();
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
    /// Every privilege that exists at `level` (never `GRANT OPTION`).
    pub fn all_for(level: Level) -> PrivSet {
        let n = if matches!(level, Level::Global) {
            12
        } else {
            9
        };
        let mut s = PrivSet::default();
        for p in &ALL_PRIVS[..n] {
            s.insert(*p);
        }
        s
    }
    /// The members in canonical order.
    pub fn iter(self) -> impl Iterator<Item = Priv> {
        ALL_PRIVS.into_iter().filter(move |p| self.contains(*p))
    }
}

/// Where a privilege applies (names already lowercased).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Level {
    Global,
    Database(String),
    Table(String, String),
}

/// `user@host`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountKey {
    pub user: String,
    pub host: String,
}

/// A `mysql.user` row.
#[derive(Clone, Debug)]
pub struct AccountRow {
    pub key: AccountKey,
    pub auth: String,
    pub global: PrivSet,
    pub global_grant: bool,
}

/// A `mysql.db` row.
#[derive(Clone, Debug)]
pub struct DbRow {
    pub key: AccountKey,
    pub db: String,
    pub privs: PrivSet,
    pub grant: bool,
}

/// A `mysql.tables_priv` row.
#[derive(Clone, Debug)]
pub struct TableRow {
    pub key: AccountKey,
    pub db: String,
    pub table: String,
    pub privs: PrivSet,
    pub grant: bool,
}

/// All accounts and their privileges.
#[derive(Debug, Default)]
pub struct Grants {
    users: BTreeMap<AccountKey, AccountRow>,
    dbs: BTreeMap<(AccountKey, String), (PrivSet, bool)>,
    tables: BTreeMap<(AccountKey, String, String), (PrivSet, bool)>,
}

impl Grants {
    pub fn from_rows(users: Vec<AccountRow>, dbs: Vec<DbRow>, tables: Vec<TableRow>) -> Grants {
        Grants {
            users: users.into_iter().map(|r| (r.key.clone(), r)).collect(),
            dbs: dbs
                .into_iter()
                .map(|r| ((r.key, r.db), (r.privs, r.grant)))
                .collect(),
            tables: tables
                .into_iter()
                .map(|r| ((r.key, r.db, r.table), (r.privs, r.grant)))
                .collect(),
        }
    }

    /// The account a connection from loopback (`localhost`, then `%`) or elsewhere (`%`) uses.
    pub fn login(&self, user: &str, loopback: bool) -> Option<&AccountRow> {
        let hosts: &[&str] = if loopback {
            &["localhost", "%"]
        } else {
            &["%"]
        };
        hosts.iter().find_map(|h| {
            self.users.get(&AccountKey {
                user: user.to_string(),
                host: (*h).to_string(),
            })
        })
    }

    pub fn exists(&self, key: &AccountKey) -> bool {
        self.users.contains_key(key)
    }

    fn db_entry(&self, key: &AccountKey, db: &str) -> Option<&(PrivSet, bool)> {
        self.dbs.get(&(key.clone(), db.to_string()))
    }

    fn table_entry(&self, key: &AccountKey, db: &str, t: &str) -> Option<&(PrivSet, bool)> {
        self.tables
            .get(&(key.clone(), db.to_string(), t.to_string()))
    }

    /// Whether `key` holds `p` at global level, else on `db`, else on `db.table`.
    pub fn allows(&self, key: &AccountKey, p: Priv, db: Option<&str>, table: Option<&str>) -> bool {
        let Some(u) = self.users.get(key) else {
            return false;
        };
        if u.global.contains(p) {
            return true;
        }
        let Some(db) = db else {
            return false;
        };
        if self.db_entry(key, db).is_some_and(|e| e.0.contains(p)) {
            return true;
        }
        table.is_some_and(|t| {
            self.table_entry(key, db, t)
                .is_some_and(|e| e.0.contains(p))
        })
    }

    pub fn has_any_global(&self, key: &AccountKey) -> bool {
        self.users.get(key).is_some_and(|u| !u.global.is_empty())
    }

    /// Any privilege global, on `db`, or on a table in `db`.
    pub fn any_on_db(&self, key: &AccountKey, db: &str) -> bool {
        if !self.exists(key) {
            return false;
        }
        if self.has_any_global(key) || self.db_entry(key, db).is_some_and(|e| !e.0.is_empty()) {
            return true;
        }
        let lo = (key.clone(), db.to_string(), String::new());
        self.tables
            .range(lo..)
            .take_while(|((k, d, _), _)| k == key && d == db)
            .any(|(_, e)| !e.0.is_empty())
    }

    pub fn any_on_table(&self, key: &AccountKey, db: &str, table: &str) -> bool {
        if !self.exists(key) {
            return false;
        }
        self.has_any_global(key)
            || self.db_entry(key, db).is_some_and(|e| !e.0.is_empty())
            || self
                .table_entry(key, db, table)
                .is_some_and(|e| !e.0.is_empty())
    }

    /// Holds `GRANT OPTION` at `level` or a covering level, and every privilege of `privs` there.
    pub fn can_grant(&self, key: &AccountKey, level: &Level, privs: PrivSet) -> bool {
        let Some(u) = self.users.get(key) else {
            return false;
        };
        let (db, table) = match level {
            Level::Global => (None, None),
            Level::Database(d) => (Some(d.as_str()), None),
            Level::Table(d, t) => (Some(d.as_str()), Some(t.as_str())),
        };
        let mut option = u.global_grant;
        if let Some(d) = db {
            option |= self.db_entry(key, d).is_some_and(|e| e.1);
            if let Some(t) = table {
                option |= self.table_entry(key, d, t).is_some_and(|e| e.1);
            }
        }
        option && privs.iter().all(|p| self.allows(key, p, db, table))
    }

    /// The privileges and grant option held at exactly `level`.
    pub fn at_level(&self, key: &AccountKey, level: &Level) -> (PrivSet, bool) {
        match level {
            Level::Global => self
                .users
                .get(key)
                .map_or((PrivSet::default(), false), |u| (u.global, u.global_grant)),
            Level::Database(d) => self.db_entry(key, d).copied().unwrap_or_default(),
            Level::Table(d, t) => self.table_entry(key, d, t).copied().unwrap_or_default(),
        }
    }

    /// `SHOW GRANTS` lines, or `None` for a missing account.
    pub fn show_grants(&self, key: &AccountKey) -> Option<Vec<String>> {
        let u = self.users.get(key)?;
        let who = format!("`{}`@`{}`", key.user, key.host);
        let line = |privs: PrivSet, grant: bool, level: Level, on: String| {
            let list = if privs.is_empty() {
                "USAGE".to_string()
            } else if privs == PrivSet::all_for(level) {
                "ALL PRIVILEGES".to_string()
            } else {
                privs.iter().map(Priv::name).collect::<Vec<_>>().join(", ")
            };
            let tail = if grant { " WITH GRANT OPTION" } else { "" };
            format!("GRANT {list} ON {on} TO {who}{tail}")
        };
        let mut out = vec![line(u.global, u.global_grant, Level::Global, "*.*".into())];
        let lo = (key.clone(), String::new());
        for ((k, d), (p, g)) in self.dbs.range(lo..) {
            if k != key {
                break;
            }
            out.push(line(*p, *g, Level::Database(d.clone()), format!("`{d}`.*")));
        }
        let lo = (key.clone(), String::new(), String::new());
        for ((k, d, t), (p, g)) in self.tables.range(lo..) {
            if k != key {
                break;
            }
            let lvl = Level::Table(d.clone(), t.clone());
            out.push(line(*p, *g, lvl, format!("`{d}`.`{t}`")));
        }
        Some(out)
    }

    /// Accounts with host `%` and no password.
    pub fn passwordless_any_host(&self) -> Vec<AccountKey> {
        self.users
            .values()
            .filter(|u| u.key.host == "%" && u.auth.is_empty())
            .map(|u| u.key.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(u: &str, h: &str) -> AccountKey {
        AccountKey {
            user: u.into(),
            host: h.into(),
        }
    }
    fn acct(u: &str, h: &str, auth: &str, g: &[Priv], grant: bool) -> AccountRow {
        AccountRow {
            key: key(u, h),
            auth: auth.into(),
            global: set(g),
            global_grant: grant,
        }
    }
    fn set(p: &[Priv]) -> PrivSet {
        let mut s = PrivSet::default();
        for x in p {
            s.insert(*x);
        }
        s
    }
    fn dbrow(u: &str, db: &str, p: &[Priv], grant: bool) -> DbRow {
        DbRow {
            key: key(u, "%"),
            db: db.into(),
            privs: set(p),
            grant,
        }
    }
    fn trow(u: &str, db: &str, t: &str, p: PrivSet, grant: bool) -> TableRow {
        TableRow {
            key: key(u, "%"),
            db: db.into(),
            table: t.into(),
            privs: p,
            grant,
        }
    }

    #[test]
    fn login_prefers_localhost() {
        let g = Grants::from_rows(
            vec![
                acct("ana", "%", "", &[], false),
                acct("ana", "localhost", "", &[], false),
            ],
            vec![],
            vec![],
        );
        assert_eq!(g.login("ana", true).unwrap().key.host, "localhost");
        assert_eq!(g.login("ana", false).unwrap().key.host, "%");
        let g = Grants::from_rows(
            vec![acct("ana", "localhost", "", &[], false)],
            vec![],
            vec![],
        );
        assert!(g.login("ana", false).is_none());
        assert!(g.login("ana", true).is_some());
    }

    #[test]
    fn levels_cover_downwards() {
        let g = Grants::from_rows(
            vec![
                acct("a", "%", "", &[Priv::Select, Priv::CreateUser], false),
                acct("b", "%", "", &[], false),
                acct("c", "%", "", &[], false),
            ],
            vec![dbrow("b", "shop", &[Priv::Insert], false)],
            vec![trow("c", "shop", "t", set(&[Priv::Delete]), false)],
        );
        let (a, b, c) = (key("a", "%"), key("b", "%"), key("c", "%"));
        assert!(g.allows(&a, Priv::Select, Some("shop"), Some("t")));
        assert!(g.allows(&a, Priv::Select, None, None));
        assert!(g.allows(&a, Priv::CreateUser, None, None));
        assert!(g.allows(&b, Priv::Insert, Some("shop"), Some("t")));
        assert!(g.allows(&b, Priv::Insert, Some("shop"), None));
        assert!(!g.allows(&b, Priv::Insert, Some("blog"), Some("t")));
        assert!(!g.allows(&b, Priv::CreateUser, None, None));
        assert!(g.allows(&c, Priv::Delete, Some("shop"), Some("t")));
        assert!(!g.allows(&c, Priv::Delete, Some("shop"), Some("u")));
        assert!(!g.allows(&c, Priv::Delete, Some("shop"), None));
        assert!(!g.allows(&key("zed", "%"), Priv::Select, None, None));
    }

    #[test]
    fn any_on_db_counts_table_grants() {
        let g = Grants::from_rows(
            vec![acct("a", "%", "", &[], false)],
            vec![],
            vec![trow("a", "shop", "t", set(&[Priv::Select]), false)],
        );
        let a = key("a", "%");
        assert!(g.any_on_db(&a, "shop"));
        assert!(!g.any_on_db(&a, "blog"));
        assert!(g.any_on_table(&a, "shop", "t"));
        assert!(!g.any_on_table(&a, "shop", "u"));
        assert!(!g.has_any_global(&a));
    }

    #[test]
    fn can_grant_needs_option_and_privileges() {
        let sel_ins = [Priv::Select, Priv::Insert];
        let g = Grants::from_rows(
            vec![
                acct("a", "%", "", &[], false),
                acct("b", "%", "", &[], false),
                AccountRow {
                    key: key("r", "%"),
                    auth: String::new(),
                    global: PrivSet::all_for(Level::Global),
                    global_grant: true,
                },
            ],
            vec![
                dbrow("a", "shop", &sel_ins, true),
                dbrow("b", "shop", &sel_ins, false),
            ],
            vec![],
        );
        let (a, b, r) = (key("a", "%"), key("b", "%"), key("r", "%"));
        let shop = Level::Database("shop".into());
        let shop_t = Level::Table("shop".into(), "t".into());
        assert!(g.can_grant(&a, &shop, set(&[Priv::Select])));
        assert!(g.can_grant(&a, &shop_t, set(&[Priv::Select])));
        assert!(!g.can_grant(&a, &shop, set(&[Priv::Delete])));
        assert!(!g.can_grant(&a, &Level::Database("blog".into()), set(&[Priv::Select])));
        assert!(!g.can_grant(&b, &shop, set(&[Priv::Select])));
        assert!(g.can_grant(&r, &Level::Global, PrivSet::all_for(Level::Global)));
        assert!(g.can_grant(
            &r,
            &shop_t,
            PrivSet::all_for(Level::Table(String::new(), String::new()))
        ));
    }

    #[test]
    fn at_level_and_passwordless() {
        let g = Grants::from_rows(
            vec![
                acct("a", "%", "", &[Priv::Select], true),
                acct("b", "localhost", "", &[], false),
            ],
            vec![dbrow("a", "shop", &[Priv::Drop], false)],
            vec![],
        );
        let a = key("a", "%");
        assert_eq!(g.at_level(&a, &Level::Global), (set(&[Priv::Select]), true));
        assert_eq!(
            g.at_level(&a, &Level::Database("shop".into())),
            (set(&[Priv::Drop]), false)
        );
        assert_eq!(
            g.at_level(&a, &Level::Database("x".into())),
            (PrivSet::default(), false)
        );
        assert_eq!(g.passwordless_any_host(), vec![a]);
    }

    #[test]
    fn show_grants_format() {
        let all_t = PrivSet::all_for(Level::Table(String::new(), String::new()));
        let g = Grants::from_rows(
            vec![
                acct("ana", "%", "", &[], false),
                AccountRow {
                    key: key("root", "%"),
                    auth: String::new(),
                    global: PrivSet::all_for(Level::Global),
                    global_grant: true,
                },
            ],
            vec![dbrow("ana", "shop", &[Priv::Select, Priv::Insert], true)],
            vec![trow("ana", "shop", "orders", all_t, false)],
        );
        let ana = key("ana", "%");
        assert_eq!(
            g.show_grants(&ana).unwrap(),
            vec![
                "GRANT USAGE ON *.* TO `ana`@`%`".to_string(),
                "GRANT SELECT, INSERT ON `shop`.* TO `ana`@`%` WITH GRANT OPTION".to_string(),
                "GRANT ALL PRIVILEGES ON `shop`.`orders` TO `ana`@`%`".to_string(),
            ]
        );
        assert_eq!(
            g.show_grants(&key("root", "%")).unwrap(),
            vec!["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION".to_string()]
        );
        assert!(g.show_grants(&key("nobody", "%")).is_none());
    }
}
