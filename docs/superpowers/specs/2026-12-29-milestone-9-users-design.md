# Milestone 9: user accounts and privileges

## Intent

RustQL's server accepts one login: `root`, checked against the single
`--password` from the command line. This milestone adds MySQL-style user
accounts and privileges that the engine really enforces: `CREATE USER`,
`GRANT SELECT ON shop.* TO 'ana'`, and Ana is refused anything else with
MySQL's own errors.

Why: RustQL Admin gets a Users & privileges page (separate design in the
rustql-admin repo), and the engine gains one more real piece of MySQL
behaviour, in keeping with RustQL as a learning and portfolio DBMS
modelled on InnoDB and MySQL.

## Goals

- Accounts `'user'@'host'` stored in a real `mysql` database in the data
  folder, created on first start, with `root` holding every privilege.
- Account statements: `CREATE USER`, `DROP USER`, `ALTER USER … IDENTIFIED
  BY`, `RENAME USER`, `SET PASSWORD`.
- Privilege statements: `GRANT`, `REVOKE`, `SHOW GRANTS`, `FLUSH
  PRIVILEGES`.
- Every statement checked against the connected account's privileges at
  three levels: global (`*.*`), database (`db.*`), table (`db.tbl`).
- MySQL's error codes and message formats for refusals.
- Login checks the stored account (mysql_native_password, as today).

## Non-goals

- Column-level privileges, roles, proxy users, resource limits, password
  expiry or history, account locking, other authentication plugins, TLS.
- Host patterns beyond `%` and `localhost` (no `192.168.%`, no host names).
- Wildcards in database names in `GRANT` (`shop\_%`).
- Qualified table names (`mysql.user`) in queries: reading the grant
  tables means `USE mysql` (or a connection opened on it), as with any
  other database.
- Privileges in the embedded shell (`rustql FILE`, `-e`): it stays
  all-powerful, single-user, and refuses account statements.

## Anti-goals

- An account the engine can't enforce: every privilege in the list below
  is checked somewhere, or it is not in the list.
- Locking the owner out for good: there is always a way back in (see
  "Recovery").

## Approaches

- **Accounts only** (everyone can do everything): about half the work, but
  a privileges page would be decoration. Rejected by the user.
- **Real privileges, grant tables in a hidden system file:** the engine's
  own format, invisible to SQL. Simpler to protect, but needs its own
  crash safety and gives no way to inspect accounts with SQL.
- **Real privileges, grant tables in a `mysql` database (chosen):** the
  MySQL way. The tables are ordinary RustQL tables, so they are
  transactional and crash-safe for free, visible to `SELECT`, and `FLUSH
  PRIVILEGES` works the way MySQL users expect. Cost: the tables must be
  protected from the worst mistakes, and they must be re-read into memory
  after direct edits.

## Design

### The `mysql` database

- On server start (`--serve`, either form), the instance opens `mysql` in
  the data folder, creating `mysql.db` if missing. It is an ordinary
  database: it shows in `SHOW DATABASES` (to accounts with any privilege
  on it), can be `USE`d and queried.
- Three tables, created if missing (names and meanings follow MySQL;
  exact column types are the builder's call):
  - `user`: `Host`, `User`, `authentication_string`, and one `Y`/`N`
    column per global privilege (`Select_priv`, `Insert_priv`, …,
    `Create_user_priv`, `Reload_priv`, `Super_priv`, `Grant_priv`).
    Primary key (`Host`, `User`).
  - `db`: `Host`, `Db`, `User`, and one `Y`/`N` column per database-level
    privilege plus `Grant_priv`. Primary key (`Host`, `Db`, `User`).
  - `tables_priv`: `Host`, `Db`, `User`, `Table_name`, `Table_priv` (a
    comma-separated list in MySQL's spelling, e.g. `Select,Insert`).
    Primary key (`Host`, `Db`, `User`, `Table_name`).
- If a table exists with the wrong columns, start-up fails with a clear
  message naming the table (the owner fixes or moves `mysql.db`).
- The instance holds a permanent lease on `mysql`, so it can't be dropped
  or renamed while the server runs; on top of that `DROP DATABASE mysql`
  and `RENAME DATABASE mysql …` are refused with ERROR 3552 (`Access to
  system schema 'mysql' is rejected.`), and `CREATE DATABASE` of a name
  equal to `mysql` (any case) reports 1007 as usual.
- Serving a single file (`--serve admin.db`) creates `mysql.db` next to it,
  since that folder is the data folder. The README says so.

### Accounts

- An account is (`User`, `Host`). `User`: 1 to 32 characters, case
  sensitive, any characters (quoted). `Host`: `%` or `localhost` only;
  anything else is refused with ERROR 1105 (`Only '%' and 'localhost'
  hosts are supported`). An omitted host means `%`.
- Account names in statements: `name`, `'name'`, `` `name` ``,
  `'name'@'host'` (quotes of either kind on each part).
- Passwords are stored as MySQL's native hash: `*` + uppercase hex of
  SHA1(SHA1(password)); an empty password is stored as the empty string.
  The plain password is never stored or logged.

### Login

- The server finds the account for (login user, client): a loopback client
  (127.0.0.1 or ::1) matches `localhost` first, then `%`; any other client
  matches `%` only. No account, or a wrong password: ERROR 1045 as today
  (`Access denied for user 'ana'@'localhost' (using password: YES)`; the
  host in the message is the client's: `localhost` for loopback, else the
  IP).
- The handshake's verify step checks the response against the stored hash
  (the native scheme only needs SHA1(SHA1(password)), so no plain
  password is needed).
- A connection remembers its account (`'ana'@'%'`) and its client host.
  `USER()` returns `ana@localhost` (login user @ client host);
  `CURRENT_USER()` returns `ana@%` (the matched account).
- A login naming a starting database it has no privilege on: ERROR 1044
  (`Access denied for user 'ana'@'localhost' to database 'shop'`).

### Root and recovery

- First start (no `user` rows): the instance creates `'root'@'%'` with
  every global privilege and `GRANT OPTION`, password from `--password`,
  or empty if none was given.
- Any later start with `--password PW`: `'root'@'%'` gets password `PW`
  and every global privilege plus `GRANT OPTION`, created if missing. This
  is the documented way back in after a lost password or a broken grant.
  If a `'root'@'localhost'` account exists it gets the same password and
  privileges, since loopback logins try `localhost` first. Without
  `--password`, the stored accounts stand.
- The existing warning for a server open to the network without a password
  now runs after the instance opens and names every `%` account with an
  empty password.

### Privileges

| Privilege | Levels | Allows |
|---|---|---|
| `SELECT` | global, db, table | reading rows; `DESCRIBE` and `SHOW INDEX` (any privilege on the table suffices for these two) |
| `INSERT` | global, db, table | `INSERT` |
| `UPDATE` | global, db, table | `UPDATE` |
| `DELETE` | global, db, table | `DELETE` |
| `CREATE` | global, db, table | `CREATE TABLE`, `CREATE DATABASE` |
| `DROP` | global, db, table | `DROP TABLE`, `DROP DATABASE` |
| `ALTER` | global, db, table | `RENAME DATABASE` (with the rule below); kept for MySQL parity and for a future `ALTER TABLE`, which RustQL doesn't have yet |
| `INDEX` | global, db, table | `CREATE INDEX`, `DROP INDEX` |
| `CREATE USER` | global | `CREATE/DROP/RENAME USER`, `ALTER USER` and `SET PASSWORD FOR` others |
| `RELOAD` | global | `FLUSH PRIVILEGES` |
| `SUPER` | global | `SET GLOBAL …` |
| `GRANT OPTION` | global, db, table | granting/revoking privileges one holds at that level |

- `ALL [PRIVILEGES]` means every privilege valid at the level, except
  `GRANT OPTION`. `USAGE` means none (`GRANT USAGE ON *.* TO …` is valid
  and changes nothing).
- A privilege held at a level covers everything beneath it: global covers
  every database, database covers its tables.
- Grants on a database that doesn't exist are allowed; on a table that
  doesn't exist, ERROR 1146. Dropping a table or database leaves its
  grants in place (as MySQL); `DROP USER` removes all the account's grants;
  `RENAME USER` moves them.

### What each statement needs

Checked before the statement runs, by walking its parsed form; every
table named anywhere (joins, subqueries) is checked.

- `SELECT`, `EXPLAIN [ANALYZE] SELECT`: `SELECT` on each table read.
- `INSERT`: `INSERT` on the target, and `SELECT` on any table read by an
  `INSERT … SELECT` or a subquery.
- `UPDATE`, `DELETE`: their privilege on the target, plus `SELECT` on it
  when the statement reads column values (a `WHERE`, or a `SET`
  expression naming a column), plus `SELECT` on tables in subqueries.
  (MySQL's rule.)
- `CREATE TABLE`: `CREATE` on the new table (held at any level that covers
  it); `DROP TABLE`: `DROP` on each; `CREATE INDEX`, `DROP INDEX`:
  `INDEX` on the table.
- `ANALYZE TABLE` (and histogram forms): `SELECT` and `INSERT` on each
  table (MySQL's rule).
- `SHOW TABLES`: lists only tables the account has some privilege on
  (any level). `SHOW DATABASES`, `SHOW DATABASE STATUS`: list only
  databases the account has some privilege on (or all, with any global
  privilege).
- `USE db`, `SHOW CREATE DATABASE db`: some privilege on `db` or inside
  it, else 1044.
- `CREATE DATABASE`: `CREATE` on it (global or that database's level);
  `DROP DATABASE`: `DROP` on it; `RENAME DATABASE a TO b`: `ALTER` and
  `DROP` on `a`, `CREATE` on `b`. Refusals: 1044.
- `SET GLOBAL`: `SUPER`, else 1227. Session settings, transactions,
  `SHOW GRANTS` (for oneself), `SET PASSWORD = …` (own password): no
  privilege.
- Account and privilege statements: see below.

Refusal errors (MySQL's codes and wording; `{host}` is the client host as
in login errors):

- 1142 `{PRIV} command denied to user '{user}'@'{host}' for table '{table}'`
  (table-level statements; `{PRIV}` is the statement's name, e.g. `SELECT`,
  `INSERT`, `CREATE`).
- 1044 `Access denied for user '{user}'@'{host}' to database '{db}'`
  (database-level statements, `USE`, login).
- 1227 `Access denied; you need (at least one of) the {PRIV} privilege(s)
  for this operation` (global-only privileges).

### Account statements

- `CREATE USER [IF NOT EXISTS] acct [IDENTIFIED BY 'pw']`: needs `CREATE
  USER`. Exists (without `IF NOT EXISTS`): 1396 `Operation CREATE USER
  failed for 'ana'@'%'`. New accounts hold no privileges.
- `DROP USER [IF EXISTS] acct`: needs `CREATE USER`. Missing: 1396
  `Operation DROP USER failed for …`. Connections already logged in as it
  carry on (MySQL); their privileges are now none.
- `ALTER USER acct IDENTIFIED BY 'pw'`: needs `CREATE USER`, unless `acct`
  is the connection's own account. Missing: 1396.
- `RENAME USER old TO new`: needs `CREATE USER`. Missing old or existing
  new: 1396 `Operation RENAME USER failed for …`.
- `SET PASSWORD = 'pw'` (own account) and `SET PASSWORD FOR acct = 'pw'`
  (needs `CREATE USER` unless own): same effect as `ALTER USER`.
- One account per statement (MySQL allows lists; not here).

### Privilege statements

- `GRANT priv[, priv…] ON level TO acct [WITH GRANT OPTION]`, `level` one
  of `*.*`, `db.*`, `*` (current database, else 1046), `db.tbl`, `tbl`
  (current database). The grantor needs `GRANT OPTION` at a level covering
  `level` and every privilege being granted, else 1044/1142 as for the
  level. The account must exist: else 1410 `You are not allowed to create
  a user with GRANT`. Global-only privileges at db or table level: 1221
  `Incorrect usage of DB GRANT and GLOBAL PRIVILEGES`.
- `REVOKE priv[, priv…] ON level FROM acct`: same grantor rule. Revoking
  what isn't held at exactly that level: 1141 `There is no such grant
  defined for user 'ana' on host '%'` (or 1147 `There is no such grant
  defined for user 'ana' on host '%' on table 't'` at table level).
  `GRANT OPTION` is accepted in the list (`REVOKE GRANT OPTION ON shop.*
  FROM ana`); granting it alone is `GRANT USAGE ON … WITH GRANT OPTION`.
  `REVOKE ALL PRIVILEGES, GRANT OPTION FROM acct`: removes every grant at
  every level; needs `CREATE USER`.
- `SHOW GRANTS [FOR acct]`: for another account needs `SELECT` on the
  `mysql` database (MySQL's rule). Result: one column named
  `Grants for {user}@{host}`, one row per level, in this order and form:
  - first, always: `GRANT {privs|USAGE} ON *.* TO `{user}`@`{host}``
    (`USAGE` when no global privileges),
  - then each database level, then each table level, sorted by name,
  - `{privs}` in the table's order above, comma-space separated, or
    `ALL PRIVILEGES` when every privilege of the level is held,
  - database and table names in backticks (`` `shop`.* ``,
    `` `shop`.`orders` ``), with ` WITH GRANT OPTION` appended when held.
- `FLUSH PRIVILEGES`: needs `RELOAD`; re-reads the grant tables into
  memory (for direct `INSERT`/`UPDATE`/`DELETE` on them, as in MySQL).

All account and privilege statements commit the connection's open
transaction first (MySQL's implicit commit), then write the grant tables
in their own transaction on `mysql`, then update the in-memory copy.

### Where it lives (my calls)

- A grants cache on the instance (`Instance`), loaded from `mysql` at
  start, behind a read-write lock; account and privilege statements are
  serialized by one mutex, write the tables through an internal session on
  `mysql`, then swap the cache.
- `Connection` carries its account and client host; the privilege check
  runs in `Connection` before a statement reaches the session, reading
  the cache. Changes apply from each connection's next statement (simpler
  than MySQL, where global changes wait for a reconnect).
- The embedded shell and engine tests that don't go through the server
  run as an all-powerful built-in account; account statements there give
  ERROR 1105 `… needs the server (--serve)`, as database statements did in
  M8.
- `SHOW TABLES [FROM|IN db]`: the `FROM db` form is added (lists the
  tables of `db` without switching; same privilege filter, 1049 for an
  unknown `db`, 1044 without any privilege on it). RustQL Admin's grants
  editor needs it to offer tables of other databases.

### Rules settled after review (my calls)

- **Name case.** Database and table names in grants are stored, matched
  and shown lowercased, like everywhere else in the engine: `GRANT … ON
  Shop.*` is the grant on `shop`, and `SHOW GRANTS` prints `` `shop`.* ``.
  User names stay case sensitive (MySQL).
- **`RENAME DATABASE` leaves grants on the old name**, as `DROP DATABASE`
  does and as MySQL does when tables move between databases: after
  `RENAME DATABASE shop TO store`, grants on `shop` don't cover `store`,
  and a later `CREATE DATABASE shop` is covered by them again. No write to
  `mysql` happens inside a rename.
- **Rows M9 can't represent** (a host other than `%`/`localhost`, a
  privilege column not `Y`/`N`, an unknown name in `Table_priv`, an
  over-long user) are skipped with a warning on the server's standard
  error, at start-up and at `FLUSH PRIVILEGES`. A missing or malformed
  grant table at `FLUSH PRIVILEGES` is an error (1146 or 1105) and the
  previous in-memory copy stays.
- **The three grant tables are protected**: `DROP TABLE`, `CREATE INDEX`
  and `DROP INDEX` on `mysql.user`, `mysql.db` and `mysql.tables_priv`
  are refused with 3552. Other tables in `mysql` are ordinary. Direct
  `INSERT`/`UPDATE`/`DELETE` on the grant tables is allowed (with the
  privileges), followed by `FLUSH PRIVILEGES`.
- **Account statements read the tables, not the cache**: each one reads
  the current rows inside its own transaction, writes, commits, then
  reloads the whole in-memory copy from the tables (so unflushed direct
  edits are picked up rather than overwritten).
- **Connections hold their account's name.** After `RENAME USER` or `DROP
  USER`, a connection logged in under the old name has no account and so
  no privileges from its next statement; it isn't disconnected.
- `SELECT` with no table (`SELECT 1`, `SELECT USER()`) needs no privilege.
- At login, a starting database the account has no privilege on gives
  1044 whether or not it exists (MySQL doesn't reveal which).
- The SHA1 code moves from the server crate into the engine (or a shared
  place) so the engine can hash passwords; still no crates.

## Testing

- sql: parser tests for every new statement and account-name form.
- engine: privilege checks per statement kind (allowed and refused, with
  exact error text), level coverage (global → db → table), grants after
  `DROP USER`/`RENAME USER`, `SHOW GRANTS` text, `FLUSH PRIVILEGES` after
  direct edits, protection of `mysql`, the root/recovery rules, and slt
  files for the account and grant statements.
- server: login as several accounts, `localhost` vs `%` matching, 1045 and
  1044 at login, `USER()`/`CURRENT_USER()`, a privilege change seen by
  another live connection's next statement, restart keeps accounts,
  `--password` recovery.
- A manual check with the MySQL 8 client.

## Left to the builder

Exact column types of the grant tables, internal type names, how the
statement walk is organised, and the internal session's shape, as long as
the behaviour and messages above hold.
