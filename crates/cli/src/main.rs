//! `rustql`: an interactive SQL shell for the RustQL engine.

mod format;
mod splitter;

use rustql_engine::{Database, QueryResult};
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
                if let QueryResult::Rows { columns, rows } = result {
                    println!("{}", format::render_table(columns, rows));
                }
                println!("{}\n", format::status_line(result, secs));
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
    let mut ok = true;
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
            return ok;
        }
        for stmt in splitter.push_line(&line) {
            if !run_statement(db, &stmt, interactive) {
                ok = false;
                if !interactive {
                    return false;
                }
            }
        }
    }
    if interactive {
        println!();
    }
    if let Some(stmt) = splitter.finish() {
        ok &= run_statement(db, &stmt, interactive);
    }
    ok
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
