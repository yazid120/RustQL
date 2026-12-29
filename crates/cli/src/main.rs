//! `rustql`: an interactive SQL shell for the RustQL engine.

mod format;
mod splitter;

use rustql_engine::Database;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use splitter::StatementSplitter;

const USAGE: &str = "usage: rustql [DB_FILE] [-e SQL] | rustql --serve [DB_FILE] [--port N] \
[--bind ADDR] [--password PW] [--wait-timeout SECS]";

struct Args {
    db_file: String,
    mode: Mode,
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    /// The SQL shell: run `sql` (from `-e`) or read statements from stdin.
    Shell { sql: Option<String> },
    /// `--serve`: the MySQL protocol server.
    Serve(ServeArgs),
}

#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    port: u16,
    bind: String,
    password: Option<String>,
    /// Seconds; at least 1.
    wait_timeout: u64,
}

/// Parses the value of a numeric option; `what` names it in the error.
fn parse_number<T: std::str::FromStr>(what: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid value for {what}: {value}"))
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut db_file = None;
    let mut sql = None;
    let mut serve = false;
    // The first server option given, reported if --serve is missing.
    let mut server_option = None;
    let mut port = 3307;
    let mut bind = "127.0.0.1".to_string();
    let mut password = None;
    let mut wait_timeout = 28800;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-e" => sql = Some(args.next().ok_or("option -e needs an argument")?),
            "--serve" => serve = true,
            "--port" | "--bind" | "--password" | "--wait-timeout" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("option {arg} needs an argument"))?;
                match arg.as_str() {
                    "--port" => port = parse_number(&arg, &value)?,
                    "--bind" => bind = value,
                    "--password" => password = Some(value),
                    _ => {
                        wait_timeout = parse_number(&arg, &value)?;
                        if wait_timeout == 0 {
                            return Err(format!("invalid value for {arg}: 0 (minimum 1)"));
                        }
                    }
                }
                server_option.get_or_insert(arg);
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {
                return Err(format!("unknown option {arg}"));
            }
            _ if db_file.is_none() => db_file = Some(arg),
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    let mode = if serve {
        if sql.is_some() {
            return Err("option -e cannot be used with --serve".to_string());
        }
        Mode::Serve(ServeArgs {
            port,
            bind,
            password,
            wait_timeout,
        })
    } else {
        if let Some(opt) = server_option {
            return Err(format!("option {opt} needs --serve"));
        }
        Mode::Shell { sql }
    };
    Ok(Args {
        db_file: db_file.unwrap_or_else(|| "rustql.db".to_string()),
        mode,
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
    match args.mode {
        Mode::Shell { sql } => run_shell(&args.db_file, sql.as_deref()),
        Mode::Serve(serve) => run_server(&args.db_file, serve),
    }
}

/// `--serve`: runs until killed; returns only if the server cannot start.
/// The warning for a server open to the network with a passwordless
/// `root`: bound to anything but loopback (`localhost`, `127.x.x.x`, `::1`)
/// without a password (or with an empty one).
fn exposure_warning(bind: &str, password: Option<&str>) -> Option<String> {
    let loopback = bind.eq_ignore_ascii_case("localhost")
        || bind
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if loopback || password.is_some_and(|p| !p.is_empty()) {
        return None;
    }
    Some(format!(
        "warning: listening on {bind} with no password: anyone who can reach the port logs in as root"
    ))
}

fn run_server(db_file: &str, args: ServeArgs) -> ExitCode {
    if let Some(w) = exposure_warning(&args.bind, args.password.as_deref()) {
        eprintln!("{w}");
    }
    let cfg = rustql_server::Config {
        password: args.password,
        wait_timeout: Duration::from_secs(args.wait_timeout),
    };
    match rustql_server::run(
        &rustql_server::Target::File(Path::new(db_file).to_path_buf()),
        &args.bind,
        args.port,
        &cfg,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

/// The SQL shell: runs `sql` if given, else reads statements from stdin.
fn run_shell(db_file: &str, sql: Option<&str>) -> ExitCode {
    let mut db = match Database::open(Path::new(db_file)) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let ok = match sql {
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

    #[test]
    fn exposure_warning_only_off_loopback_without_password() {
        for bind in ["127.0.0.1", "127.0.0.2", "::1", "localhost", "LOCALHOST"] {
            assert_eq!(exposure_warning(bind, None), None, "{bind}");
        }
        assert_eq!(exposure_warning("0.0.0.0", Some("pw")), None);
        for (bind, pw) in [("0.0.0.0", None), ("192.168.1.5", Some("")), ("::", None)] {
            let w = exposure_warning(bind, pw).expect(bind);
            assert!(w.starts_with("warning: ") && w.contains(bind), "{w}");
        }
    }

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

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parse_args_shell_forms_unchanged() {
        let a = parse(&[]).unwrap();
        assert_eq!(a.db_file, "rustql.db");
        assert_eq!(a.mode, Mode::Shell { sql: None });
        let a = parse(&["x.db", "-e", "SELECT 1"]).unwrap();
        assert_eq!(a.db_file, "x.db");
        assert_eq!(
            a.mode,
            Mode::Shell {
                sql: Some("SELECT 1".to_string())
            }
        );
        assert!(parse(&["-e"]).is_err());
        assert!(parse(&["a.db", "b.db"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
    }

    #[test]
    fn parse_args_serve_with_options() {
        let a = parse(&[
            "--serve",
            "db",
            "--port",
            "4000",
            "--password",
            "x",
            "--wait-timeout",
            "9",
        ])
        .unwrap();
        assert_eq!(a.db_file, "db");
        assert_eq!(
            a.mode,
            Mode::Serve(ServeArgs {
                port: 4000,
                bind: "127.0.0.1".to_string(),
                password: Some("x".to_string()),
                wait_timeout: 9,
            })
        );
        let a = parse(&["--bind", "0.0.0.0", "--serve"]).unwrap();
        assert_eq!(a.db_file, "rustql.db");
        match a.mode {
            Mode::Serve(s) => assert_eq!(s.bind, "0.0.0.0"),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn parse_args_serve_defaults() {
        let a = parse(&["--serve", "d.db"]).unwrap();
        assert_eq!(a.db_file, "d.db");
        assert_eq!(
            a.mode,
            Mode::Serve(ServeArgs {
                port: 3307,
                bind: "127.0.0.1".to_string(),
                password: None,
                wait_timeout: 28800,
            })
        );
    }

    #[test]
    fn parse_args_serve_usage_errors() {
        // Out of range, not a number, missing value.
        assert!(parse(&["--serve", "--port", "70000"]).is_err());
        assert!(parse(&["--serve", "--port", "abc"]).is_err());
        assert!(parse(&["--serve", "--port"]).is_err());
        assert!(parse(&["--serve", "--wait-timeout", "-5"]).is_err());
        // A zero timeout would make set_read_timeout fail.
        assert!(parse(&["--serve", "--wait-timeout", "0"]).is_err());
        // Server options without --serve.
        assert!(parse(&["--port", "1"]).is_err());
        assert!(parse(&["db", "--bind", "0.0.0.0"]).is_err());
        assert!(parse(&["--password", "pw"]).is_err());
        assert!(parse(&["--wait-timeout", "10"]).is_err());
        // -e with --serve, in either order.
        assert!(parse(&["--serve", "-e", "x"]).is_err());
        assert!(parse(&["-e", "x", "--serve"]).is_err());
    }
}
