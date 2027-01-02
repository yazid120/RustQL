//! Tests of ALTER TABLE and RENAME TABLE: the planner (`tests`) and the
//! executors, end to end (`exec_tests`).

mod tests {
    use rustql_sql::{AlterItem, DataType, Statement, parse};
    use rustql_storage::PageId;

    use crate::alter::*;
    use crate::catalog::{IndexDef, TableDef};
    use crate::ddl::column_from_def;
    use crate::error::{Error, Result};
    use crate::index::validate_index;
    use crate::stats::StatsChange;
    use crate::value::Value;

    /// The definition `CREATE TABLE` would store for `sql`, with tree ids
    /// 10 for the table and 100, 101, ... for its indexes.
    fn table(sql: &str) -> TableDef {
        let Statement::CreateTable(ct) = parse(sql).unwrap().remove(0) else {
            panic!("not a CREATE TABLE: {sql}");
        };
        let primary_key: Vec<usize> = match ct.primary_keys.first() {
            Some(names) => names
                .iter()
                .map(|n| {
                    ct.columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(n))
                        .unwrap()
                })
                .collect(),
            None => (0..ct.columns.len())
                .filter(|&i| ct.columns[i].primary_key)
                .collect(),
        };
        let mut def = TableDef {
            name: ct.name.name.to_ascii_lowercase(),
            columns: ct
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| column_from_def(c, primary_key.contains(&i)).unwrap())
                .collect(),
            primary_key,
            tree_meta: PageId(10),
            next_auto_inc: 1,
            next_row_id: 1,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            other_db: None,
        };
        for (k, clause) in ct.indexes.iter().enumerate() {
            let (name, columns) =
                validate_index(&def, clause.name.as_deref(), &clause.columns).unwrap();
            def.indexes.push(IndexDef {
                name,
                unique: clause.unique,
                columns,
                tree_meta: PageId(100 + k as u64),
            });
        }
        def
    }

    const CTX: AlterCtx<'static> = AlterCtx {
        db: "test",
        checks: true,
        children: &[],
    };

    fn items(sql: &str) -> Vec<AlterItem> {
        match parse(&format!("ALTER TABLE t {sql}")).unwrap().remove(0) {
            Statement::AlterTable { items, .. } => items,
            other => panic!("not an ALTER TABLE: {other:?}"),
        }
    }

    /// Plans `ALTER TABLE t <sql>` on `def`, a table holding rows.
    fn alter(def: &TableDef, sql: &str) -> Result<AlterPlan> {
        plan_alter(def, &items(sql), false, &CTX)
    }

    fn alter_empty(def: &TableDef, sql: &str) -> Result<AlterPlan> {
        plan_alter(def, &items(sql), true, &CTX)
    }

    fn algorithm(def: &TableDef, sql: &str) -> Algorithm {
        match alter(def, sql) {
            Ok(p) => p.algorithm,
            Err(e) => panic!("ALTER TABLE t {sql}: {e}"),
        }
    }

    fn err(r: Result<AlterPlan>) -> (u16, String) {
        match r {
            Ok(p) => panic!("expected an error, got {p:?}"),
            Err(Error::Sql { code, message }) => (code, message),
            Err(e) => panic!("unexpected error {e}"),
        }
    }

    fn names(def: &TableDef) -> Vec<&str> {
        def.columns.iter().map(|c| c.name.as_str()).collect()
    }

    fn base() -> TableDef {
        table(
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, v VARCHAR(10), \
             n INT NOT NULL, d INT DEFAULT 1, KEY kb (b), UNIQUE KEY ua (a))",
        )
    }

    fn with_fk() -> TableDef {
        let mut t = table("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, KEY ka (a))");
        t.foreign_keys.push(crate::catalog::ForeignKeyDef {
            name: "t_ibfk_1".to_string(),
            columns: vec![1],
            parent: "p".to_string(),
            parent_columns: vec!["id".to_string()],
            on_delete: rustql_sql::RefAction::Cascade,
            on_update: rustql_sql::RefAction::NoAction,
        });
        t
    }

    #[test]
    fn foreign_keys_survive_every_algorithm() {
        let t = with_fk();
        // INSTANT, INPLACE and COPY; a column added first moves the key's
        // column position.
        for sql in [
            "ADD COLUMN z INT",
            "ADD INDEX kb (b)",
            "ADD COLUMN z INT FIRST",
            "DROP COLUMN b",
            "MODIFY b VARCHAR(5) AFTER id",
            "RENAME COLUMN a TO aa",
        ] {
            let plan = alter(&t, sql).unwrap();
            assert_eq!(plan.def.foreign_keys.len(), 1, "{sql}");
            let fk = &plan.def.foreign_keys[0];
            let col = &plan.def.columns[fk.columns[0]].name;
            assert!(col == "a" || col == "aa", "{sql}: {col}");
        }
    }

    #[test]
    fn foreign_key_column_rules() {
        let t = with_fk();
        assert_eq!(err(alter(&t, "DROP COLUMN a")).0, 1828);
        assert_eq!(err(alter(&t, "DROP INDEX ka")).0, 1553);
        assert_eq!(err(alter(&t, "DROP FOREIGN KEY nope")).0, 1091);
        assert_eq!(
            alter(&t, "DROP FOREIGN KEY t_ibfk_1, DROP COLUMN a")
                .unwrap()
                .def
                .foreign_keys
                .len(),
            0
        );
        assert_eq!(
            algorithm(&t, "DROP FOREIGN KEY t_ibfk_1"),
            Algorithm::Inplace
        );
    }

    #[test]
    fn algorithm_table() {
        use Algorithm::*;
        let t = base();
        let cases: &[(&str, Algorithm)] = &[
            // ADD COLUMN as the last column, and otherwise.
            ("ADD COLUMN c INT", Instant),
            ("ADD COLUMN c INT NOT NULL", Instant),
            ("ADD COLUMN c INT AFTER d", Instant),
            ("ADD COLUMN c INT FIRST", Copy),
            ("ADD COLUMN c INT AFTER a", Copy),
            ("ADD COLUMN (c INT, e INT)", Instant),
            // DROP COLUMN.
            ("DROP COLUMN b", Copy),
            // RENAME COLUMN, and CHANGE that only renames.
            ("RENAME COLUMN b TO bb", Instant),
            ("CHANGE b bb INT", Instant),
            // Defaults.
            ("ALTER COLUMN b SET DEFAULT 7", Instant),
            ("ALTER COLUMN d DROP DEFAULT", Instant),
            ("MODIFY b INT DEFAULT 4", Instant),
            ("CHANGE b b INT DEFAULT 4", Instant),
            // Widening VARCHAR, and VARCHAR to TEXT.
            ("MODIFY v VARCHAR(20)", Inplace),
            ("MODIFY v TEXT", Inplace),
            ("CHANGE v w VARCHAR(20)", Inplace),
            // NOT NULL to NULL.
            ("MODIFY n INT NULL", Inplace),
            // Any other MODIFY/CHANGE.
            ("MODIFY v VARCHAR(5)", Copy),
            ("MODIFY b BIGINT", Copy),
            ("MODIFY b INT NOT NULL", Copy),
            ("MODIFY b INT FIRST", Copy),
            ("MODIFY b INT AFTER v", Copy),
            ("MODIFY d INT AFTER a", Copy),
            ("MODIFY b INT AFTER a", Instant),
            ("MODIFY id INT AUTO_INCREMENT", Copy),
            // Same as the current column.
            ("MODIFY b INT", Instant),
            ("MODIFY n INT NOT NULL", Instant),
            ("MODIFY d INT DEFAULT 1", Instant),
            // Indexes.
            ("ADD INDEX (v)", Inplace),
            ("ADD UNIQUE (v)", Inplace),
            ("DROP INDEX kb", Inplace),
            ("RENAME INDEX kb TO kb2", Instant),
            // Primary key.
            ("DROP PRIMARY KEY", Copy),
            ("MODIFY id BIGINT", Copy),
            ("RENAME TO u", Instant),
            ("AUTO_INCREMENT = 5", Inplace),
            ("ADD COLUMN c INT, ADD INDEX (c)", Inplace),
        ];
        for &(sql, want) in cases {
            assert_eq!(algorithm(&t, sql), want, "ALTER TABLE t {sql}");
        }
        let heap = table("CREATE TABLE t (a INT, b INT)");
        assert_eq!(algorithm(&heap, "ADD PRIMARY KEY (a)"), Copy);
        assert_eq!(
            algorithm(&heap, "ADD COLUMN c INT AUTO_INCREMENT PRIMARY KEY"),
            Copy
        );
        let keyed = table("CREATE TABLE t (k VARCHAR(10) PRIMARY KEY, a INT)");
        assert_eq!(algorithm(&keyed, "MODIFY k VARCHAR(20)"), Copy);
    }

    #[test]
    fn requested_algorithm_checks() {
        let t = base();
        assert_eq!(
            err(alter(&t, "ALGORITHM=INSTANT, DROP COLUMN b")),
            (
                1846,
                "ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=COPY."
                    .to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "ALGORITHM=INSTANT, ADD INDEX (v)")).1,
            "ALGORITHM=INSTANT is not supported for this operation. Try ALGORITHM=INPLACE."
        );
        assert_eq!(
            err(alter(&t, "MODIFY b BIGINT, ALGORITHM=INPLACE")).1,
            "ALGORITHM=INPLACE is not supported for this operation. Try ALGORITHM=COPY."
        );
        assert_eq!(algorithm(&t, "ALGORITHM=COPY"), Algorithm::Copy);
        assert_eq!(
            algorithm(&t, "ALGORITHM=INPLACE, RENAME COLUMN a TO b2"),
            Algorithm::Inplace
        );
        assert_eq!(
            algorithm(&t, "ALGORITHM=DEFAULT, RENAME COLUMN a TO b2"),
            Algorithm::Instant
        );
        assert_eq!(
            algorithm(&t, "ALGORITHM=INSTANT, ADD COLUMN c INT"),
            Algorithm::Instant
        );
    }

    #[test]
    fn lock_checks() {
        let t = base();
        let text = |l: &str| {
            format!(
                "LOCK={l} is not supported. Reason: RustQL runs ALTER TABLE with an exclusive \
                 lock. Try LOCK=EXCLUSIVE."
            )
        };
        assert_eq!(err(alter(&t, "LOCK=NONE")), (1846, text("NONE")));
        assert_eq!(
            err(alter(&t, "ADD c INT, LOCK=SHARED")),
            (1846, text("SHARED"))
        );
        assert_eq!(algorithm(&t, "LOCK=EXCLUSIVE"), Algorithm::Instant);
        assert_eq!(algorithm(&t, "LOCK=DEFAULT"), Algorithm::Instant);
    }

    #[test]
    fn items_see_earlier_items() {
        let t = table("CREATE TABLE t (a INT, x INT)");
        let p = alter(&t, "ADD COLUMN c INT, ADD INDEX (c)").unwrap();
        assert_eq!(p.def.indexes.len(), 1);
        assert_eq!(p.def.indexes[0].name, "c");
        assert_eq!(p.def.indexes[0].columns, vec![2]);
        assert_eq!(p.def.indexes[0].tree_meta, PageId(0));
        assert_eq!(p.build_indexes, vec![0]);

        let p = alter(&t, "RENAME COLUMN a TO b, MODIFY b BIGINT").unwrap();
        assert_eq!(names(&p.def), ["b", "x"]);
        assert_eq!(p.def.columns[0].ty, DataType::BigInt);

        assert_eq!(
            err(alter(&t, "MODIFY b BIGINT, RENAME COLUMN a TO b")),
            (1054, "Unknown column 'b' in 't'".to_string())
        );
        // A column may be dropped and added again.
        let p = alter(&t, "DROP COLUMN x, ADD COLUMN x VARCHAR(3)").unwrap();
        assert_eq!(names(&p.def), ["a", "x"]);
        assert_eq!(p.sources, [ColumnSource::Old(0), ColumnSource::Added]);
    }

    #[test]
    fn positions() {
        let t = table("CREATE TABLE t (a INT, b INT, KEY kb (b))");
        let p = alter(&t, "ADD x INT FIRST").unwrap();
        assert_eq!(names(&p.def), ["x", "a", "b"]);
        assert_eq!(
            p.sources,
            [
                ColumnSource::Added,
                ColumnSource::Old(0),
                ColumnSource::Old(1)
            ]
        );
        // Index positions follow the columns.
        assert_eq!(p.def.indexes[0].columns, vec![2]);

        let p = alter(&t, "ADD x INT AFTER a").unwrap();
        assert_eq!(names(&p.def), ["a", "x", "b"]);
        assert_eq!(
            p.sources,
            [
                ColumnSource::Old(0),
                ColumnSource::Added,
                ColumnSource::Old(1)
            ]
        );

        let p = alter(&t, "MODIFY b INT FIRST").unwrap();
        assert_eq!(names(&p.def), ["b", "a"]);
        assert_eq!(p.sources, [ColumnSource::Old(1), ColumnSource::Old(0)]);
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        assert_eq!(
            err(alter(&t, "ADD x INT AFTER nope")),
            (1054, "Unknown column 'nope' in 't'".to_string())
        );
    }

    #[test]
    fn instant_defaults() {
        let t = table("CREATE TABLE t (a INT)");
        let instant = |sql: &str, empty: bool| {
            let p = if empty {
                alter_empty(&t, sql)
            } else {
                alter(&t, sql)
            }
            .unwrap();
            assert_eq!(p.algorithm, Algorithm::Instant, "{sql}");
            p.def.columns[1].instant.clone()
        };
        for empty in [false, true] {
            assert_eq!(instant("ADD c INT", empty), Some(Value::Null));
            assert_eq!(instant("ADD c INT DEFAULT 3", empty), Some(Value::Int(3)));
            assert_eq!(
                instant("ADD c INT NOT NULL DEFAULT 3", empty),
                Some(Value::Int(3))
            );
            assert_eq!(instant("ADD c INT NOT NULL", empty), Some(Value::Int(0)));
            assert_eq!(
                instant("ADD c DOUBLE NOT NULL", empty),
                Some(Value::Double(0.0))
            );
            assert_eq!(
                instant("ADD c VARCHAR(5) NOT NULL", empty),
                Some(Value::Text(String::new()))
            );
            assert_eq!(instant("ADD c DATE", empty), Some(Value::Null));
        }
        assert_eq!(instant("ADD c DATE NOT NULL", true), Some(Value::Null));
        assert_eq!(instant("ADD c DATETIME NOT NULL", true), Some(Value::Null));
        assert_eq!(
            err(alter(&t, "ADD c DATE NOT NULL")),
            (
                1292,
                "Incorrect date value: '0000-00-00' for column 'c' at row 1".to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "ADD c DATETIME NOT NULL")),
            (
                1292,
                "Incorrect datetime value: '0000-00-00 00:00:00' for column 'c' at row 1"
                    .to_string()
            )
        );
        // The original column stays regular; two adds stack up.
        let p = alter(&t, "ADD c INT, ADD e INT DEFAULT 2").unwrap();
        assert_eq!(p.def.columns[0].instant, None);
        assert_eq!(p.def.columns[2].instant, Some(Value::Int(2)));
        // An INPLACE plan keeps them, a COPY plan clears every one.
        let p = alter(&t, "ADD c INT, ADD INDEX (c)").unwrap();
        assert_eq!(p.def.columns[1].instant, Some(Value::Null));
        let mut short = p.def.clone();
        short.indexes.clear();
        let p = alter(&short, "ADD e INT").unwrap();
        assert_eq!(p.def.columns[1].instant, Some(Value::Null));
        assert_eq!(p.def.columns[2].instant, Some(Value::Null));
        let p = alter(&short, "ADD e INT FIRST").unwrap();
        assert_eq!(p.algorithm, Algorithm::Copy);
        assert!(p.def.columns.iter().all(|c| c.instant.is_none()));
        let p = alter(&short, "ALGORITHM=COPY").unwrap();
        assert!(p.def.columns.iter().all(|c| c.instant.is_none()));
        // Moving an instant column (old or just added) ahead of a regular one.
        for sql in ["MODIFY c INT FIRST", "ADD e INT, MODIFY e INT AFTER a"] {
            let p = alter(&short, sql).unwrap();
            assert_eq!(p.algorithm, Algorithm::Copy, "{sql}");
            assert!(p.def.columns.iter().all(|c| c.instant.is_none()), "{sql}");
        }
        // A widening MODIFY of an instant column keeps what short rows read.
        let p = alter(&short, "MODIFY c BIGINT NULL, ALGORITHM=COPY").unwrap();
        assert_eq!(p.def.columns[1].ty, DataType::BigInt);
        let wide = table("CREATE TABLE t (a INT)");
        let wide = alter(&wide, "ADD s VARCHAR(3) DEFAULT 'x'").unwrap().def;
        let p = alter(&wide, "MODIFY s VARCHAR(9) DEFAULT 'y'").unwrap();
        assert_eq!(p.algorithm, Algorithm::Inplace);
        assert_eq!(p.def.columns[1].instant, Some(Value::Text("x".into())));
        assert_eq!(p.def.columns[1].default, Some(Value::Text("y".into())));
    }

    #[test]
    fn drop_column_fixes_indexes() {
        let t = table("CREATE TABLE t (a INT, b INT, c INT, KEY kab (a, b), KEY kb (b))");
        let p = alter(&t, "DROP COLUMN b").unwrap();
        assert_eq!(names(&p.def), ["a", "c"]);
        assert_eq!(p.def.indexes.len(), 1);
        assert_eq!(p.def.indexes[0].name, "kab");
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        let t = table("CREATE TABLE t (a INT, b INT, c INT, KEY kc (c), PRIMARY KEY (a, b))");
        let p = alter(&t, "DROP COLUMN a").unwrap();
        assert_eq!(p.def.primary_key, vec![0]);
        assert_eq!(p.def.indexes[0].columns, vec![1]);
        let p = alter(&t, "DROP COLUMN a, DROP COLUMN b").unwrap();
        assert!(p.def.primary_key.is_empty());
        assert_eq!(names(&p.def), ["c"]);
        assert_eq!(p.def.indexes[0].columns, vec![0]);

        assert_eq!(
            err(alter(&t, "DROP COLUMN a, DROP COLUMN b, DROP COLUMN c")),
            (
                1090,
                "You can't delete all columns with ALTER TABLE; use DROP TABLE instead".to_string()
            )
        );
        assert_eq!(err(alter(&t, "DROP COLUMN nope")).0, 1054);
    }

    #[test]
    fn checks() {
        let t = base();
        assert_eq!(
            err(alter(&t, "ADD COLUMN b INT")),
            (1060, "Duplicate column name 'b'".to_string())
        );
        assert_eq!(err(alter(&t, "RENAME COLUMN a TO B")).0, 1060);
        assert_eq!(err(alter(&t, "CHANGE a b INT")).0, 1060);
        assert_eq!(
            err(alter(&t, "ADD INDEX kb (v)")),
            (1061, "Duplicate key name 'kb'".to_string())
        );
        assert_eq!(err(alter(&t, "RENAME INDEX kb TO ua")).0, 1061);
        assert_eq!(
            err(alter(&t, "ADD PRIMARY KEY (a)")),
            (1068, "Multiple primary key defined".to_string())
        );
        assert_eq!(err(alter(&t, "ADD c INT PRIMARY KEY")).0, 1068);
        assert_eq!(err(alter(&t, "ADD INDEX (nope)")).0, 1072);
        assert_eq!(err(alter(&t, "MODIFY v TEXT, ADD INDEX (v)")).0, 1170);
        assert_eq!(err(alter(&t, "ADD INDEX (v), MODIFY v TEXT")).0, 1170);

        let auto = table("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, a INT)");
        assert_eq!(err(alter(&auto, "DROP PRIMARY KEY")).0, 1075);
        assert_eq!(err(alter(&auto, "MODIFY a INT AUTO_INCREMENT")).0, 1075);
        assert_eq!(
            err(alter(&auto, "MODIFY id VARCHAR(5) AUTO_INCREMENT")).0,
            1075
        );

        assert_eq!(
            err(alter(&t, "DROP INDEX nope")),
            (
                1091,
                "Can't DROP 'nope'; check that column/key exists".to_string()
            )
        );
        let heap = table("CREATE TABLE t (a INT)");
        assert_eq!(
            err(alter(&heap, "DROP PRIMARY KEY")),
            (
                1091,
                "Can't DROP 'PRIMARY'; check that column/key exists".to_string()
            )
        );
        assert_eq!(
            err(alter(&t, "RENAME INDEX nope TO x")),
            (1176, "Key 'nope' doesn't exist in table 't'".to_string())
        );
        assert_eq!(
            err(alter(&t, "ALTER COLUMN n SET DEFAULT NULL")),
            (1067, "Invalid default value for 'n'".to_string())
        );
        assert_eq!(err(alter(&t, "ALTER COLUMN b SET DEFAULT 'x'")).0, 1067);
        assert_eq!(err(alter(&t, "ADD c INT NOT NULL DEFAULT NULL")).0, 1067);
        assert_eq!(err(alter(&t, "ALTER COLUMN nope DROP DEFAULT")).0, 1054);
        assert_eq!(err(alter(&t, "MODIFY nope INT")).0, 1054);
        assert_eq!(err(alter(&t, "CHANGE nope x INT")).0, 1054);
        assert_eq!(err(alter(&t, "RENAME COLUMN nope TO x")).0, 1054);
    }

    #[test]
    fn plan_fields() {
        let t = base();
        let p = alter(&t, "DROP INDEX kb, ADD INDEX kv (v)").unwrap();
        assert_eq!(p.algorithm, Algorithm::Inplace);
        assert_eq!(p.drop_trees, vec![PageId(100)]);
        assert_eq!(p.build_indexes, vec![1]);
        assert_eq!(p.def.indexes[0].tree_meta, PageId(101));

        let p = alter(&t, "RENAME TO U").unwrap();
        assert_eq!(p.new_name.as_deref(), Some("u"));
        assert_eq!(p.def.name, "u");
        assert_eq!(alter(&t, "RENAME TO t").unwrap().new_name, None);
        assert_eq!(
            alter(&t, "AUTO_INCREMENT = 5").unwrap().auto_increment,
            Some(5)
        );

        let p = alter(&t, "DROP PRIMARY KEY, ADD PRIMARY KEY (b)").unwrap();
        assert_eq!(p.def.primary_key, vec![2]);
        assert!(!p.def.columns[2].nullable);
        assert_eq!(p.algorithm, Algorithm::Copy);
        // COPY rebuilds every index.
        assert!(p.def.indexes.iter().all(|i| i.tree_meta == PageId(0)));
        assert!(p.build_indexes.is_empty() && p.drop_trees.is_empty());
    }

    #[test]
    fn stats_changes() {
        let t = base();
        let s = |x: &str| x.to_string();
        let p = alter(&t, "RENAME COLUMN b TO bb, RENAME INDEX kb TO kbb").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::RenameColumn {
                    table: s("t"),
                    from: s("b"),
                    to: s("bb")
                },
                StatsChange::RenameIndex {
                    table: s("t"),
                    from: s("kb"),
                    to: s("kbb")
                },
            ]
        );
        let p = alter(&t, "DROP COLUMN b").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::DropHistogram {
                    table: s("t"),
                    column: s("b")
                },
                StatsChange::Refresh { table: s("t") },
            ]
        );
        let p = alter(&t, "ALGORITHM=COPY").unwrap();
        assert_eq!(p.stats, vec![StatsChange::Refresh { table: s("t") }]);
        let p = alter(&t, "RENAME TO u, CHANGE b c BIGINT").unwrap();
        assert_eq!(
            p.stats,
            vec![
                StatsChange::RenameTable {
                    from: s("t"),
                    to: s("u")
                },
                StatsChange::RenameColumn {
                    table: s("u"),
                    from: s("b"),
                    to: s("c")
                },
                StatsChange::DropHistogram {
                    table: s("u"),
                    column: s("c")
                },
                StatsChange::Refresh { table: s("u") },
            ]
        );
        let p = alter(&t, "ADD INDEX (v)").unwrap();
        assert_eq!(p.stats, vec![StatsChange::Refresh { table: s("t") }]);
        let p = alter(&t, "MODIFY v VARCHAR(20)").unwrap();
        assert_eq!(
            p.stats,
            vec![StatsChange::DropHistogram {
                table: s("t"),
                column: s("v")
            }]
        );
        assert!(alter(&t, "ADD c INT").unwrap().stats.is_empty());
    }
}

mod exec_tests {
    use rustql_storage::ReadMode;

    use crate::Value;
    use crate::database::{Database, QueryResult};
    use crate::index::check_indexes;
    use crate::test_util::{err, query, run, tmp};

    fn ints(v: &[i64]) -> Vec<Vec<Value>> {
        v.iter().map(|&i| vec![Value::Int(i)]).collect()
    }

    /// The text of the first EXPLAIN line.
    fn explain(s: &mut crate::Session<'_>, sql: &str) -> String {
        match query(s, &format!("EXPLAIN {sql}")).remove(0).remove(0) {
            Value::Text(t) => t,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn alter_commits_open_transaction() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut s, "BEGIN");
        run(&mut s, "INSERT INTO t VALUES (1)");
        run(&mut s, "ALTER TABLE t ADD c INT");
        run(&mut s, "ROLLBACK");
        assert_eq!(query(&mut s, "SELECT COUNT(*) FROM t"), ints(&[1]));
        assert_eq!(
            query(&mut s, "SELECT id, c FROM t"),
            vec![vec![Value::Int(1), Value::Null]]
        );
    }

    #[test]
    fn rename_seen_by_other_session() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut a = db.session();
        let mut b = db.session();
        run(&mut a, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut a, "INSERT INTO t VALUES (1), (2)");
        assert_eq!(query(&mut b, "SELECT * FROM t"), ints(&[1, 2]));
        run(&mut a, "RENAME TABLE t TO u");
        assert_eq!(
            err(&mut b, "SELECT * FROM t"),
            format!("ERROR 1146: Table '{}.t' doesn't exist", db.name())
        );
        assert_eq!(query(&mut b, "SELECT * FROM u"), ints(&[1, 2]));
        // The same through ALTER TABLE ... RENAME TO.
        run(&mut a, "ALTER TABLE u RENAME TO v");
        assert!(err(&mut b, "SELECT * FROM u").starts_with("ERROR 1146"));
        assert_eq!(query(&mut b, "SELECT * FROM v"), ints(&[1, 2]));
    }

    #[test]
    fn stats_follow_rename() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT)");
        run(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
        run(&mut s, "ANALYZE TABLE t");
        let before = explain(&mut s, "SELECT * FROM t");
        assert!(before.contains("rows=3"), "{before}");
        run(&mut s, "RENAME TABLE t TO u");
        assert!(db.shared.table_stats("t").is_none());
        assert_eq!(db.shared.table_stats("u").map(|st| st.rows), Some(3));
        assert_eq!(
            explain(&mut s, "SELECT * FROM u"),
            before.replace(" t", " u")
        );
        run(&mut s, "ALTER TABLE u RENAME TO w");
        assert!(db.shared.table_stats("u").is_none());
        assert_eq!(db.shared.table_stats("w").map(|st| st.rows), Some(3));
    }

    #[test]
    fn failed_rename_keeps_stats() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY)");
        run(&mut s, "INSERT INTO t VALUES (1), (2)");
        run(&mut s, "ANALYZE TABLE t");
        let stats = db.shared.table_stats("t").expect("analyzed");
        assert!(err(&mut s, "RENAME TABLE t TO u, x TO y").starts_with("ERROR 1146"));
        assert_eq!(db.shared.table_stats("t"), Some(stats));
        assert!(db.shared.table_stats("u").is_none());
        assert_eq!(query(&mut s, "SELECT COUNT(*) FROM t"), ints(&[2]));
        assert!(err(&mut s, "SELECT * FROM u").starts_with("ERROR 1146"));
    }

    #[test]
    fn stats_follow_column_and_index_changes() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, b INT, v VARCHAR(5), KEY kb (b))",
        );
        run(
            &mut s,
            "INSERT INTO t VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 3, 'a')",
        );
        run(&mut s, "ANALYZE TABLE t UPDATE HISTOGRAM ON b, v");
        run(
            &mut s,
            "ALTER TABLE t RENAME COLUMN b TO bb, RENAME INDEX kb TO kb2, MODIFY v VARCHAR(9)",
        );
        let st = db.shared.table_stats("t").expect("statistics");
        let hist: Vec<&str> = st.histograms.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(hist, ["bb"]);
        let idx: Vec<&str> = st.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(idx, ["PRIMARY", "kb2"]);
        // Adding an index refreshes them: the new index gets its own.
        run(&mut s, "ALTER TABLE t ADD INDEX kv (v)");
        let st = db.shared.table_stats("t").expect("statistics");
        let idx: Vec<&str> = st.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(idx, ["PRIMARY", "kb2", "kv"]);
        assert_eq!(st.histograms.len(), 1);
        // A failing ALTER changes none.
        assert!(
            err(
                &mut s,
                "ALTER TABLE t RENAME INDEX kv TO kw, RENAME COLUMN bb TO b3, ADD UNIQUE (v)"
            )
            .starts_with("ERROR 1062")
        );
        let after = db.shared.table_stats("t").expect("statistics");
        assert_eq!(after, st);
    }

    #[test]
    fn auto_increment_moves_the_counter() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
        );
        run(&mut s, "INSERT INTO t (v) VALUES (1), (2), (3)");
        run(&mut s, "DELETE FROM t WHERE id = 3");
        // Lowered to the largest value + 1, as in MySQL.
        run(&mut s, "ALTER TABLE t AUTO_INCREMENT = 1");
        run(&mut s, "INSERT INTO t (v) VALUES (4)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 4"), ints(&[3]));
        run(&mut s, "ALTER TABLE t AUTO_INCREMENT = 50");
        drop(s);
        // Stored: a reopen keeps it.
        db.close().unwrap();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "INSERT INTO t (v) VALUES (5)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 5"), ints(&[50]));
    }

    /// The column count of every stored row of `table` (the latest
    /// versions), read from the raw row bytes.
    fn stored_widths(db: &Database, table: &str) -> Vec<usize> {
        use std::ops::Bound;
        let def = db.shared.lookup(table).unwrap();
        let tree = db.shared.tree(&def).unwrap();
        tree.rows(Bound::Unbounded, Bound::Unbounded, ReadMode::Latest)
            .unwrap()
            .map(|e| {
                let (_, bytes) = e.unwrap();
                usize::from(u16::from_le_bytes([bytes[0], bytes[1]]))
            })
            .collect()
    }

    /// Pages in use: the file's pages less those on the free list.
    fn pages_in_use(db: &Database) -> u64 {
        db.shared.pool.page_count() - db.shared.pool.free_pages().unwrap().len() as u64
    }

    fn affected(s: &mut crate::Session<'_>, sql: &str) -> u64 {
        match s.execute(sql).unwrap().pop() {
            Some(QueryResult::Affected { rows }) => rows,
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn copy_clears_short_rows() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT)");
        run(&mut s, "INSERT INTO t VALUES (1, 10)");
        run(&mut s, "ALTER TABLE t ADD COLUMN b INT DEFAULT 7");
        run(&mut s, "INSERT INTO t VALUES (2, 20, 21)");
        run(&mut s, "ALTER TABLE t ADD COLUMN c VARCHAR(5) NOT NULL");
        run(&mut s, "INSERT INTO t VALUES (3, 30, 31, 'x')");
        assert_eq!(stored_widths(&db, "t"), [2, 3, 4]);
        assert_eq!(affected(&mut s, "ALTER TABLE t ALGORITHM=COPY"), 3);
        assert_eq!(stored_widths(&db, "t"), [4, 4, 4]);
        let def = db.shared.lookup("t").unwrap();
        assert!(def.columns.iter().all(|c| c.instant.is_none()));
        assert_eq!(
            query(&mut s, "SELECT * FROM t ORDER BY id"),
            [
                vec![
                    Value::Int(1),
                    Value::Int(10),
                    Value::Int(7),
                    Value::Text(String::new())
                ],
                vec![
                    Value::Int(2),
                    Value::Int(20),
                    Value::Int(21),
                    Value::Text(String::new())
                ],
                vec![
                    Value::Int(3),
                    Value::Int(30),
                    Value::Int(31),
                    Value::Text("x".into())
                ],
            ]
        );
    }

    #[test]
    fn failed_copy_leaves_old_trees() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, u VARCHAR(10), KEY ku (u))",
        );
        let values: Vec<String> = (1..=200)
            .map(|i| format!("({i}, '{}')", if i == 200 { 1 } else { i }))
            .collect();
        run(
            &mut s,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        );
        let before = query(&mut s, "SELECT * FROM t ORDER BY id");
        let def = db.shared.lookup("t").unwrap();
        let in_use = pages_in_use(&db);

        assert_eq!(
            err(&mut s, "ALTER TABLE t MODIFY u INT UNIQUE"),
            "ERROR 1062: Duplicate entry '1' for key 'u'"
        );
        assert_eq!(query(&mut s, "SELECT * FROM t ORDER BY id"), before);
        let after = db.shared.lookup("t").unwrap();
        assert_eq!(after.tree_meta, def.tree_meta);
        assert_eq!(after.indexes, def.indexes);
        check_indexes(&db, "t").unwrap();
        // The new trees' pages went back to the free list.
        assert_eq!(pages_in_use(&db), in_use);

        // Without the duplicate, the same ALTER succeeds.
        run(&mut s, "UPDATE t SET u = '200' WHERE id = 200");
        assert_eq!(affected(&mut s, "ALTER TABLE t MODIFY u INT UNIQUE"), 200);
        check_indexes(&db, "t").unwrap();
        assert_eq!(
            query(&mut s, "SELECT id FROM t WHERE u = 200"),
            ints(&[200])
        );
    }

    #[test]
    fn modify_reencodes_index_keys() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, c INT, KEY kc (c))",
        );
        run(&mut s, "INSERT INTO t VALUES (1, 9), (2, 10)");
        run(&mut s, "ALTER TABLE t MODIFY c VARCHAR(5)");
        // Text order now: '10' before '9'.
        assert_eq!(
            query(&mut s, "SELECT c FROM t ORDER BY c"),
            [
                vec![Value::Text("10".into())],
                vec![Value::Text("9".into())]
            ]
        );
        let plan = explain(&mut s, "SELECT id FROM t WHERE c = '9'");
        assert!(plan.contains("using kc"), "{plan}");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE c = '9'"), ints(&[1]));
        check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn drop_column_narrowing_unique_fails() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, UNIQUE KEY uab (a, b))",
        );
        run(&mut s, "INSERT INTO t VALUES (1, 1, 1), (2, 1, 2)");
        let describe = query(&mut s, "DESCRIBE t");
        let index = query(&mut s, "SHOW INDEX FROM t");
        assert_eq!(
            err(&mut s, "ALTER TABLE t DROP COLUMN b"),
            "ERROR 1062: Duplicate entry '1' for key 'uab'"
        );
        assert_eq!(query(&mut s, "DESCRIBE t"), describe);
        assert_eq!(query(&mut s, "SHOW INDEX FROM t"), index);
        check_indexes(&db, "t").unwrap();
    }

    #[test]
    fn copy_counts_rows() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "CREATE TABLE t (id INT PRIMARY KEY, a INT)");
        run(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)");
        assert_eq!(affected(&mut s, "ALTER TABLE t ADD COLUMN b INT FIRST"), 3);
        assert_eq!(affected(&mut s, "ALTER TABLE t ADD COLUMN c INT"), 0);
        assert_eq!(affected(&mut s, "ALTER TABLE t ALGORITHM=COPY"), 3);
    }

    #[test]
    fn copy_keeps_the_counter() {
        let (_g, p) = tmp();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(
            &mut s,
            "CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
        );
        run(&mut s, "INSERT INTO t (v) VALUES (1), (2), (3)");
        run(&mut s, "DELETE FROM t WHERE id = 3");
        // The live counter (4) survives the move to the new tree...
        run(&mut s, "ALTER TABLE t ADD COLUMN w INT FIRST");
        run(&mut s, "INSERT INTO t (v) VALUES (4)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 4"), ints(&[4]));
        // ... and a reopen; AUTO_INCREMENT = n composes with a COPY.
        run(&mut s, "ALTER TABLE t DROP COLUMN w, AUTO_INCREMENT = 40");
        drop(s);
        db.close().unwrap();
        let db = Database::open(&p).unwrap();
        let mut s = db.session();
        run(&mut s, "INSERT INTO t (v) VALUES (5)");
        assert_eq!(query(&mut s, "SELECT id FROM t WHERE v = 5"), ints(&[40]));
        // Hidden row ids continue after a DROP PRIMARY KEY.
        run(
            &mut s,
            "ALTER TABLE t DROP PRIMARY KEY, MODIFY id INT NOT NULL",
        );
        run(&mut s, "INSERT INTO t VALUES (6, 6)");
        assert_eq!(query(&mut s, "SELECT id FROM t"), ints(&[1, 2, 4, 40, 6]));
        check_indexes(&db, "t").unwrap();
    }
}
