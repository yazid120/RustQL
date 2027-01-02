mod support;

use rustql_server::Config;
use rustql_server::proto::{
    SERVER_MORE_RESULTS_EXISTS, SERVER_STATUS_AUTOCOMMIT, SERVER_STATUS_IN_TRANS,
};
use support::{Client, ClientOpts, Reply, TestDb, start_server};

fn connect(opts: ClientOpts) -> (Client, TestDb) {
    let (addr, db) = start_server(Config::default());
    let c = Client::connect(addr, "root", "", Some(db.name()), opts).unwrap();
    (c, db)
}

fn multi() -> ClientOpts {
    ClientOpts {
        multi_statements: true,
        ..ClientOpts::default()
    }
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

/// Runs `sql`, expecting a single OK.
fn ok(c: &mut Client, sql: &str) -> (u64, u64, u16) {
    match &c.query(sql.as_bytes())[..] {
        [
            Reply::Ok {
                affected,
                last_insert_id,
                status,
            },
        ] => (*affected, *last_insert_id, *status),
        r => panic!("{sql}: {r:?}"),
    }
}

/// Runs `sql`, expecting a single result set; returns its rows.
fn rows(c: &mut Client, sql: &str) -> Vec<Vec<Option<String>>> {
    match c.query(sql.as_bytes()).as_slice() {
        [Reply::Rows { rows, .. }] => rows.clone(),
        r => panic!("{sql}: {r:?}"),
    }
}

/// Runs `sql`, expecting a single ERR; returns (code, state, msg).
fn err(c: &mut Client, sql: &[u8]) -> (u16, String, String) {
    match c.query(sql).as_slice() {
        [Reply::Err { code, state, msg }] => (*code, state.clone(), msg.clone()),
        r => panic!("{:?}: {r:?}", String::from_utf8_lossy(sql)),
    }
}

#[test]
fn select_with_nulls_and_types() {
    for deprecate_eof in [true, false] {
        let (mut c, _db) = connect(ClientOpts {
            deprecate_eof,
            ..ClientOpts::default()
        });
        ok(
            &mut c,
            "CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10), d DATE)",
        );
        ok(
            &mut c,
            "INSERT INTO t VALUES (1, 'a', '2024-01-02'), (2, NULL, NULL)",
        );
        match c.query(b"SELECT * FROM t ORDER BY id").as_slice() {
            [
                Reply::Rows {
                    columns,
                    rows,
                    status,
                },
            ] => {
                let shape: Vec<(&str, u8)> =
                    columns.iter().map(|(n, t, _)| (n.as_str(), *t)).collect();
                assert_eq!(shape, [("id", 0x03), ("name", 0xFD), ("d", 0x0A)]);
                assert_eq!(
                    rows,
                    &[
                        vec![s("1"), s("a"), s("2024-01-02")],
                        vec![s("2"), None, None]
                    ]
                );
                assert_eq!(*status, SERVER_STATUS_AUTOCOMMIT, "eof={deprecate_eof}");
            }
            r => panic!("eof={deprecate_eof}: {r:?}"),
        }
        // The connection is still in step.
        assert_eq!(rows(&mut c, "SELECT 1"), [vec![s("1")]]);
    }
}

#[test]
fn version_comment_query() {
    let (mut c, _db) = connect(ClientOpts::default());
    match c.query(b"select @@version_comment limit 1").as_slice() {
        [Reply::Rows { columns, rows, .. }] => {
            assert_eq!(columns.len(), 1);
            assert_eq!(columns[0].0, "@@version_comment");
            assert_eq!(rows, &[vec![s("RustQL")]]);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn affected_and_insert_id() {
    let (mut c, _db) = connect(ClientOpts::default());
    ok(
        &mut c,
        "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
    );
    let (affected, last, status) = ok(&mut c, "INSERT INTO t (v) VALUES (5), (6)");
    assert_eq!((affected, last), (2, 1));
    assert_eq!(status, SERVER_STATUS_AUTOCOMMIT);
    let (affected, last, _) = ok(&mut c, "UPDATE t SET v = 7 WHERE id = 2");
    assert_eq!((affected, last), (1, 0));
}

#[test]
fn multi_statement_results_and_flags() {
    let (mut c, _db) = connect(multi());
    ok(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)");
    let r = c.query(b"SELECT 1; INSERT INTO t VALUES (1); SELECT 2");
    assert_eq!(r.len(), 3, "{r:?}");
    match &r[0] {
        Reply::Rows { rows, status, .. } => {
            assert_eq!(rows, &[vec![s("1")]]);
            assert_eq!(
                *status,
                SERVER_STATUS_AUTOCOMMIT | SERVER_MORE_RESULTS_EXISTS
            );
        }
        r => panic!("{r:?}"),
    }
    match &r[1] {
        Reply::Ok {
            affected, status, ..
        } => {
            assert_eq!(*affected, 1);
            assert_eq!(
                *status,
                SERVER_STATUS_AUTOCOMMIT | SERVER_MORE_RESULTS_EXISTS
            );
        }
        r => panic!("{r:?}"),
    }
    match &r[2] {
        Reply::Rows { rows, status, .. } => {
            assert_eq!(rows, &[vec![s("2")]]);
            assert_eq!(*status, SERVER_STATUS_AUTOCOMMIT);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn multi_statement_error_stops() {
    let (mut c, _db) = connect(multi());
    ok(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)");
    let r = c.query(b"INSERT INTO t VALUES (1); SELCT; INSERT INTO t VALUES (2)");
    match r.as_slice() {
        [Reply::Ok { status, .. }, Reply::Err { code, state, .. }] => {
            assert_ne!(status & SERVER_MORE_RESULTS_EXISTS, 0);
            assert_eq!((*code, state.as_str()), (1064, "42000"));
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(rows(&mut c, "SELECT id FROM t"), [vec![s("1")]]);
}

#[test]
fn multi_statement_refused_without_flag() {
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)");
    let (code, state, msg) = err(&mut c, b"SELECT 1; INSERT INTO t VALUES (1)");
    assert_eq!((code, state.as_str()), (1064, "42000"));
    assert!(
        msg.starts_with("You have an error in your SQL syntax;")
            && msg.contains("near 'INSERT INTO t VALUES (1)'"),
        "{msg}"
    );
    // Nothing ran.
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM t"), [vec![s("0")]]);
    assert_eq!(rows(&mut c, "SELECT 1;"), [vec![s("1")]]);
    assert_eq!(rows(&mut c, "SELECT 1; -- done"), [vec![s("1")]]);
}

#[test]
fn empty_query_is_1065() {
    for opts in [ClientOpts::default(), multi()] {
        let (mut c, _db) = connect(opts);
        for sql in [&b""[..], b";", b"/* nothing */", b"  -- x\n"] {
            let (code, state, msg) = err(&mut c, sql);
            assert_eq!((code, state.as_str()), (1065, "42000"), "{sql:?}");
            assert_eq!(msg, "Query was empty");
        }
        assert_eq!(rows(&mut c, "SELECT 1"), [vec![s("1")]]);
    }
}

#[test]
fn invalid_utf8_is_1300_and_connection_survives() {
    let (mut c, _db) = connect(ClientOpts::default());
    let (code, state, msg) = err(&mut c, b"SELECT 'caf\xE9'");
    assert_eq!((code, state.as_str()), (1300, "HY000"));
    assert!(
        msg.starts_with("Invalid utf8mb4 character string: '") && msg.contains("\\xE9"),
        "{msg}"
    );
    assert_eq!(rows(&mut c, "SELECT 'café'"), [vec![s("café")]]);
}

#[test]
fn error_has_sqlstate() {
    let (mut c, _db) = connect(ClientOpts::default());
    let (code, state, msg) = err(&mut c, b"SELECT * FROM nosuch");
    assert_eq!((code, state.as_str()), (1146, "42S02"));
    assert!(
        msg.starts_with("Table '") && !msg.starts_with("ERROR"),
        "{msg}"
    );
}

#[test]
fn big_result_crosses_packet_boundary() {
    // TEXT columns hold at most 64 KiB, so the value is a literal: the
    // query and the row are both over one 16 MiB frame.
    let (mut c, _db) = connect(ClientOpts::default());
    let big: String = (0..17 << 20)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect();
    let sql = format!("SELECT '{big}' AS v, 1");
    match c.query(sql.as_bytes()).as_slice() {
        [Reply::Rows { rows, .. }] => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][0].as_deref().map(str::len), Some(big.len()));
            assert!(rows[0][0].as_deref() == Some(big.as_str()));
            assert_eq!(rows[0][1], s("1"));
        }
        r => panic!("{:?}", r.len()),
    }
    assert_eq!(rows(&mut c, "SELECT 2"), [vec![s("2")]]);
}

#[test]
fn transaction_status_flags() {
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)");
    let (_, _, status) = ok(&mut c, "SET autocommit = 0");
    assert_eq!(
        status & (SERVER_STATUS_AUTOCOMMIT | SERVER_STATUS_IN_TRANS),
        0
    );
    let (_, _, status) = ok(&mut c, "INSERT INTO t VALUES (1)");
    assert_eq!(status, SERVER_STATUS_IN_TRANS);
    let (_, _, status) = ok(&mut c, "COMMIT");
    assert_eq!(status, 0);
    let (_, _, status) = ok(&mut c, "SET autocommit = 1");
    assert_eq!(status, SERVER_STATUS_AUTOCOMMIT);
    let (_, _, status) = ok(&mut c, "BEGIN");
    assert_eq!(status, SERVER_STATUS_AUTOCOMMIT | SERVER_STATUS_IN_TRANS);
    match c.query(b"SELECT id FROM t").as_slice() {
        [Reply::Rows { status, .. }] => {
            assert_eq!(*status, SERVER_STATUS_AUTOCOMMIT | SERVER_STATUS_IN_TRANS)
        }
        r => panic!("{r:?}"),
    }
    let (_, _, status) = ok(&mut c, "ROLLBACK");
    assert_eq!(status, SERVER_STATUS_AUTOCOMMIT);
}

#[test]
fn status_command_charset_query() {
    // What the mysql CLI's `status` runs.
    let (mut c, _db) = connect(ClientOpts::default());
    assert_eq!(
        rows(
            &mut c,
            "select @@character_set_client, @@character_set_connection, \
             @@character_set_server, @@character_set_database limit 1"
        ),
        [vec![s("utf8mb4"); 4]]
    );
    assert_eq!(
        rows(&mut c, "SELECT @@collation_database"),
        [vec![s("utf8mb4_general_ci")]]
    );
}

#[test]
fn set_option_toggles_multi_statements() {
    // PHP's mysqli::multi_query turns multi-statements on with COM_SET_OPTION
    // on a connection opened without CLIENT_MULTI_STATEMENTS. mysqlnd does not
    // ask for DEPRECATE_EOF, so the answer is a classic EOF packet there.
    for deprecate_eof in [true, false] {
        let (mut c, _db) = connect(ClientOpts {
            deprecate_eof,
            ..ClientOpts::default()
        });
        assert_eq!(err(&mut c, b"SELECT 1; SELECT 2").0, 1064);
        match c.set_option(0) {
            Reply::Ok { status, .. } => assert_eq!(status, SERVER_STATUS_AUTOCOMMIT),
            r => panic!("eof={deprecate_eof}: {r:?}"),
        }
        let r = c.query(b"SELECT 1; SELECT 2");
        assert_eq!(r.len(), 2, "eof={deprecate_eof}: {r:?}");
        assert!(matches!(c.set_option(1), Reply::Ok { .. }));
        assert_eq!(err(&mut c, b"SELECT 1; SELECT 2").0, 1064);
        match c.set_option(7) {
            Reply::Err { code, .. } => assert_eq!(code, 1047),
            r => panic!("{r:?}"),
        }
        assert_eq!(rows(&mut c, "SELECT 3"), [vec![s("3")]]);
    }
}

/// Client SQL nested past the parser's depth limit is an error reply, not a
/// crash of the connection thread's stack, and the connection stays usable.
#[test]
fn deeply_nested_sql_is_an_error_and_the_connection_survives() {
    let (mut c, _db) = connect(ClientOpts::default());
    let depth = 128 + 10;
    let parens = format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth));
    let subs = format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth));
    for sql in [parens, subs] {
        let (code, _, _) = err(&mut c, sql.as_bytes());
        assert_eq!(code, 1064);
        assert_eq!(rows(&mut c, "SELECT 1"), vec![vec![s("1")]]);
    }
}

#[test]
fn subqueries_and_cross_database_join() {
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE DATABASE a");
    ok(&mut c, "CREATE DATABASE b");
    ok(&mut c, "USE b");
    ok(&mut c, "CREATE TABLE u (id INT PRIMARY KEY, grp INT)");
    ok(&mut c, "INSERT INTO u VALUES (7, 10), (8, 30)");
    ok(&mut c, "USE a");
    ok(
        &mut c,
        "CREATE TABLE t (id INT PRIMARY KEY, grp INT, name VARCHAR(10))",
    );
    ok(
        &mut c,
        "INSERT INTO t VALUES (1, 10, 'x'), (2, 20, 'y'), (3, 10, 'z')",
    );

    // Correlated subquery: rows of t whose group also exists in b.u.
    assert_eq!(
        rows(
            &mut c,
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM b.u WHERE u.grp = t.grp) ORDER BY id"
        ),
        [vec![s("1")], vec![s("3")]]
    );
    // Join across databases.
    assert_eq!(
        rows(
            &mut c,
            "SELECT t.id, u.id FROM a.t JOIN b.u ON t.grp = u.grp ORDER BY t.id"
        ),
        [vec![s("1"), s("7")], vec![s("3"), s("7")]]
    );
    // Derived table.
    assert_eq!(
        rows(&mut c, "SELECT d.m FROM (SELECT MAX(id) AS m FROM t) AS d"),
        [vec![s("3")]]
    );

    // INSERT ... SELECT from another database.
    assert_eq!(
        ok(&mut c, "INSERT INTO a.t SELECT id + 100, grp, 'n' FROM b.u").0,
        2
    );
    assert_eq!(
        rows(&mut c, "SELECT COUNT(*) FROM t WHERE name = 'n'"),
        [vec![s("2")]]
    );

    // Writes to another database are refused; the connection stays usable.
    let (code, _, msg) = err(&mut c, b"INSERT INTO b.u VALUES (9, 9)");
    assert_eq!(code, 1235);
    assert!(msg.contains("writing to another database"), "{msg}");
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM b.u"), [vec![s("2")]]);

    // Missing table text names the database.
    let (code, _, msg) = err(&mut c, b"SELECT * FROM b.nope");
    assert_eq!(code, 1146);
    assert!(msg.contains("'b.nope'"), "{msg}");

    // A scalar subquery column is typed like any computed column: MAX(id) is
    // BIGINT, a text value is TEXT (0xFC) as for other expressions.
    match c
        .query(b"SELECT (SELECT MAX(id) FROM t) AS m, (SELECT name FROM t WHERE id = 1) AS n")
        .as_slice()
    {
        [Reply::Rows { columns, rows, .. }] => {
            let shape: Vec<(&str, u8)> = columns.iter().map(|(n, t, _)| (n.as_str(), *t)).collect();
            assert_eq!(shape, [("m", 0x08), ("n", 0xFC)]);
            assert_eq!(rows, &[vec![s("108"), s("x")]]);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn expression_metadata_unchanged() {
    // The wire types of expressions without functions, as the build before
    // plan-time typing gave them from their values.
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE t (a INT)");
    ok(&mut c, "INSERT INTO t VALUES (3)");
    match c
        .query(b"SELECT 1+1, 1/2, -a, (SELECT MAX(a) FROM t), @@wait_timeout FROM t")
        .as_slice()
    {
        [Reply::Rows { columns, .. }] => {
            let types: Vec<u8> = columns.iter().map(|(_, t, _)| *t).collect();
            assert_eq!(types, [0x08, 0x05, 0x08, 0x08, 0x08]);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn function_column_metadata() {
    // Function results have plan-time types; values still arrive as text.
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE t (s VARCHAR(10))");
    ok(&mut c, "INSERT INTO t VALUES ('abc')");
    match c
        .query(
            b"SELECT LENGTH(s), COALESCE(1, 2), ROUND(1.5, 1), SQRT(2), CONCAT(s, 'x'), \
              IF(1, 'a', 2), CURDATE(), NOW() FROM t",
        )
        .as_slice()
    {
        [Reply::Rows { columns, rows, .. }] => {
            let types: Vec<u8> = columns.iter().map(|(_, t, _)| *t).collect();
            assert_eq!(
                types,
                [0x08, 0x08, 0x05, 0x05, 0xFD, 0xFD, 0x0A, 0x0C],
                "{columns:?}"
            );
            assert_eq!(rows.len(), 1);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn alter_table_over_the_wire() {
    let (mut c, _db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE t (id INT PRIMARY KEY)");
    ok(&mut c, "INSERT INTO t VALUES (1), (2), (3)");
    // INSTANT copies no row; a COPY reports the rows it copied.
    assert_eq!(ok(&mut c, "ALTER TABLE t ADD c INT").0, 0);
    assert_eq!(ok(&mut c, "ALTER TABLE t MODIFY c BIGINT FIRST").0, 3);
    match c.query(b"SELECT c FROM t").as_slice() {
        [Reply::Rows { columns, rows, .. }] => {
            let types: Vec<u8> = columns.iter().map(|(_, t, _)| *t).collect();
            assert_eq!(types, [0x08], "{columns:?}");
            assert_eq!(rows, &[vec![None], vec![None], vec![None]]);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn foreign_keys_over_the_wire() {
    let (mut c, db) = connect(ClientOpts::default());
    ok(&mut c, "CREATE TABLE p (id INT PRIMARY KEY)");
    ok(
        &mut c,
        "CREATE TABLE ch (id INT PRIMARY KEY, pid INT, \
         CONSTRAINT f FOREIGN KEY (pid) REFERENCES p (id))",
    );
    // SHOW CREATE TABLE: two text columns (TEXT, as other SHOW results
    // send them), the name and the statement.
    match c.query(b"SHOW CREATE TABLE ch").as_slice() {
        [Reply::Rows { columns, rows, .. }] => {
            let shape: Vec<(&str, u8)> = columns.iter().map(|(n, t, _)| (n.as_str(), *t)).collect();
            assert_eq!(shape, [("Table", 0xFC), ("Create Table", 0xFC)]);
            assert_eq!(
                rows,
                &[vec![
                    s("ch"),
                    s(
                        "CREATE TABLE `ch` (\n  `id` int NOT NULL,\n  `pid` int DEFAULT NULL,\n  \
                       PRIMARY KEY (`id`),\n  KEY `f` (`pid`),\n  \
                       CONSTRAINT `f` FOREIGN KEY (`pid`) REFERENCES `p` (`id`)\n)"
                    )
                ]]
            );
        }
        r => panic!("{r:?}"),
    }
    let clause = "CONSTRAINT `f` FOREIGN KEY (`pid`) REFERENCES `p` (`id`)";
    let (code, state, msg) = err(&mut c, b"INSERT INTO ch VALUES (1, 9)");
    assert_eq!((code, state.as_str()), (1452, "23000"));
    assert_eq!(
        msg,
        format!(
            "Cannot add or update a child row: a foreign key constraint fails (`{}`.`ch`, {clause})",
            db.name().to_lowercase()
        )
    );
    ok(&mut c, "INSERT INTO p VALUES (9)");
    ok(&mut c, "INSERT INTO ch VALUES (1, 9)");
    let (code, state, msg) = err(&mut c, b"DELETE FROM p WHERE id = 9");
    assert_eq!((code, state.as_str()), (1451, "23000"));
    assert_eq!(
        msg,
        format!(
            "Cannot delete or update a parent row: a foreign key constraint fails (`{}`.`ch`, {clause})",
            db.name().to_lowercase()
        )
    );
    // The connection is still in step.
    assert_eq!(rows(&mut c, "SELECT pid FROM ch"), [vec![s("9")]]);
}
