//! `rustql-bench compare`: the same data and queries on several engines.
//!
//! - `emit --scale N --out DIR` writes the schema, data, analyze scripts and queries.
//! - `run --engine NAME --addr HOST:PORT --user U [--password P] [--db NAME]
//!   [--init SQL]... --dir DIR [--load] [--analyze FILE] --repeat R --out FILE.tsv` loads
//!   and/or times the queries over the MySQL protocol; an ANALYZE result
//!   row with `Msg_type` `Error` fails the run.
//! - `report FILE.tsv...` prints Markdown and fails if results differ.

mod datagen;
mod queries;
mod report;
mod wire;

use std::path::{Path, PathBuf};
use std::time::Instant;

use report::Line;
use wire::QueryOutcome;

const USAGE: &str = "usage: rustql-bench compare emit --scale N --out DIR\n\
    \x20      rustql-bench compare run --engine NAME --addr HOST:PORT --user U [--password P] \
    [--db NAME] [--init SQL]... --dir DIR [--load] [--analyze FILE] --repeat R --out FILE.tsv\n\
    \x20      rustql-bench compare report FILE.tsv...";

/// A text result set: NULL is `None`.
type Rows = Vec<Vec<Option<String>>>;

/// 64-bit FNV-1a.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Wrapping sum over rows of `fnv1a64` of the row's text (values joined by
/// tabs, NULL as `\N`): independent of row order.
pub fn checksum(rows: &[Vec<Option<String>>]) -> u64 {
    rows.iter().fold(0u64, |sum, row| {
        let text: Vec<&str> = row.iter().map(|v| v.as_deref().unwrap_or("\\N")).collect();
        sum.wrapping_add(fnv1a64(text.join("\t").as_bytes()))
    })
}

/// The statements of a script: one per line, blank and `--` lines skipped,
/// the trailing `;` dropped.
fn statements(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .map(|l| l.trim_end_matches(';').trim_end().to_string())
        .collect()
}

/// Writes the benchmark files for `scale` into `out`.
pub fn emit(scale: f64, out: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(out)?;
    let analyze = datagen::analyze_mysql_sql();
    let files = [
        ("schema.sql", datagen::schema_sql()),
        ("data.sql", datagen::data_sql(&datagen::generate(scale))),
        ("analyze-rustql.sql", analyze.clone()),
        ("analyze-mysql.sql", analyze),
        ("analyze-sqlite.sql", datagen::analyze_sqlite_sql()),
        ("queries.sql", queries::queries_sql()),
    ];
    for (name, text) in files {
        std::fs::write(out.join(name), text)?;
    }
    Ok(())
}

/// `compare run` settings.
#[derive(Debug, Clone, PartialEq)]
pub struct RunArgs {
    /// A label; one containing "mysql" asks for `EXPLAIN FORMAT=TREE` plans.
    pub engine: String,
    pub addr: String,
    pub user: String,
    pub password: String,
    /// A database to `USE` first (MySQL needs one; RustQL serves one).
    pub db: Option<String>,
    /// Statements sent once after connecting and `USE`, before load/analyze/timing.
    pub init: Vec<String>,
    pub dir: PathBuf,
    pub load: bool,
    pub analyze: Option<PathBuf>,
    pub repeat: usize,
    pub out: PathBuf,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let (mut engine, mut addr, mut user, mut dir, mut out) = (None, None, None, None, None);
    let mut a = RunArgs {
        engine: String::new(),
        addr: String::new(),
        user: String::new(),
        password: String::new(),
        db: None,
        init: Vec::new(),
        dir: PathBuf::new(),
        load: false,
        analyze: None,
        repeat: 0,
        out: PathBuf::new(),
    };
    let mut repeat = None;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--load" {
            a.load = true;
            continue;
        }
        let v = it.next().ok_or(format!("{flag} needs a value"))?.clone();
        match flag.as_str() {
            "--engine" => engine = Some(v),
            "--addr" => addr = Some(v),
            "--user" => user = Some(v),
            "--password" => a.password = v,
            "--db" => a.db = Some(v),
            "--init" => a.init.push(v),
            "--dir" => dir = Some(PathBuf::from(v)),
            "--analyze" => a.analyze = Some(PathBuf::from(v)),
            "--repeat" => {
                repeat = Some(
                    v.parse::<usize>()
                        .ok()
                        .filter(|&r| r > 0)
                        .ok_or("--repeat needs a positive count")?,
                )
            }
            "--out" => out = Some(PathBuf::from(v)),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    let need = |name: &str| format!("{name} is required");
    a.engine = engine.ok_or_else(|| need("--engine"))?;
    a.addr = addr.ok_or_else(|| need("--addr"))?;
    a.user = user.ok_or_else(|| need("--user"))?;
    a.dir = dir.ok_or_else(|| need("--dir"))?;
    a.repeat = repeat.ok_or_else(|| need("--repeat"))?;
    a.out = out.ok_or_else(|| need("--out"))?;
    Ok(a)
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs `sql`, turning an I/O failure or a server error into an error message.
fn must(c: &mut wire::Client, sql: &str) -> Result<QueryOutcome, String> {
    match c.query(sql).map_err(|e| format!("I/O error: {e}"))? {
        QueryOutcome::Err { code, message } => {
            let head: String = sql.chars().take(120).collect();
            Err(format!("ERROR {code}: {message}\n  in: {head}"))
        }
        ok => Ok(ok),
    }
}

/// Runs every statement of `path`, failing on the first error.
fn run_script(c: &mut wire::Client, path: &Path) -> Result<usize, String> {
    let stmts = statements(&read(path)?);
    for s in &stmts {
        must(c, s)?;
    }
    Ok(stmts.len())
}

/// Runs every ANALYZE statement of `path`, failing on the first error:
/// an ERR packet, or a result row whose `Msg_type` is `Error` (any case),
/// which is how MySQL and RustQL report a failed table or histogram.
fn run_analyze_script(c: &mut wire::Client, path: &Path) -> Result<usize, String> {
    let stmts = statements(&read(path)?);
    for s in &stmts {
        if let QueryOutcome::Rows { columns, rows } = must(c, s)?
            && let Some(msg) = analyze_error(&columns, &rows)
        {
            let head: String = s.chars().take(120).collect();
            return Err(format!("ANALYZE reported an error: {msg}\n  in: {head}"));
        }
    }
    Ok(stmts.len())
}

/// The `Msg_text` of the first ANALYZE result row whose `Msg_type` is
/// `Error`, if any.
fn analyze_error(columns: &[String], rows: &[Vec<Option<String>>]) -> Option<String> {
    let col = |name: &str| columns.iter().position(|c| c.eq_ignore_ascii_case(name));
    let ty = col("Msg_type")?;
    let text = col("Msg_text");
    rows.iter()
        .find(|r| {
            r.get(ty)
                .and_then(Option::as_deref)
                .is_some_and(|t| t.eq_ignore_ascii_case("error"))
        })
        .map(|r| {
            text.and_then(|i| r.get(i).cloned().flatten())
                .unwrap_or_default()
        })
}

/// A plan's lines (one per result row, or newline-separated in one cell)
/// joined by ` | `. The last column holds the plan text (SQLite's `detail`).
fn plan_text(rows: &[Vec<Option<String>>]) -> String {
    rows.iter()
        .filter_map(|r| r.last().cloned().flatten())
        .flat_map(|cell| {
            cell.lines()
                .map(|l| l.replace('\t', " ").trim_end().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The plan `engine` chose for `sql`; a failed EXPLAIN is reported as text.
fn plan(c: &mut wire::Client, engine: &str, sql: &str) -> Result<String, String> {
    let explain = if engine.to_ascii_lowercase().contains("mysql") {
        "EXPLAIN FORMAT=TREE"
    } else {
        "EXPLAIN"
    };
    Ok(
        match c
            .query(&format!("{explain} {sql}"))
            .map_err(|e| format!("I/O error: {e}"))?
        {
            QueryOutcome::Rows { rows, .. } => plan_text(&rows),
            QueryOutcome::Err { code, message } => {
                format!(
                    "(EXPLAIN failed: ERROR {code}: {})",
                    plan_text(&[vec![Some(message)]])
                )
            }
            QueryOutcome::Ok { .. } => "(EXPLAIN returned no rows)".to_string(),
        },
    )
}

/// One timed execution: (ms, rows).
fn timed(c: &mut wire::Client, sql: &str) -> Result<(f64, Rows), String> {
    let start = Instant::now();
    let outcome = must(c, sql)?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    match outcome {
        QueryOutcome::Rows { rows, .. } => Ok((ms, rows)),
        other => Err(format!("expected rows from '{sql}', got {other:?}")),
    }
}

/// Loads (if asked), analyzes (if asked), then times each query of
/// `queries.sql` (one untimed warm-up, then the median of `repeat` runs),
/// writing and returning the TSV lines.
pub fn run(a: &RunArgs) -> Result<Vec<Line>, String> {
    let qs = queries::parse_queries(&read(&a.dir.join("queries.sql"))?)?;
    let mut c = wire::connect(&a.addr, &a.user, &a.password)
        .map_err(|e| format!("connect {}: {e}", a.addr))?;
    if let Some(db) = &a.db {
        must(&mut c, &format!("USE `{db}`"))?;
    }
    for stmt in &a.init {
        must(&mut c, stmt)?;
    }
    if a.load {
        let start = Instant::now();
        let n = run_script(&mut c, &a.dir.join("schema.sql"))?
            + run_script(&mut c, &a.dir.join("data.sql"))?;
        eprintln!(
            "{}: loaded ({n} statements, {:.1} s)",
            a.engine,
            start.elapsed().as_secs_f64()
        );
    }
    if let Some(file) = &a.analyze {
        let start = Instant::now();
        let n = run_analyze_script(&mut c, file)?;
        eprintln!(
            "{}: analyzed ({n} statements, {:.1} s)",
            a.engine,
            start.elapsed().as_secs_f64()
        );
    }
    let mut lines = Vec::new();
    for (id, sql) in &qs {
        let plan = plan(&mut c, &a.engine, sql)?;
        let (_, warm) = timed(&mut c, sql)?;
        let mut times = Vec::with_capacity(a.repeat);
        for _ in 0..a.repeat {
            times.push(timed(&mut c, sql)?.0);
        }
        let ms: f64 = format!("{:.3}", crate::median(times))
            .parse()
            .expect("formatted f64");
        eprintln!("{}: {id} {ms:.3} ms, {} rows", a.engine, warm.len());
        lines.push(Line {
            query: id.clone(),
            median_ms: ms,
            rows: warm.len() as u64,
            checksum: format!("{:016x}", checksum(&warm)),
            plan,
        });
    }
    let tsv: String = lines.iter().map(|l| l.to_tsv() + "\n").collect();
    std::fs::write(&a.out, tsv).map_err(|e| format!("{}: {e}", a.out.display()))?;
    Ok(lines)
}

fn emit_main(args: &[String]) -> Result<(), String> {
    let (mut scale, mut out) = (1.0f64, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--scale" => {
                scale = v
                    .parse()
                    .ok()
                    .filter(|s: &f64| *s > 0.0 && s.is_finite())
                    .ok_or("--scale needs a positive number")?
            }
            "--out" => out = Some(PathBuf::from(v)),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    let out = out.ok_or("--out is required")?;
    emit(scale, &out).map_err(|e| format!("{}: {e}", out.display()))
}

/// Prints the report; `Ok(false)` when results differ.
fn report_main(files: &[String]) -> Result<bool, String> {
    if files.is_empty() {
        return Err("report needs at least one TSV file".into());
    }
    let mut runs = Vec::new();
    for f in files {
        let path = Path::new(f);
        let label = path
            .file_stem()
            .map_or_else(|| f.clone(), |s| s.to_string_lossy().into_owned());
        let lines = report::parse_tsv(&read(path)?).map_err(|e| format!("{f}: {e}"))?;
        runs.push((label, lines));
    }
    print!("{}", report::render(&runs));
    match report::check(&runs) {
        Ok(()) => Ok(true),
        Err(e) => {
            eprintln!("results differ from {}:\n{e}", runs[0].0);
            Ok(false)
        }
    }
}

/// Entry point for `rustql-bench compare ...`; returns the exit code.
pub fn main(args: &[String]) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("emit") => emit_main(&args[1..]).map(|()| true),
        Some("run") => parse_run_args(&args[1..]).and_then(|a| run(&a).map(|_| true)),
        Some("report") => report_main(&args[1..]),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("rustql-bench compare: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "rustql-bench-compare-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Serves a fresh database on 127.0.0.1:0 from a background thread (as
    /// crates/server/tests/support does); the thread ends with the test process.
    fn start_server(dir: &Path) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let instance = rustql_engine::Instance::open(
            dir,
            Some("bench"),
            rustql_engine::StorageOptions::default(),
        )
        .unwrap();
        std::thread::spawn(move || {
            let _ = rustql_server::serve(instance, listener, &rustql_server::Config::default());
        });
        addr
    }

    fn row(vals: &[Option<&str>]) -> Vec<Option<String>> {
        vals.iter().map(|v| v.map(String::from)).collect()
    }

    #[test]
    fn fnv1a64_known_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn checksum_order_independent() {
        let a = row(&[Some("1"), None]);
        let b = row(&[Some("2"), Some("x")]);
        let c = row(&[Some("3"), Some("")]);
        let forward = checksum(&[a.clone(), b.clone(), c.clone()]);
        assert_eq!(forward, checksum(&[c.clone(), a.clone(), b.clone()]));
        assert_ne!(forward, checksum(&[a.clone(), b.clone()]));
        // NULL and the empty string differ; the tab separates values.
        assert_ne!(checksum(&[a]), checksum(&[row(&[Some("1"), Some("")])]));
        assert_eq!(checksum(&[row(&[Some("1"), None])]), fnv1a64(b"1\t\\N"));
        assert_eq!(checksum(&[]), 0);
    }

    #[test]
    fn datagen_deterministic() {
        let (x, y) = (TempDir::new("emit-a"), TempDir::new("emit-b"));
        emit(0.1, &x.0).unwrap();
        emit(0.1, &y.0).unwrap();
        let files = [
            "schema.sql",
            "data.sql",
            "analyze-rustql.sql",
            "analyze-mysql.sql",
            "analyze-sqlite.sql",
            "queries.sql",
        ];
        for f in files {
            let a = std::fs::read(x.0.join(f)).unwrap();
            let b = std::fs::read(y.0.join(f)).unwrap();
            assert!(!a.is_empty(), "{f} empty");
            assert!(a == b, "{f} differs between emits");
        }
    }

    #[test]
    fn wire_client_against_rustql_server() {
        let dir = TempDir::new("wire");
        let addr = start_server(&dir.0);
        let mut c = wire::connect(&addr, "root", "").unwrap();
        assert_eq!(
            c.query("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10))")
                .unwrap(),
            QueryOutcome::Ok { affected: 0 }
        );
        assert_eq!(
            c.query("INSERT INTO t VALUES (1, 'a'), (2, NULL)").unwrap(),
            QueryOutcome::Ok { affected: 2 }
        );
        assert_eq!(
            c.query("SELECT id, name FROM t ORDER BY id").unwrap(),
            QueryOutcome::Rows {
                columns: vec!["id".to_string(), "name".to_string()],
                rows: vec![row(&[Some("1"), Some("a")]), row(&[Some("2"), None])],
            }
        );
        match c.query("SELECT * FROM missing").unwrap() {
            QueryOutcome::Err { code, message } => {
                assert_eq!(code, 1146);
                assert!(message.contains("missing"), "{message}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
        // The connection survives an error.
        assert!(matches!(
            c.query("SELECT COUNT(*) FROM t").unwrap(),
            QueryOutcome::Rows { rows, .. } if rows == vec![row(&[Some("2")])]
        ));
        // A wrong password is refused at login.
        assert!(wire::connect(&addr, "root", "nope").is_err());
    }

    #[test]
    fn emit_then_run_small_scale() {
        let data = TempDir::new("small-data");
        let served = TempDir::new("small-db");
        emit(0.01, &data.0).unwrap();
        let addr = start_server(&served.0);
        let out = data.0.join("rustql.tsv");
        let a = RunArgs {
            engine: "rustql".to_string(),
            addr,
            user: "root".to_string(),
            password: String::new(),
            db: None,
            init: Vec::new(),
            dir: data.0.clone(),
            load: true,
            analyze: Some(data.0.join("analyze-rustql.sql")),
            repeat: 1,
            out: out.clone(),
        };
        let lines = run(&a).unwrap();
        assert_eq!(lines.len(), 10);
        for l in &lines {
            assert!(l.rows > 0, "{} returned no rows", l.query);
            assert!(!l.plan.is_empty(), "{} has no plan", l.query);
            assert!(!l.plan.contains('\t') && !l.plan.contains('\n'));
        }
        let tsv = std::fs::read_to_string(&out).unwrap();
        assert_eq!(tsv.lines().count(), 10);
        assert_eq!(report::parse_tsv(&tsv).unwrap(), lines);

        // Row-at-a-time execution gives the same checksums.
        let row_run = RunArgs {
            init: vec!["SET rustql_vectorized = OFF".to_string()],
            load: false,
            out: data.0.join("rustql-row.tsv"),
            ..a
        };
        let row_lines = run(&row_run).unwrap();
        let sums = |ls: &[Line]| -> Vec<(String, String)> {
            ls.iter()
                .map(|l| (l.query.clone(), l.checksum.clone()))
                .collect()
        };
        assert_eq!(sums(&row_lines), sums(&lines));
    }

    #[test]
    fn analyze_error_rows_fail_the_run() {
        // ANALYZE reports a failure as a result row with Msg_type `Error`
        // (MySQL and RustQL alike), not as an ERR packet: `run --analyze`
        // must still fail, naming the statement and the message.
        let data = TempDir::new("analyze-err");
        let served = TempDir::new("analyze-err-db");
        emit(0.01, &data.0).unwrap();
        let addr = start_server(&served.0);
        let mut c = wire::connect(&addr, "root", "").unwrap();
        must(
            &mut c,
            "CREATE TABLE customers (id INT PRIMARY KEY, segment INT)",
        )
        .unwrap();
        let args = |analyze: PathBuf| RunArgs {
            engine: "rustql".to_string(),
            addr: addr.clone(),
            user: "root".to_string(),
            password: String::new(),
            db: None,
            init: Vec::new(),
            dir: data.0.clone(),
            load: false,
            analyze: Some(analyze),
            repeat: 1,
            out: data.0.join("out.tsv"),
        };
        let cases = [
            (
                "ANALYZE TABLE customers UPDATE HISTOGRAM ON nope WITH 10 BUCKETS",
                "The column 'nope' does not exist.",
            ),
            ("ANALYZE TABLE no_such_table", "doesn't exist"),
        ];
        for (i, (stmt, msg)) in cases.into_iter().enumerate() {
            let file = data.0.join(format!("analyze-bad-{i}.sql"));
            std::fs::write(&file, format!("ANALYZE TABLE customers;\n{stmt};\n")).unwrap();
            let err = run(&args(file)).unwrap_err();
            assert!(err.contains(stmt), "{err}");
            assert!(err.contains(msg), "{err}");
        }
        // Status rows alone pass the analyze step (the run then fails on
        // the queries, whose tables were never loaded).
        let file = data.0.join("analyze-ok.sql");
        std::fs::write(
            &file,
            "ANALYZE TABLE customers;\nANALYZE TABLE customers UPDATE HISTOGRAM ON segment;\n",
        )
        .unwrap();
        let err = run(&args(file)).unwrap_err();
        assert!(!err.contains("ANALYZE"), "{err}");
    }

    #[test]
    fn run_args_parse() {
        let argv: Vec<String> = "--engine mysql --addr 127.0.0.1:3306 --user u --password p \
             --dir d --load --analyze d/a.sql --repeat 3 --out m.tsv"
            .split_whitespace()
            .map(String::from)
            .collect();
        let a = parse_run_args(&argv).unwrap();
        assert_eq!(a.engine, "mysql");
        assert_eq!(a.password, "p");
        assert!(a.load);
        assert!(a.init.is_empty());
        assert_eq!(a.analyze, Some(PathBuf::from("d/a.sql")));
        assert_eq!(a.repeat, 3);
        assert!(parse_run_args(&argv[..4]).is_err());

        let mut with_init = argv.clone();
        for stmt in ["SET a = 1", "SET b = 2"] {
            with_init.push("--init".to_string());
            with_init.push(stmt.to_string());
        }
        let a = parse_run_args(&with_init).unwrap();
        assert_eq!(a.init, ["SET a = 1", "SET b = 2"]);
    }

    #[test]
    fn queries_cover_q8_to_q10() {
        assert_eq!(queries::QUERIES.len(), 10);
        for (i, (id, _, _)) in queries::QUERIES.iter().enumerate() {
            assert_eq!(*id, format!("Q{}", i + 1));
        }
    }
}
