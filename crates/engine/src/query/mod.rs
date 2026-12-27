//! Query planning and execution: name resolution, plans and operators.

pub(crate) mod access;
pub(crate) mod aggregate;
pub(crate) mod bind;
pub(crate) mod cost;
pub(crate) mod exec;
pub(crate) mod explain;
pub(crate) mod join_order;
pub(crate) mod keys;
pub(crate) mod plan;

use rustql_sql::Select;
use rustql_storage::ReadMode;

use crate::coltype::fill_from_rows;
use crate::database::QueryResult;
use crate::error::Result;
use crate::query::cost::Estimator;
use crate::query::exec::{NodeCounts, Row, build, build_counted};
use crate::query::plan::{Plan, Planned, plan_select};
use crate::rowlock::lock_mode;
use crate::session::Exec;
use crate::sysvars::rewrite_session_exprs;

impl Exec<'_> {
    /// Plans and runs a `SELECT`, collecting the top operator's rows. A
    /// consistent read: it reads through the transaction's read view.
    /// A locking read (`FOR UPDATE`, `FOR SHARE`) is a current read
    /// instead: it locks what it scans in every table it reads and reads
    /// the latest versions, without making a read view (see
    /// `exec::build`). System variables and session functions are replaced
    /// by their values first (`rewrite_session_exprs`).
    pub(crate) fn select(&mut self, sel: &Select) -> Result<QueryResult> {
        let sel = rewrite_session_exprs(sel, &self.session_ctx())?;
        let Planned {
            plan,
            headers,
            visible,
            mut types,
        } = plan_select(&Estimator::new(self.shared), &sel)?;
        let mut rows = Vec::new();
        self.run_read(&sel, &plan, None, |mut row| {
            row.truncate(visible);
            rows.push(row);
        })?;
        fill_from_rows(&mut types, &rows);
        self.st.stmt_types = types;
        Ok(QueryResult::Rows {
            columns: headers,
            rows,
        })
    }

    /// Runs `plan` (of `sel`) to the end under `sel`'s read rules, handing
    /// each row to `sink`: a consistent read through the transaction's read
    /// view, or for a locking read a current read that locks what it scans.
    /// With `counts`, measures each plan line into it (`build_counted`).
    pub(crate) fn run_read(
        &mut self,
        sel: &Select,
        plan: &Plan,
        counts: Option<&NodeCounts>,
        mut sink: impl FnMut(Row),
    ) -> Result<()> {
        let mode = match sel.lock {
            Some(_) => ReadMode::Latest,
            None => self.read_mode(),
        };
        let lock = match &sel.lock {
            Some(l) => Some(self.row_locking(lock_mode(l.mode), l.wait)?),
            None => None,
        };
        let opts = self.exec_options();
        let mut top = match counts {
            Some(counts) => build_counted(plan, self.shared, &mode, lock.as_ref(), counts, opts)?,
            None => build(plan, self.shared, &mode, lock.as_ref(), opts)?,
        };
        while let Some(row) = top.next()? {
            sink(row);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::database::{Database, QueryResult};
    use crate::test_util::tmp;
    use crate::value::Value;

    fn run(db: &mut Database, sql: &str) -> QueryResult {
        db.execute(sql).unwrap().pop().unwrap()
    }

    #[test]
    fn join_headers_and_rows() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("CREATE TABLE b (id INT PRIMARY KEY)").unwrap();
        db.execute("INSERT INTO a VALUES (2, 20), (1, 10)").unwrap();
        db.execute("INSERT INTO b VALUES (2)").unwrap();
        // Duplicate headers, as in MySQL.
        assert_eq!(
            run(&mut db, "SELECT * FROM a LEFT JOIN b ON b.id = a.id"),
            QueryResult::Rows {
                columns: vec!["id".into(), "v".into(), "id".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Int(10), Value::Null],
                    vec![Value::Int(2), Value::Int(20), Value::Int(2)],
                ],
            }
        );
    }

    #[test]
    fn column_headers_as_written() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT)")
            .unwrap();
        db.execute("INSERT INTO users VALUES (1, 'ann')").unwrap();
        let columns = |r: QueryResult| match r {
            QueryResult::Rows { columns, .. } => columns,
            other => panic!("{other:?}"),
        };
        // A plain column is headed by its name as written, without the qualifier;
        // other expressions keep their source text, aliases win.
        assert_eq!(
            columns(run(
                &mut db,
                "SELECT u.name, u.NaMe, NAME, `name`, u.id + 1, u.id AS k, 'lit' FROM users u"
            )),
            ["name", "NaMe", "NAME", "name", "u.id + 1", "k", "lit"]
        );
    }

    #[test]
    fn without_from() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        let empty = QueryResult::Rows {
            columns: vec!["x".into()],
            rows: vec![],
        };
        assert_eq!(run(&mut db, "SELECT 1 AS x WHERE 1 = 0"), empty);
        assert_eq!(
            run(&mut db, "SELECT 1 AS x WHERE 1 = 1"),
            QueryResult::Rows {
                columns: vec!["x".into()],
                rows: vec![vec![Value::Int(1)]],
            }
        );
        let err = |db: &mut Database, sql: &str| db.execute(sql).unwrap_err().to_string();
        assert_eq!(err(&mut db, "SELECT *"), "ERROR 1096: No tables used");
        assert_eq!(
            err(&mut db, "SELECT 1 WHERE y = 1"),
            "ERROR 1054: Unknown column 'y' in 'where clause'"
        );
    }

    #[test]
    fn grouped_queries_run() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, g INT)")
            .unwrap();
        let rows = |db: &mut Database, sql: &str| match run(db, sql) {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("{sql}: {other:?}"),
        };
        assert_eq!(
            rows(&mut db, "SELECT COUNT(*) FROM a"),
            vec![vec![Value::Int(0)]]
        );
        assert!(rows(&mut db, "SELECT g FROM a GROUP BY g").is_empty());
        db.execute("INSERT INTO a VALUES (1, 5), (2, NULL), (3, 5)")
            .unwrap();
        assert_eq!(
            rows(&mut db, "SELECT g, COUNT(*) FROM a GROUP BY g"),
            vec![
                vec![Value::Null, Value::Int(1)],
                vec![Value::Int(5), Value::Int(2)]
            ]
        );
        assert_eq!(
            rows(
                &mut db,
                "SELECT id FROM a GROUP BY id ORDER BY COUNT(*), id DESC"
            ),
            vec![
                vec![Value::Int(3)],
                vec![Value::Int(2)],
                vec![Value::Int(1)]
            ]
        );
    }
}
