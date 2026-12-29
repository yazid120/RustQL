# Milestone 9: user accounts and privileges. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** MySQL-style accounts (`'user'@'host'`) stored in a `mysql`
database, with `CREATE/DROP/ALTER/RENAME USER`, `SET PASSWORD`, `GRANT`,
`REVOKE`, `SHOW GRANTS`, `FLUSH PRIVILEGES`, and every statement checked
against the connected account's privileges.

**Architecture:** A pure in-memory model, `Grants`
(`crates/engine/src/grants.rs`), answers "may this account do this here?"
and renders `SHOW GRANTS`. The `Instance` gains an optional accounts part
(`Instance::enable_accounts`): it opens the `mysql` database, creates the
three grant tables, bootstraps `root`, and keeps a `Grants` snapshot
reloaded after every account change. `Connection` carries the logged-in
account (or none = the built-in all-powerful account) and checks each
parsed statement before running it; it also runs the account statements.
The server logs in against stored hashes. An instance without accounts
enabled (the shell, existing engine tests) behaves exactly as today.

**Tech Stack:** Rust 2024, std only, crates `rustql-sql`, `rustql-engine`,
`rustql-server`, `rustql-cli`.

**Spec:** `docs/superpowers/specs/2026-12-29-milestone-9-users-design.md`

## Global Constraints

- Rust std only: no new crates. No `unsafe`. No data file format change (stays v5).
- MySQL error numbers and messages, exactly (`{host}` = the client host: `localhost` for 127.0.0.1/::1, else the IP):
  - `ERROR 1045: Access denied for user '{user}'@'{host}' (using password: YES|NO)` (existing form)
  - `ERROR 1142: {PRIV} command denied to user '{user}'@'{host}' for table '{table}'`
  - `ERROR 1044: Access denied for user '{user}'@'{host}' to database '{db}'`
  - `ERROR 1227: Access denied; you need (at least one of) the {PRIV} privilege(s) for this operation`
  - `ERROR 1396: Operation {CREATE USER|DROP USER|ALTER USER|RENAME USER} failed for '{user}'@'{host}'` (the account named in the statement)
  - `ERROR 1410: You are not allowed to create a user with GRANT`
  - `ERROR 1221: Incorrect usage of DB GRANT and GLOBAL PRIVILEGES`
  - `ERROR 1141: There is no such grant defined for user '{user}' on host '{host}'`
  - `ERROR 1147: There is no such grant defined for user '{user}' on host '{host}' on table '{table}'`
  - `ERROR 3552: Access to system schema 'mysql' is rejected.`
  - `ERROR 1105: Only '%' and 'localhost' hosts are supported`
  - `ERROR 1105: {STATEMENT} needs the server (--serve)` for every account and privilege statement in the shell (`{STATEMENT}` = `CREATE USER`, `DROP USER`, `ALTER USER`, `RENAME USER`, `SET PASSWORD`, `GRANT`, `REVOKE`, `SHOW GRANTS`, `FLUSH PRIVILEGES`)
  - SQLSTATEs: 1044, 1142, 1227, 1410, 1141, 1147 → `42000`; 1396, 1221, 3552 → `HY000`.
- Privileges and levels (spec table): `SELECT INSERT UPDATE DELETE CREATE DROP ALTER INDEX` at global/db/table; `CREATE USER RELOAD SUPER` global only; `GRANT OPTION` at any level; `ALL [PRIVILEGES]` = every privilege of the level except `GRANT OPTION`; `USAGE` = none.
- Password hash: `*` + uppercase hex of SHA1(SHA1(password)) (41 chars); empty password stored as `''`.
- Names in grants: database and table names lowercased when stored, matched and shown. User names case sensitive, 1-32 chars. Hosts `%` or `localhost`; omitted host = `%`.
- Grant tables in database `mysql` (exact columns, all `VARCHAR`; `Y`/`N` columns are `VARCHAR(1)`):
  - `user (Host VARCHAR(255), User VARCHAR(32), authentication_string VARCHAR(41), Select_priv, Insert_priv, Update_priv, Delete_priv, Create_priv, Drop_priv, Alter_priv, Index_priv, Create_user_priv, Reload_priv, Super_priv, Grant_priv, PRIMARY KEY (Host, User))`
  - `db (Host VARCHAR(255), Db VARCHAR(64), User VARCHAR(32), Select_priv, Insert_priv, Update_priv, Delete_priv, Create_priv, Drop_priv, Alter_priv, Index_priv, Grant_priv, PRIMARY KEY (Host, Db, User))`
  - `tables_priv (Host VARCHAR(255), Db VARCHAR(64), User VARCHAR(32), Table_name VARCHAR(64), Table_priv VARCHAR(255), PRIMARY KEY (Host, Db, User, Table_name))`; `Table_priv` is a comma-separated subset of `Select,Insert,Update,Delete,Create,Drop,Alter,Index,Grant` in that order.
- `SHOW GRANTS` result: one column `Grants for {user}@{host}`; rows: first ``GRANT {privs|USAGE} ON *.* TO `{user}`@`{host}` ``, then database levels, then table levels, each group sorted by name; `{privs}` in the order of the privilege list above joined by `, `, or `ALL PRIVILEGES` when every privilege of the level is held; names as `` `shop`.* `` / `` `shop`.`orders` ``; suffix ` WITH GRANT OPTION` when held.
- All account and privilege statements commit the connection's open transaction first.
- RustQL has no subqueries and no `INSERT … SELECT`: the tables a statement reads are exactly its `FROM`/`JOIN` tables (plus the target of `UPDATE`/`DELETE`).
- The shell (`rustql FILE`, `-e`) and an `Instance` without `enable_accounts` behave exactly as today, apart from the needs-the-server errors above.
- Test command (cargo-built exes are blocked on Windows; run in WSL):
  `wsl.exe -e bash -lc 'export PATH=$HOME/.cargo/bin:$PATH; cd /mnt/c/laragon/www/RustQL && cargo test --target-dir /tmp/rustql-target -p <crate> <filter>'`
  Before each commit: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check` (with `--target-dir /tmp/rustql-target` where applicable), all clean.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never touch the untracked `demo.db`, `demo.db.wal`, `admin.db`, `admin.db.wal` or `test.sql`. Branch `milestone-9-users`.

## Review Focus

1. A connection logged in as `ana` while root revokes her `SELECT`: her very next `SELECT` is 1142, without reconnecting; her open transaction is not disturbed. (Task 5 test.)
2. `ana` holds `SELECT` on `shop.orders` only: `SHOW TABLES` in `shop` lists just `orders`, `USE shop` works, `SHOW DATABASES` lists `shop` but not `blog`, and `SELECT … FROM orders JOIN items` is 1142 naming `items`. (Task 6 test.)
3. Restart after accounts and grants were made: everything is still there; restart with `--password new` lets root in with `new` and keeps every other account. (Task 3 and Task 7 tests.)
4. A login with no database while the server's starting database is one `ana` has no privilege on: she lands with no database, `SELECT 1` works, `SHOW TABLES` is 1046. (Task 7 test; plan ruling, see Task 7.)
5. Direct `UPDATE user SET Select_priv='Y' WHERE User='ana'` in `mysql`, then `FLUSH PRIVILEGES`: ana can now `SELECT` anywhere; a row with `Host='10.0.0.%'` is skipped with a warning and doesn't stop the flush. (Task 4 test.)

---

### Task 1: Parser and shell behaviour for account and privilege statements

**Files:**
- Modify: `crates/sql/src/ast.rs`, `crates/sql/src/parser.rs`, `crates/sql/src/lib.rs` (exports)
- Modify: `crates/engine/src/sysvars.rs` (shell answers), every exhaustive `match` on `Statement` the compiler reports
- Test: parser unit tests in `crates/sql/src/parser.rs`; `crates/engine/tests/slt/server_sql.slt`

**Interfaces:**
- Produces (in `rustql_sql`):
  - `pub struct Account { pub user: String, pub host: String }` (host `"%"` when omitted; quotes removed; the parser does not validate the host)
  - `pub enum PrivLevel { Global /* *.* */, CurrentDb /* * */, Database(String) /* db.* */, Table { db: Option<String>, table: String } }`
  - `pub enum Privilege { Select, Insert, Update, Delete, Create, Drop, Alter, Index, CreateUser, Reload, Super, GrantOption, All, Usage }`
  - `Statement` variants:
    - `CreateUser { account: Account, password: Option<String>, if_not_exists: bool }`
    - `DropUser { account: Account, if_exists: bool }`
    - `AlterUserPassword { account: Account, password: String }` (`ALTER USER acct IDENTIFIED BY 'pw'`)
    - `RenameUser { from: Account, to: Account }` (`RENAME USER a TO b`; `RENAME` already dispatches for `RENAME DATABASE`)
    - `SetPassword { account: Option<Account>, password: String }` (`SET PASSWORD [FOR acct] = 'pw'`)
    - `Grant { privileges: Vec<Privilege>, level: PrivLevel, account: Account, grant_option: bool }`
    - `Revoke { privileges: Vec<Privilege>, level: PrivLevel, account: Account }`
    - `RevokeAll { account: Account }` (`REVOKE ALL [PRIVILEGES], GRANT OPTION FROM acct`)
    - `ShowGrants { account: Option<Account> }`
    - `FlushPrivileges`
    - `ShowTables { from: Option<String> }` replaces the unit `ShowTables` (`SHOW TABLES [FROM|IN db]`)
  - Account names: `name`, `'name'`, `"name"`, `` `name` ``, each optionally `@host` with the same quoting choices. `ALL PRIVILEGES` and `ALL` both give `Privilege::All`; `GRANT OPTION` inside a privilege list gives `Privilege::GrantOption`.

- [ ] **Step 1: Parser tests**

```rust
#[test]
fn account_statements_parse() {
    let ana = |h: &str| Account { user: "ana".into(), host: h.into() };
    assert_eq!(first_of("CREATE USER ana"), Statement::CreateUser { account: ana("%"), password: None, if_not_exists: false });
    assert_eq!(first_of("create user if not exists 'ana'@'localhost' identified by 'pw'"),
        Statement::CreateUser { account: ana("localhost"), password: Some("pw".into()), if_not_exists: true });
    assert_eq!(first_of("DROP USER IF EXISTS `ana`@`%`"), Statement::DropUser { account: ana("%"), if_exists: true });
    assert_eq!(first_of("ALTER USER ana IDENTIFIED BY 'x'"), Statement::AlterUserPassword { account: ana("%"), password: "x".into() });
    assert_eq!(first_of("RENAME USER ana TO 'bo'@'localhost'"),
        Statement::RenameUser { from: ana("%"), to: Account { user: "bo".into(), host: "localhost".into() } });
    assert_eq!(first_of("SET PASSWORD = 'x'"), Statement::SetPassword { account: None, password: "x".into() });
    assert_eq!(first_of("SET PASSWORD FOR ana = 'x'"), Statement::SetPassword { account: Some(ana("%")), password: "x".into() });
    assert_eq!(first_of("GRANT SELECT, INSERT ON shop.* TO ana WITH GRANT OPTION"), Statement::Grant {
        privileges: vec![Privilege::Select, Privilege::Insert], level: PrivLevel::Database("shop".into()), account: ana("%"), grant_option: true });
    assert_eq!(first_of("GRANT ALL PRIVILEGES ON *.* TO ana"), Statement::Grant {
        privileges: vec![Privilege::All], level: PrivLevel::Global, account: ana("%"), grant_option: false });
    assert_eq!(first_of("GRANT CREATE USER, RELOAD ON *.* TO ana"), Statement::Grant {
        privileges: vec![Privilege::CreateUser, Privilege::Reload], level: PrivLevel::Global, account: ana("%"), grant_option: false });
    assert_eq!(first_of("REVOKE GRANT OPTION ON t FROM ana"), Statement::Revoke {
        privileges: vec![Privilege::GrantOption], level: PrivLevel::Table { db: None, table: "t".into() }, account: ana("%") });
    assert_eq!(first_of("REVOKE DELETE ON `shop`.`orders` FROM ana"), Statement::Revoke {
        privileges: vec![Privilege::Delete], level: PrivLevel::Table { db: Some("shop".into()), table: "orders".into() }, account: ana("%") });
    assert_eq!(first_of("GRANT USAGE ON * TO ana"), Statement::Grant {
        privileges: vec![Privilege::Usage], level: PrivLevel::CurrentDb, account: ana("%"), grant_option: false });
    assert_eq!(first_of("REVOKE ALL PRIVILEGES, GRANT OPTION FROM ana"), Statement::RevokeAll { account: ana("%") });
    assert_eq!(first_of("SHOW GRANTS"), Statement::ShowGrants { account: None });
    assert_eq!(first_of("SHOW GRANTS FOR ana@localhost"), Statement::ShowGrants { account: Some(ana("localhost")) });
    assert_eq!(first_of("FLUSH PRIVILEGES"), Statement::FlushPrivileges);
    assert_eq!(first_of("SHOW TABLES IN shop"), Statement::ShowTables { from: Some("shop".into()) });
    assert_eq!(first_of("SHOW TABLES"), Statement::ShowTables { from: None });
    assert!(parse("GRANT SELECT ON shop.* ana").is_err());
    assert!(parse("CREATE USER ana, bo").is_err());
    assert!(parse("GRANT FLY ON *.* TO ana").is_err());
}
```

- [ ] **Step 2: Run, expect failure** — `cargo test ... -p rustql-sql account_statements` → FAIL (types don't exist).

- [ ] **Step 3: Implement the types, the parser arms and the `ShowTables` change**, fixing every `match` the compiler reports. Engine: until Task 5, `ShowTables { from: Some(_) }` may return ERROR 1105 `SHOW TABLES FROM needs the server (--serve)` in the session; `from: None` behaves as today.

- [ ] **Step 4: Shell answers.** In `Session::database_statement` (`sysvars.rs`), every new account/privilege statement gives `ERROR 1105: {STATEMENT} needs the server (--serve)` with the names in Global Constraints (`AlterUserPassword` → `ALTER USER`, `RevokeAll` → `REVOKE`). Kind: control (no lock, no transaction).

- [ ] **Step 5: slt cases** appended to `server_sql.slt`:

```text
statement error ERROR 1105: CREATE USER needs the server (--serve)
CREATE USER ana

statement error ERROR 1105: GRANT needs the server (--serve)
GRANT SELECT ON *.* TO ana

statement error ERROR 1105: SHOW GRANTS needs the server (--serve)
SHOW GRANTS

statement error ERROR 1105: FLUSH PRIVILEGES needs the server (--serve)
FLUSH PRIVILEGES
```

- [ ] **Step 6: Run** `-p rustql-sql` and `-p rustql-engine --test slt` → PASS; pre-commit set.

- [ ] **Step 7: Commit** `feat(sql): account and privilege statements; SHOW TABLES FROM`

---

### Task 2: Password hashes and the grants model

**Files:**
- Move: `crates/server/src/sha1.rs` → `crates/engine/src/sha1.rs` (server re-imports it from the engine; `auth.rs` keeps working)
- Create: `crates/engine/src/password.rs`, `crates/engine/src/grants.rs`
- Modify: `crates/engine/src/lib.rs`, `crates/server/src/auth.rs`, `crates/server/src/lib.rs`
- Test: unit tests in `password.rs` and `grants.rs`

**Interfaces:**
- Produces (`rustql_engine::password`):
  - `pub fn hash_password(pw: &str) -> String` — `""` for empty, else `*` + 40 uppercase hex chars of SHA1(SHA1(pw)).
  - `pub fn native_matches_hash(hash: &str, scramble: &[u8; 20], response: &[u8]) -> bool` — empty hash accepts only an empty response; otherwise stage1 = response XOR SHA1(scramble ++ stage2), accept iff SHA1(stage1) == stage2 (constant-time compare). A malformed hash never matches.
- Produces (`rustql_engine::grants`):
  - `pub enum Priv { Select, Insert, Update, Delete, Create, Drop, Alter, Index, CreateUser, Reload, Super }` with `pub fn name(self) -> &'static str` (`"SELECT"`, …, `"CREATE USER"`).
  - `pub struct PrivSet` (bit set) with `contains`, `insert`, `remove`, `is_empty`, and `pub fn all_for(level: Level) -> PrivSet`.
  - `pub enum Level { Global, Database(String), Table(String, String) }` (names already lowercased).
  - `pub struct AccountKey { pub user: String, pub host: String }` (`Eq + Hash + Ord`).
  - `pub struct AccountRow { pub key: AccountKey, pub auth: String, pub global: PrivSet, pub global_grant: bool }`, `pub struct DbRow { key, db, privs, grant }`, `pub struct TableRow { key, db, table, privs, grant }`.
  - `pub struct Grants` built by `pub fn Grants::from_rows(users: Vec<AccountRow>, dbs: Vec<DbRow>, tables: Vec<TableRow>) -> Grants`, and:
    - `pub fn login(&self, user: &str, loopback: bool) -> Option<&AccountRow>` — loopback tries `localhost` then `%`; otherwise `%` only.
    - `pub fn exists(&self, key: &AccountKey) -> bool`
    - `pub fn allows(&self, key: &AccountKey, p: Priv, db: Option<&str>, table: Option<&str>) -> bool` — global, else db level, else table level (a missing account allows nothing).
    - `pub fn any_on_db(&self, key: &AccountKey, db: &str) -> bool` (any privilege global, on `db`, or on a table in `db`) and `pub fn any_on_table(&self, key, db, table) -> bool`.
    - `pub fn has_any_global(&self, key) -> bool`.
    - `pub fn can_grant(&self, key: &AccountKey, level: &Level, privs: PrivSet) -> bool` — holds `GRANT OPTION` at `level` or a level covering it, and holds every privilege of `privs` there (covering allowed).
    - `pub fn at_level(&self, key: &AccountKey, level: &Level) -> (PrivSet, bool)` (exactly that level, for REVOKE's 1141/1147 checks and the editor).
    - `pub fn show_grants(&self, key: &AccountKey) -> Option<Vec<String>>` in the exact format of Global Constraints.
    - `pub fn passwordless_any_host(&self) -> Vec<AccountKey>` (accounts with host `%` and empty `auth`).
- Parsing grant-table rows into these types and the skip rules live in Task 3.

- [ ] **Step 1: Tests** (names and key assertions):
  - `hash_password_matches_mysql`: `hash_password("root") == "*81F5E21E35407D884A6CD4A731AEBFB6AF209E1B"`; `hash_password("") == ""`.
  - `native_matches_hash_round_trip`: for a scramble `s`, `native_matches_hash(&hash_password("pw"), &s, &client_response("pw", &s))` is true (use the server's existing client-side function, moved or re-exported); wrong password false; empty hash + empty response true; empty hash + non-empty response false; `"garbage"` hash false.
  - `login_prefers_localhost`: accounts `ana@%` and `ana@localhost`; `login("ana", true)` → host `localhost`; `login("ana", false)` → `%`; only `ana@localhost` exists → `login("ana", false)` is `None`.
  - `levels_cover_downwards`: global `SELECT` allows `(shop, t)`; db `shop` `INSERT` allows `(shop, t)` and not `(blog, t)`; table `shop.t` `DELETE` allows only `(shop, t)`; `CREATE USER` at global only.
  - `any_on_db_counts_table_grants`: only `shop.t` `SELECT` → `any_on_db(shop)` true, `any_on_db(blog)` false.
  - `can_grant_needs_option_and_privileges`: db `shop` `SELECT,INSERT` with grant option → can grant `SELECT` on `shop.*` and on `shop.t`; not `DELETE`; without grant option → false; global grant option + global `ALL` → can grant anything anywhere.
  - `show_grants_format`:

```rust
assert_eq!(g.show_grants(&ana).unwrap(), vec![
    "GRANT USAGE ON *.* TO `ana`@`%`".to_string(),
    "GRANT SELECT, INSERT ON `shop`.* TO `ana`@`%` WITH GRANT OPTION".to_string(),
    "GRANT ALL PRIVILEGES ON `shop`.`orders` TO `ana`@`%`".to_string(),
]);
// root: every global privilege + grant option
assert_eq!(g.show_grants(&root).unwrap(), vec!["GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION".to_string()]);
```

- [ ] **Step 2: Run, expect failure** (`-p rustql-engine grants` and `password`).
- [ ] **Step 3: Implement**, moving `sha1.rs` and keeping `rustql-server`'s auth tests green.
- [ ] **Step 4: Run** → PASS; pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): password hashes and the grants model`

---

### Task 3: The `mysql` database, root bootstrap and protection

**Files:**
- Create: `crates/engine/src/accounts.rs` (grant tables: create, validate, read rows, write rows; bootstrap)
- Modify: `crates/engine/src/instance.rs`, `crates/engine/src/error.rs` (SQLSTATEs), `crates/engine/src/lib.rs`
- Test: `crates/engine/tests/accounts.rs` (new)

**Interfaces:**
- Consumes: Task 2 types; `Instance`, `Database::owned_session()`, `Session::execute_batch`.
- Produces:
  - `pub fn Instance::enable_accounts(&self, root_password: Option<&str>) -> Result<()>` — once per instance: opens (creating) `mysql` in the data folder and holds a permanent lease on it; creates any missing grant table with the exact DDL of Global Constraints; a table with other columns (names or order) → `Err(1105, "mysql.<table> has unexpected columns; move mysql.db aside to recreate it")`; no `user` rows → inserts `root@%` with every global privilege, `Grant_priv='Y'`, `hash_password(root_password.unwrap_or(""))`; `root_password` given and rows exist → sets `root@%` (inserting if missing) and any existing `root@localhost` to that hash with every global privilege and `Grant_priv='Y'`; then loads the snapshot.
  - `pub fn Instance::grants(&self) -> Option<Arc<Grants>>` — `None` until accounts are enabled.
  - `pub fn Instance::reload_grants(&self) -> Result<()>` — re-reads the three tables (through a session on `mysql`); on error the old snapshot stays.
  - `pub fn Instance::with_accounts<T>(&self, f: impl FnOnce(&mut Session<'_>) -> Result<T>) -> Result<T>` — takes the account-change mutex, runs `f` on a fresh session on `mysql` inside one transaction (commit on `Ok`, rollback on `Err`), then `reload_grants`. Task 4 uses it for every account statement.
  - Row reading (in `accounts.rs`): `Y`/`N` columns map to privileges; a row is skipped with an instance warning (`Instance::warnings`) naming the table and the key when its host isn't `%`/`localhost`, a `Y`/`N` column holds anything else, `Table_priv` has an unknown name, or the user is longer than 32 chars. `Db`/`Table_name` are lowercased on load.
  - Protection (in `Instance`/`Connection` paths): `drop_database`/`rename` of `mysql` (any case, either side of a rename) → 3552; `DROP TABLE`, `CREATE INDEX`, `DROP INDEX` on `user`, `db`, `tables_priv` while the current database is `mysql` → 3552 (checked in `Connection` before the statement runs, only when accounts are enabled).
  - The `mysql` lease held by the instance never blocks other connections from `USE mysql`.

- [ ] **Step 1: Tests** in `crates/engine/tests/accounts.rs` (reuse the TempDir helper style of `tests/instance.rs`):
  - `enable_creates_mysql_and_root`: fresh folder; `enable_accounts(Some("pw"))`; `mysql.db` exists; `SHOW DATABASES` (through a `Connection`) lists `mysql`; `grants().unwrap().login("root", false)` has `auth == hash_password("pw")`; `show_grants(root@%)` is the single `ALL PRIVILEGES … WITH GRANT OPTION` line.
  - `enable_without_password_gives_empty_root`: `enable_accounts(None)` → root auth `""`.
  - `restart_keeps_accounts_and_password_recovers`: enable with `pw`; insert `ana@%` through `with_accounts` (`INSERT INTO user VALUES ('%','ana','',...'N'...)`); reopen the instance and `enable_accounts(None)` → root auth still `hash("pw")`, `ana` exists; reopen and `enable_accounts(Some("new"))` → root auth `hash("new")`, `ana` still exists.
  - `recovery_resets_root_localhost_too`: a `root@localhost` row with another hash and no privileges; `enable_accounts(Some("x"))` → both root rows have `hash("x")` and all global privileges.
  - `bad_rows_are_skipped_with_warning`: a `user` row with `Host='10.0.0.%'` and one with `Select_priv='X'`; `reload_grants()` is `Ok`; neither account exists in the snapshot; `warnings()` has one entry per row naming `mysql.user`.
  - `unexpected_columns_refuse_to_start`: pre-create `mysql.db` with `CREATE TABLE user (a INT)` (via `Database::open`); `enable_accounts` → `Err` whose text contains `mysql.user has unexpected columns`.
  - `mysql_is_protected`: `DROP DATABASE mysql`, `RENAME DATABASE mysql TO m2`, `RENAME DATABASE shop TO MYSQL` (after creating `shop`; target case-insensitive is an existing name → 1007 is fine, but `DROP`/`RENAME` of `mysql` itself must be 3552); in `USE mysql`: `DROP TABLE user`, `CREATE INDEX i ON db (User)`, `DROP INDEX PRIMARY ON tables_priv` → `ERROR 3552: Access to system schema 'mysql' is rejected.`; `CREATE TABLE extra (a INT)` in `mysql` works.
  - `without_accounts_nothing_changes`: an instance where `enable_accounts` was never called: no `mysql.db` appears, `grants()` is `None`, `DROP DATABASE mysql` of a user-made `mysql` database works.
- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement.** Writes go through SQL on the `mysql` session; quote string values with one helper (`'` doubled, `\` doubled) in `accounts.rs`.
- [ ] **Step 4: Run** `-p rustql-engine --test accounts` and the existing `--test instance` → PASS; pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): mysql grant tables, root bootstrap and recovery`

---

### Task 4: Running account and privilege statements

**Files:**
- Modify: `crates/engine/src/connection.rs`, `crates/engine/src/accounts.rs`, `crates/engine/src/sysvars.rs` (`USER()`, `CURRENT_USER()`), `crates/engine/src/session.rs` (carry user values)
- Test: `crates/engine/tests/accounts.rs`

**Interfaces:**
- Consumes: Tasks 1-3.
- Produces:
  - `pub fn Connection::login(&mut self, account: AccountKey, client_host: &str)` — records the account and client host. A connection never logged in runs as the built-in all-powerful account (`account()` = `None`).
  - `pub fn Connection::account(&self) -> Option<&AccountKey>`, `pub fn Connection::client_host(&self) -> &str`.
  - `USER()` → `{login user}@{client host}`; `CURRENT_USER()` → `{account user}@{account host}`; both keep today's constant when not logged in. The values ride in the session settings, so they survive `USE`.
  - `Connection` runs `CreateUser`, `DropUser`, `AlterUserPassword`, `RenameUser`, `SetPassword`, `Grant`, `Revoke`, `RevokeAll`, `ShowGrants`, `FlushPrivileges` itself (they join `is_connection_statement`), each: if accounts aren't enabled → 1105 needs-the-server text; check the statement's own privilege (below); commit the open transaction; run inside `Instance::with_accounts` (reading the current rows, not the snapshot); result OK with 0 rows affected (`SHOW GRANTS`: rows).
  - Own-privilege rules (with `G` = the current snapshot, `me` = the connection's account; the built-in account passes every check):
    - `CREATE/DROP/RENAME USER`, `RevokeAll`: `CREATE USER` (global) else 1227 naming `CREATE USER`.
    - `ALTER USER`, `SET PASSWORD FOR x`: `CREATE USER`, unless `x == me`; `SET PASSWORD` without `FOR` = `me` (built-in account: 1105 `SET PASSWORD needs a logged-in account`).
    - `GRANT`/`REVOKE`: `G.can_grant(me, level, privs)`, else: `*.*` → 1227 naming `GRANT OPTION`; db level → 1044 for that database; table level → 1142 with `{PRIV}` = `GRANT`.
    - `SHOW GRANTS FOR x` (x ≠ me): `SELECT` on database `mysql`, else 1044 for `mysql`. An unknown `x` → 1141 for `x`.
    - `FLUSH PRIVILEGES`: `RELOAD`, else 1227 naming `RELOAD`.
  - Statement rules: host other than `%`/`localhost` → 1105 hosts text (before any privilege check); user empty or over 32 chars → 1396 for the statement; `CREATE USER` existing (no `IF NOT EXISTS`) / `DROP USER` missing (no `IF EXISTS`) / `ALTER USER` missing / `RENAME USER` from missing or to existing → 1396; `IF [NOT] EXISTS` no-op → OK. `GRANT` to a missing account → 1410; global-only privilege at db/table level → 1221; table level on a missing table → `ERROR 1146: Table '{db}.{table}' doesn't exist`; `*`/unqualified table with no current database → 1046. `ALL` expands to the level's privileges; `USAGE` adds nothing (a `GRANT USAGE … WITH GRANT OPTION` sets only the grant flag). `REVOKE` of a privilege not held at exactly that level → 1141 (global/db) or 1147 (table); a level left with no privileges and no grant option has its row deleted. `DROP USER` deletes the account's rows in all three tables; `RENAME USER` rewrites `Host`/`User` in all three.
  - `SHOW GRANTS` (no `FOR`) for the built-in account: 1105 `SHOW GRANTS needs a logged-in account`.

- [ ] **Step 1: Tests** (each opens an instance with accounts enabled and uses `Connection`s; `ana` logs in with `conn.login(AccountKey{user:"ana",host:"%"}, "localhost")`):
  - `create_grant_show_revoke_drop`: as root (logged in as `root@%`): `CREATE USER ana IDENTIFIED BY 'pw'`; `GRANT SELECT, INSERT ON shop.* TO ana WITH GRANT OPTION`; `GRANT ALL ON shop.orders TO ana`; `SHOW GRANTS FOR ana` returns exactly the three lines of Task 2's format test; `REVOKE INSERT ON shop.* FROM ana` → line 2 becomes `GRANT SELECT ON \`shop\`.* TO \`ana\`@\`%\` WITH GRANT OPTION`; `DROP USER ana` → `SHOW GRANTS FOR ana` is `ERROR 1141: There is no such grant defined for user 'ana' on host '%'` (the rule for an unknown account).
  - `account_errors`: `CREATE USER ana` twice → `ERROR 1396: Operation CREATE USER failed for 'ana'@'%'`; `DROP USER bo` → 1396 DROP USER; `CREATE USER IF NOT EXISTS ana` → OK; `CREATE USER 'x'@'10.0.0.1'` → 1105 hosts; `GRANT SELECT ON *.* TO nobody` → 1410; `GRANT RELOAD ON shop.* TO ana` → 1221; `GRANT SELECT ON shop.nope TO ana` (shop exists, no table) → 1146; `REVOKE DELETE ON shop.* FROM ana` (not held) → 1141; `REVOKE DELETE ON shop.t FROM ana` → `ERROR 1147: There is no such grant defined for user 'ana' on host '%' on table 't'`.
  - `privilege_on_account_statements`: ana (no privileges) runs `CREATE USER bo` → `ERROR 1227: Access denied; you need (at least one of) the CREATE USER privilege(s) for this operation`; `SET PASSWORD = 'new'` → OK and the snapshot's hash for ana is `hash_password("new")`; `ALTER USER root IDENTIFIED BY 'x'` → 1227; `FLUSH PRIVILEGES` → 1227 RELOAD; `SHOW GRANTS FOR root` → `ERROR 1044: Access denied for user 'ana'@'localhost' to database 'mysql'`; `SHOW GRANTS` → `GRANT USAGE ON *.* TO \`ana\`@\`%\``.
  - `grant_needs_grant_option`: ana with `SELECT ON shop.*` (no option) runs `GRANT SELECT ON shop.* TO bo` → `ERROR 1044: Access denied for user 'ana'@'localhost' to database 'shop'`; given the option, it works; `GRANT DELETE ON shop.* TO bo` → 1044.
  - `rename_moves_grants_and_live_connection_loses_them`: ana logged in on connection A with `SELECT ON shop.*`; root `RENAME USER ana TO anna`; `SHOW GRANTS FOR anna` shows the shop line; on A, `SELECT * FROM t` (in shop) → 1142 (account gone).
  - `user_functions`: ana logged in from `localhost`: `SELECT USER(), CURRENT_USER()` → `ana@localhost|ana@%`; after `USE shop` the same.
  - `account_statement_commits_transaction`: root `BEGIN; INSERT INTO t VALUES (1); CREATE USER bo` → `in_transaction()` false, and another connection sees the row.
  - `flush_reads_direct_edits`: as root in `mysql`: `INSERT INTO user VALUES ('%','cy','','Y','N',…)`; before flush `login("cy", false)` is `None`; `FLUSH PRIVILEGES`; `cy` exists with global `SELECT`; also a row `('10.0.0.%','dz',…)` present → flush OK, warning recorded (Review Focus 5).
  - `names_lowercased`: `GRANT SELECT ON Shop.Orders TO ana` (table exists as `orders`) → `SHOW GRANTS FOR ana` line ``GRANT SELECT ON `shop`.`orders` TO `ana`@`%` ``.
- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `-p rustql-engine` (lib, `--test accounts`, `--test instance`, `--test slt`) → PASS; pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): account and privilege statements`

---

### Task 5: Privilege checks on statements

**Files:**
- Create: `crates/engine/src/privcheck.rs` (what a statement needs; the check)
- Modify: `crates/engine/src/connection.rs` (call it in `batch_loop` for every parsed statement, logged-in connections only)
- Test: unit tests in `privcheck.rs`; `crates/engine/tests/accounts.rs`

**Interfaces:**
- Consumes: Tasks 2-4.
- Produces:
  - `pub(crate) enum Need { Table { privilege: Priv, db: String, table: String }, AnyOnTable { db: String, table: String }, Database { privilege: Priv, db: String }, AnyOnDb(String), Global(Priv) }`
  - `pub(crate) fn needs(stmt: &Statement, current_db: Option<&str>) -> Vec<Need>` (names lowercased):
    - `Select`/`Explain`: `SELECT` on each `FROM`/`JOIN` table; no table → nothing.
    - `Insert`: `INSERT` on the target.
    - `Update`: `UPDATE` on the target, plus `SELECT` on it when there is a `WHERE` or any `SET` value names a column.
    - `Delete`: `DELETE`, plus `SELECT` when there is a `WHERE`.
    - `CreateTable`: `CREATE` on the new table; `DropTable`: `DROP` on each; `CreateIndex`/`DropIndex`: `INDEX`.
    - `Analyze`: `SELECT` and `INSERT` on each table.
    - `Describe`, `ShowIndex`: `AnyOnTable`.
    - `CreateDatabase`: `Database { CREATE, name }`; `DropDatabase`: `Database { DROP, name }`; `RenameDatabase`: `Database { ALTER, from }`, `Database { DROP, from }`, `Database { CREATE, to }`.
    - `Use`, `ShowCreateDatabase`: `AnyOnDb`.
    - `SetVariables` with any `GLOBAL` assignment: `Global(Super)`.
    - Everything else (transactions, session `SET`, `SHOW TABLES/DATABASES/DATABASE STATUS` — filtered in Task 6 — and account statements, checked in Task 4): nothing.
  - `pub(crate) fn check(g: &Grants, me: &AccountKey, login_user: &str, client_host: &str, needs: &[Need]) -> Result<()>` — the first unmet need gives: `Table`/`AnyOnTable` → 1142 with `{PRIV}` = the privilege's name (for `AnyOnTable`, `SELECT`); `Database`/`AnyOnDb` → 1044; `Global` → 1227 naming the privilege. Messages use the login user and client host.
  - In `batch_loop`, the check runs on each statement before it joins a run (so an earlier statement of the same batch, e.g. a `GRANT`, is already in effect). Unchanged for not-logged-in connections and instances without accounts.

- [ ] **Step 1: Unit tests** for `needs` (one assertion per bullet above, e.g. `needs(UPDATE t SET a = a + 1, Some("shop"))` = `[Table{Update,shop,t}, Table{Select,shop,t}]`; `UPDATE t SET a = 1` = `[Table{Update,shop,t}]`; `SELECT 1` = `[]`; `SET GLOBAL innodb_lock_wait_timeout = 5` = `[Global(Super)]`), and in `tests/accounts.rs`:
  - `select_refused_then_granted`: ana with nothing: `SELECT * FROM t` in `shop` (she `USE`s it as root granted `INSERT ON shop.t` so `USE` passes) → `ERROR 1142: SELECT command denied to user 'ana'@'localhost' for table 't'`; root grants `SELECT ON shop.t`; ana's next `SELECT` works — no reconnect.
  - `join_names_the_missing_table`: `SELECT ON shop.orders` only → `SELECT * FROM orders JOIN items ON …` → 1142 for table `items`.
  - `update_with_where_needs_select`: `UPDATE ON shop.t` only → `UPDATE t SET a = 1` works; `UPDATE t SET a = 1 WHERE a = 2` → 1142 `SELECT`; `DELETE FROM t` with `DELETE` only works, with `WHERE` → 1142 `SELECT`.
  - `ddl_needs_its_privilege`: `CREATE TABLE x (a INT)` → 1142 `CREATE … for table 'x'`; with `CREATE ON shop.*` works; `DROP TABLE x` → 1142 `DROP`; `CREATE INDEX i ON t (a)` → 1142 `INDEX`.
  - `database_statements_need_privileges`: `CREATE DATABASE d` → `ERROR 1044: Access denied for user 'ana'@'localhost' to database 'd'`; with `CREATE ON d.*` (granted before `d` exists) works; `DROP DATABASE d` → 1044 until `DROP ON d.*`; `RENAME DATABASE d TO e` needs `ALTER`+`DROP` on `d` and `CREATE` on `e`.
  - `set_global_needs_super`: `SET GLOBAL innodb_lock_wait_timeout = 5` → `ERROR 1227: Access denied; you need (at least one of) the SUPER privilege(s) for this operation`; `SET SESSION innodb_lock_wait_timeout = 5` works.
  - `revoke_mid_transaction` (Review Focus 1): ana `BEGIN; SELECT * FROM t` works; root revokes `SELECT`; ana `SELECT * FROM t` → 1142; `ana.in_transaction()` still true; `COMMIT` works.
  - `rename_database_leaves_grants`: ana has `SELECT ON shop.*`; root `RENAME DATABASE shop TO store`; ana `USE store` → 1044; root `CREATE DATABASE shop`; ana `USE shop` works.
  - `batch_grant_then_use`: root runs one batch `GRANT SELECT ON shop.* TO ana`; ana's batch `SELECT * FROM t; SELECT * FROM u` (both in shop) works.
- [ ] **Step 2: Run, expect failure.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `-p rustql-engine` → PASS; pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): privilege checks on statements`

---

### Task 6: Lists, USE and SHOW TABLES FROM

**Files:**
- Modify: `crates/engine/src/connection.rs`, `crates/engine/src/instance.rs` (table names of another database)
- Test: `crates/engine/tests/accounts.rs`; `crates/engine/tests/instance.rs` (SHOW TABLES FROM without accounts)

**Interfaces:**
- Consumes: Tasks 2-5.
- Produces:
  - `ShowTables { from }` becomes a connection statement: `from: None` → the current database's tables (1046 with none); `from: Some(db)` → that database's tables without switching (`pub fn Instance::table_names(&self, db: &str) -> Result<(String /*stored spelling*/, Vec<String>)>`, 1049 when unknown), column name `Tables_in_{db}` with the database's stored spelling, as today's `SHOW TABLES`. For a logged-in connection: 1044 when `!any_on_db`; rows filtered to tables with `any_on_table`. Works with and without accounts.
  - `SHOW DATABASES`, `SHOW DATABASE STATUS`: rows filtered to databases with `any_on_db` (all of them with `has_any_global`), for logged-in connections.
  - `Use`/`select_db` for a logged-in connection: 1044 when `!any_on_db` (checked before leasing, so an unknown database without privilege also gives 1044).

- [ ] **Step 1: Tests:**
  - `lists_follow_privileges` (Review Focus 2): databases `shop` (tables `orders`, `items`) and `blog`; ana has `SELECT ON shop.orders`: `SHOW DATABASES` → exactly `shop`; `SHOW DATABASE STATUS` → one row `shop`; `USE shop` OK; `SHOW TABLES` → `orders` only; `USE blog` → 1044; `USE nope` → `ERROR 1044: Access denied for user 'ana'@'localhost' to database 'nope'`.
  - `global_privilege_sees_everything`: ana with global `SELECT` → `SHOW DATABASES` lists `blog`, `mysql`, `shop`.
  - `show_tables_from`: as root (and on an instance without accounts, in `tests/instance.rs`): `SHOW TABLES FROM shop` while current is `blog` → `items`, `orders`, current database unchanged; `SHOW TABLES IN nope` → 1049; ana: `SHOW TABLES FROM blog` → 1044, `SHOW TABLES FROM shop` → `orders`.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `-p rustql-engine` → PASS; pre-commit set.
- [ ] **Step 5: Commit** `feat(engine): privilege-filtered lists, USE checks, SHOW TABLES FROM`

---

### Task 7: Server login, CLI and docs

**Files:**
- Modify: `crates/server/src/conn.rs` (login), `crates/server/src/lib.rs` (`run` enables accounts; `Config.password` becomes the root password for `enable_accounts`), `crates/cli/src/main.rs` (exposure warning after the instance opens), `README.md`
- Modify: `crates/server/tests/support/mod.rs` (log in as other users)
- Test: `crates/server/tests/accounts.rs` (new); existing server tests stay green

**Interfaces:**
- Consumes: Tasks 2-6.
- Produces:
  - `run(&Target, …)` calls `instance.enable_accounts(cfg.password.as_deref())` after `Instance::open`; `serve(instance, …)` callers that pass an instance with accounts get account logins; an instance without accounts keeps today's single-`root`-password login (so in-process tests that build their own instance still work).
  - Handshake: `loopback` = peer IP is loopback; `g.login(user, loopback)`; no account or `!native_matches_hash(&row.auth, &salt, &auth)` → 1045 with `{host}` = `localhost` for loopback else the IP. On success `conn.login(row.key.clone(), host)`.
  - Then: a database named in the handshake → `conn.select_db` (Task 6's 1044 applies); none named, and the connection is in the server's starting database where the account has no privilege → it leaves to no database (plan ruling: the spec doesn't cover a starting database the account can't use; MySQL has no starting database, so "no database" is the MySQL-like outcome).
  - CLI: the warning for a server open to the network now runs after `enable_accounts` and names every `%` account from `passwordless_any_host()` (`warning: accounts without a password can log in from anywhere: 'root'@'%'`); no warning when the list is empty or the bind address is loopback.
  - README: a "Users and privileges" section: `mysql.db` appears in the data folder (also beside a `--serve FILE`), root's first password and `--password` recovery, the statements, the privilege table, what each statement needs, and the non-goals (no host patterns, no column privileges, no roles).

- [ ] **Step 1: Tests** in `crates/server/tests/accounts.rs` (real TCP through the test client in `support`):
  - `login_as_other_accounts`: start with `--password pw` (root); root creates `ana@'%'` `IDENTIFIED BY 'a1'` and `bo@localhost` `IDENTIFIED BY 'b1'`; ana logs in with `a1` → `SELECT CURRENT_USER()` = `ana@%`, `SELECT USER()` = `ana@localhost`; wrong password → `ERROR 1045: Access denied for user 'ana'@'localhost' (using password: YES)`; bo logs in from loopback → `CURRENT_USER()` `bo@localhost`; unknown user → 1045.
  - `login_database_needs_privilege`: ana connects naming database `shop` without privilege → `ERROR 1044: Access denied for user 'ana'@'localhost' to database 'shop'`; after `GRANT SELECT ON shop.* TO ana` the same login works.
  - `starting_database_without_privilege_lands_nowhere` (Review Focus 4): server started on `it.db`; ana (no privileges) logs in naming no database → `SELECT DATABASE()` is NULL, `SELECT 1` works, `SHOW TABLES` is 1046.
  - `grant_reaches_live_connection`: ana connected; root grants `SELECT ON shop.t`; ana's next `SELECT` on `t` works without reconnecting.
  - `restart_keeps_accounts_and_recovery` (Review Focus 3): restart the server folder without `--password` → ana logs in with `a1`, root with `pw`; restart with `--password new` → root logs in with `new`, not `pw`; ana still with `a1`.
- [ ] **Step 2: Run, expect failure. Step 3: Implement. Step 4: Run** `cargo test --workspace` → PASS; pre-commit set.
- [ ] **Step 5: Smoke test with the real `mysql` client.** In WSL build and start `target/release/rustql --serve --datadir /tmp/m9-smoke --port 3398 --password pw`; from Windows run Laragon's `mysql.exe -h 127.0.0.1 -P 3398 -u root -ppw -e "CREATE DATABASE shop; USE shop; CREATE TABLE t (a INT); CREATE USER ana IDENTIFIED BY 'a1'; GRANT SELECT ON shop.t TO ana; SHOW GRANTS FOR ana"`, then `mysql.exe … -u ana -pa1 -e "USE shop; SELECT * FROM t; INSERT INTO t VALUES (1)"`. Expected: the two `SHOW GRANTS` lines; ana's `SELECT` works, her `INSERT` is `ERROR 1142 (42000): INSERT command denied to user 'ana'@'localhost' for table 't'`. Record the output in the task report. Stop the server.
- [ ] **Step 6: Commit** `feat(server): logins against stored accounts; docs: users and privileges`
