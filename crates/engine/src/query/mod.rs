//! Query planning and execution: name resolution, plans and operators.

pub(crate) mod bind;
pub(crate) mod exec;
pub(crate) mod keys;
pub(crate) mod plan;

use rustql_sql::Select;

use crate::database::{Database, QueryResult};
use crate::error::Result;
use crate::query::exec::build;
use crate::query::plan::{Planned, plan_select};

impl Database {
    /// Plans and runs a `SELECT`, collecting the top operator's rows.
    pub(crate) fn select(&self, sel: &Select) -> Result<QueryResult> {
        let Planned {
            plan,
            headers,
            visible,
        } = plan_select(self, sel)?;
        let mut top = build(&plan, self)?;
        let mut rows = Vec::new();
        while let Some(mut row) = top.next()? {
            row.truncate(visible);
            rows.push(row);
        }
        Ok(QueryResult::Rows {
            columns: headers,
            rows,
        })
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
    fn unplanned_clauses_still_rejected() {
        let (_g, p) = tmp();
        let mut db = Database::open(&p).unwrap();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
        for sql in [
            "SELECT id FROM a ORDER BY id",
            "SELECT id FROM a LIMIT 1",
            "SELECT DISTINCT id FROM a",
            "SELECT id FROM a GROUP BY id",
            "SELECT COUNT(*) FROM a",
        ] {
            let e = db.execute(sql).unwrap_err().to_string();
            assert!(e.starts_with("ERROR 1235: "), "{sql}: {e}");
        }
    }
}
