//! `rustql`: an interactive SQL shell for the RustQL engine.

mod format;
mod splitter;

use rustql_engine::Database;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use splitter::StatementSplitter;

const USAGE: &str = "usage: rustql [DB_FILE] [-e SQL]";

struct Args {
    db_file: String,
    sql: Option<String>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut db_file = None;
    let mut sql = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        if arg == "-e" {
            sql = Some(args.next().ok_or("option -e needs an argument")?);
        } else if arg.starts_with('-') && arg.len() > 1 {
            return Err(format!("unknown option {arg}"));
        } else if db_file.is_none() {
            db_file = Some(arg);
        } else {
            return Err(format!("unexpected argument {arg}"));
        }
    }
    Ok(Args {
        db_file: db_file.unwrap_or_else(|| "rustql.db".to_string()),
        sql,
    })
}

/// Runs one statement and prints its output. Returns false on error.
fn run_statement(db: &mut Database, sql: &str, interactive: bool) -> bool {
    let start = Instant::now();
    match db.execute(sql) {
        Ok(results) => {
            let secs = start.elapsed().as_secs_f64();
            for result in &results {
                println!("{}\n", format::render_result(result, secs));
            }
            true
        }
        Err(e) => {
            if interactive {
                println!("{e}\n");
            } else {
                eprintln!("{e}");
            }
            false
        }
    }
}

fn is_exit_command(line: &str) -> bool {
    let t = line.trim();
    let t = t.strip_suffix(';').unwrap_or(t).trim_end();
    t.eq_ignore_ascii_case("exit") || t.eq_ignore_ascii_case("quit") || t == "\\q"
}

fn prompt(text: &str) {
    print!("{text}");
    let _ = io::stdout().flush();
}

/// Runs the SQL given with `-e`. Returns true when no statement failed.
fn run_sql_arg(db: &mut Database, sql: &str) -> bool {
    let mut splitter = StatementSplitter::new();
    for line in sql.lines() {
        for stmt in splitter.push_line(line) {
            if !run_statement(db, &stmt, false) {
                return false;
            }
        }
    }
    match splitter.finish() {
        Some(stmt) => run_statement(db, &stmt, false),
        None => true,
    }
}

/// Runs the read-eval-print loop on stdin. Returns true when no statement failed.
fn run_stdin(db: &mut Database) -> bool {
    let interactive = io::stdin().is_terminal();
    let mut splitter = StatementSplitter::new();
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        if interactive {
            prompt(if splitter.is_empty() {
                "rustql> "
            } else {
                "    -> "
            });
        }
        let line = match lines.next() {
            Some(Ok(line)) => line,
            Some(Err(e)) => {
                eprintln!("ERROR: cannot read input: {e}");
                return false;
            }
            None => break,
        };
        if splitter.is_empty() && is_exit_command(&line) {
            return true;
        }
        for stmt in splitter.push_line(&line) {
            if !run_statement(db, &stmt, interactive) && !interactive {
                return false;
            }
        }
    }
    if interactive {
        println!();
    }
    if let Some(stmt) = splitter.finish() {
        // Interactive sessions always exit 0; piped input stops at the first error.
        return run_statement(db, &stmt, interactive) || interactive;
    }
    true
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut db = match Database::open(Path::new(&args.db_file)) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let ok = match &args.sql {
        Some(sql) => run_sql_arg(&mut db, sql),
        None => run_stdin(&mut db),
    };
    // On `quit`, `exit`, `\q` or EOF: a clean shutdown, which rolls back an
    // open transaction as a MySQL disconnect does.
    let closed = db.close();
    if let Err(e) = &closed {
        eprintln!("{e}");
    }
    if ok && closed.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustql_engine::{QueryResult, Value};
    use std::path::PathBuf;

    /// A fresh temp database path; the file and its log are removed on drop.
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> TempDb {
            let p = std::env::temp_dir()
                .join(format!("rustql-cli-test-{}-{tag}.db", std::process::id()));
            let db = TempDb(p);
            db.remove();
            db
        }

        fn wal(&self) -> PathBuf {
            let mut s = self.0.clone().into_os_string();
            s.push(".wal");
            PathBuf::from(s)
        }

        fn remove(&self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.wal());
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            self.remove();
        }
    }

    #[test]
    fn transaction_statements_print_query_ok() {
        let tmp = TempDb::new("txn-ok");
        let mut db = Database::open(&tmp.0).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
        for sql in [
            "BEGIN",
            "COMMIT",
            "START TRANSACTION",
            "ROLLBACK",
            "SET autocommit = 0",
            "SET autocommit = 1",
        ] {
            let r = db.execute(sql).unwrap();
            assert_eq!(r.len(), 1, "{sql}");
            assert_eq!(
                format::render_result(&r[0], 0.0),
                "Query OK, 0 rows affected (0.00 sec)",
                "{sql}"
            );
        }
        db.close().unwrap();
    }

    #[test]
    fn exit_with_open_transaction_rolls_back() {
        let tmp = TempDb::new("exit-rollback");
        let mut db = Database::open(&tmp.0).unwrap();
        assert!(run_sql_arg(
            &mut db,
            "CREATE TABLE t (id INT PRIMARY KEY);\nINSERT INTO t VALUES (1);\n\
             BEGIN;\nINSERT INTO t VALUES (2);"
        ));
        assert!(db.in_transaction());
        // What `main` does on exit.
        db.close().unwrap();
        // The log lives next to the data file.
        assert!(tmp.wal().exists());
        let mut db = Database::open(&tmp.0).unwrap();
        assert_eq!(
            db.execute("SELECT id FROM t").unwrap(),
            vec![QueryResult::Rows {
                columns: vec!["id".to_string()],
                rows: vec![vec![Value::Int(1)]],
            }]
        );
        db.close().unwrap();
    }
}
