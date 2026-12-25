//! `rustql-bench`: transactions per second of a few autocommit workloads at
//! 1, 2, 4, 8 ... threads, printed as a Markdown table; `rustql-bench compare
//! ...` compares engines on the same data and queries (see `compare`).

mod compare;

use rustql_engine::{Database, FlushPolicy, Session, StorageOptions};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    InsertOne,
    UpdateOne,
    InsertMany,
    PointSelect,
}

const ALL_WORKLOADS: [Workload; 4] = [
    Workload::InsertOne,
    Workload::UpdateOne,
    Workload::InsertMany,
    Workload::PointSelect,
];

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Workload::InsertOne => "insert-one",
            Workload::UpdateOne => "update-one",
            Workload::InsertMany => "insert-many",
            Workload::PointSelect => "point-select",
        }
    }

    fn parse(s: &str) -> Result<Workload, String> {
        ALL_WORKLOADS
            .into_iter()
            .find(|w| w.name() == s)
            .ok_or_else(|| format!("unknown workload '{s}'"))
    }
}

#[derive(Debug, PartialEq)]
struct Args {
    threads: Vec<usize>,
    secs: u64,
    warmup: u64,
    rows: u64,
    flush: FlushPolicy,
    frames: Option<usize>,
    checkpoint_bytes: u64,
    repeat: usize,
    dir: Option<PathBuf>,
    workloads: Vec<Workload>,
}

fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        threads: vec![1, 2, 4, 8],
        secs: 5,
        warmup: 1,
        rows: 100_000,
        flush: FlushPolicy::Sync,
        frames: None,
        checkpoint_bytes: 1 << 30,
        repeat: 1,
        dir: None,
        workloads: ALL_WORKLOADS.to_vec(),
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--nosync" {
            a.flush = FlushPolicy::NoSync;
            continue;
        }
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let num = |v: &str| v.parse::<u64>().map_err(|_| format!("bad number '{v}'"));
        match flag.as_str() {
            "--threads" => {
                a.threads = v
                    .split(',')
                    .map(|t| num(t).map(|n| n as usize))
                    .collect::<Result<_, _>>()?
            }
            "--secs" => a.secs = num(v)?,
            "--warmup" => a.warmup = num(v)?,
            "--rows" => a.rows = num(v)?,
            "--frames" => a.frames = Some(num(v)? as usize),
            "--checkpoint-bytes" => a.checkpoint_bytes = num(v)?,
            "--repeat" => a.repeat = num(v)? as usize,
            "--dir" => a.dir = Some(PathBuf::from(v)),
            "--workloads" => {
                a.workloads = v
                    .split(',')
                    .map(Workload::parse)
                    .collect::<Result<_, _>>()?
            }
            _ => return Err(format!("unknown flag '{flag}'")),
        }
    }
    if a.repeat == 0 {
        return Err("--repeat needs a positive count".into());
    }
    if a.threads.is_empty() || a.threads.contains(&0) {
        return Err("--threads needs positive counts".into());
    }
    Ok(a)
}

/// xorshift64: a small deterministic generator, seeded per thread.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> XorShift {
        XorShift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct Cell {
    tps: f64,
    /// Statements that ran out the lock wait (ERROR 1205).
    lock_waits: u64,
    /// Transactions rolled back as deadlock victims (ERROR 1213).
    deadlocks: u64,
}

/// A commit or retry counts only when it happens inside the measured
/// window: after the warm-up and no later than the deadline.
fn in_window(t: Instant, measure_from: Instant, deadline: Instant) -> bool {
    t >= measure_from && t <= deadline
}

/// Consecutive 1205/1213 retries of one transaction before the run aborts.
const MAX_RETRIES: u32 = 1000;

#[derive(Debug, PartialEq)]
enum Retry {
    Again,
    /// The deadline passed: drop the transaction without counting it.
    GiveUp,
    /// Too many retries in a row: something is stuck.
    Abort,
}

fn next_retry(attempts: u32, now: Instant, deadline: Instant) -> Retry {
    if now >= deadline {
        Retry::GiveUp
    } else if attempts >= MAX_RETRIES {
        Retry::Abort
    } else {
        Retry::Again
    }
}

/// Median; the mean of the two middle values for an even count.
fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    match v.len() {
        0 => 0.0,
        n if n % 2 == 1 => v[n / 2],
        n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    }
}

fn render_table(threads: &[usize], rows: &[(Workload, Vec<Cell>)]) -> String {
    let mut s = String::from("| workload |");
    for t in threads {
        s += &format!(" {t} |");
    }
    s += "\n|---|";
    for _ in threads {
        s += "---:|";
    }
    s += "\n";
    for (w, cells) in rows {
        s += &format!("| {} |", w.name());
        for c in cells {
            s += &format!(" {:.0} |", c.tps);
        }
        s += "\n";
    }
    s
}

fn git_head() -> String {
    Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn default_frames(rows: u64) -> usize {
    ((rows * 150 / 16384 * 2) as usize).max(4096)
}

const PAD: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

fn table_for(w: Workload, thread: usize) -> String {
    if w == Workload::InsertMany {
        format!("t{thread}")
    } else {
        "t".into()
    }
}

fn setup(db: &Database, w: Workload, threads: usize, rows: u64) -> rustql_engine::Result<()> {
    let mut s = db.session();
    let ddl = |name: &str| {
        format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, v BIGINT, pad VARCHAR(100))")
    };
    match w {
        Workload::InsertOne => {
            s.execute(&ddl("t"))?;
        }
        Workload::InsertMany => {
            for i in 0..threads {
                s.execute(&ddl(&format!("t{i}")))?;
            }
        }
        Workload::UpdateOne | Workload::PointSelect => {
            s.execute(&ddl("t"))?;
            let mut id = 0;
            while id < rows {
                let end = (id + 500).min(rows);
                let values: Vec<String> = (id..end).map(|i| format!("({i}, 0, '{PAD}')")).collect();
                s.execute("BEGIN")?;
                s.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))?;
                s.execute("COMMIT")?;
                id = end;
            }
        }
    }
    Ok(())
}

/// One thread: runs autocommit transactions until `deadline`, counting the
/// ones that commit inside the measured window in `done`.
fn worker(
    mut s: Session<'_>,
    w: Workload,
    thread: usize,
    rows: u64,
    deadline: Instant,
    measure_from: Instant,
    counters: (&AtomicU64, &AtomicU64, &AtomicU64),
) {
    let (done, waits, deadlocks) = counters;
    let mut rng = XorShift::new(thread as u64 + 1);
    let table = table_for(w, thread);
    let base = thread as u64 * 1_000_000_000;
    let mut n = 0u64;
    while Instant::now() < deadline {
        let sql = match w {
            Workload::InsertOne | Workload::InsertMany => {
                format!("INSERT INTO {table} VALUES ({}, {n}, '{PAD}')", base + n)
            }
            Workload::UpdateOne => format!(
                "UPDATE t SET v = v + 1 WHERE id = {}",
                rng.next() % rows.max(1)
            ),
            Workload::PointSelect => {
                format!("SELECT v FROM t WHERE id = {}", rng.next() % rows.max(1))
            }
        };
        let mut attempts = 0u32;
        let committed = loop {
            match s.execute(&sql) {
                Ok(_) => break true,
                Err(e) if e.code() == 1213 || e.code() == 1205 => {
                    if in_window(Instant::now(), measure_from, deadline) {
                        if e.code() == 1213 {
                            deadlocks.fetch_add(1, Ordering::Relaxed);
                        } else {
                            waits.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if s.in_transaction() {
                        let _ = s.execute("ROLLBACK");
                    }
                    attempts += 1;
                    match next_retry(attempts, Instant::now(), deadline) {
                        Retry::Again => {}
                        Retry::GiveUp => break false,
                        Retry::Abort => panic!(
                            "{} thread {thread}: {attempts} consecutive lock errors",
                            w.name()
                        ),
                    }
                }
                Err(e) => panic!("{} thread {thread}: {e}", w.name()),
            }
        };
        n += 1;
        if committed && in_window(Instant::now(), measure_from, deadline) {
            done.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn run_cell(a: &Args, w: Workload, threads: usize, dir: &std::path::Path, frames: usize) -> Cell {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("create bench dir");
    let path = dir.join("bench.db");
    let opts = StorageOptions {
        frames,
        flush: a.flush,
        checkpoint_bytes: a.checkpoint_bytes,
    };
    let db = Database::open_with(&path, opts).expect("open database");
    setup(&db, w, threads, a.rows).expect("setup");
    let (done, waits, deadlocks) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let start = Instant::now();
    let measure_from = start + Duration::from_secs(a.warmup);
    let deadline = measure_from + Duration::from_secs(a.secs);
    std::thread::scope(|sc| {
        for i in 0..threads {
            let s = db.session();
            let (d, wt, dl) = (&done, &waits, &deadlocks);
            sc.spawn(move || worker(s, w, i, a.rows, deadline, measure_from, (d, wt, dl)));
        }
    });
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
    Cell {
        tps: done.load(Ordering::Relaxed) as f64 / a.secs.max(1) as f64,
        lock_waits: waits.load(Ordering::Relaxed),
        deadlocks: deadlocks.load(Ordering::Relaxed),
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("compare") {
        std::process::exit(compare::main(&argv[1..]));
    }
    let a = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rustql-bench: {e}");
            std::process::exit(2);
        }
    };
    let frames = a.frames.unwrap_or_else(|| default_frames(a.rows));
    let root = a.dir.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("rustql-bench-{}", std::process::id()))
    });
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "cores: {cores} | flush: {:?} | frames: {frames} | rows: {} | secs: {} (warmup {}) | commit: {}",
        a.flush,
        a.rows,
        a.secs,
        a.warmup,
        git_head()
    );
    println!("command: rustql-bench {}", argv.join(" "));
    println!(
        "each cell: median of {} run(s); counts are summed over the measured windows\n",
        a.repeat
    );
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    for &w in &a.workloads {
        let mut cells = Vec::new();
        for &t in &a.threads {
            let runs: Vec<Cell> = (0..a.repeat)
                .map(|_| run_cell(&a, w, t, &root.join(w.name()), frames))
                .collect();
            let c = Cell {
                tps: median(runs.iter().map(|r| r.tps).collect()),
                lock_waits: runs.iter().map(|r| r.lock_waits).sum(),
                deadlocks: runs.iter().map(|r| r.deadlocks).sum(),
            };
            eprintln!("{} x{t}: {:.0} tps", w.name(), c.tps);
            notes.push(format!(
                "- {} @ {t} threads: lock waits (1205) {}, deadlock retries (1213) {}",
                w.name(),
                c.lock_waits,
                c.deadlocks
            ));
            cells.push(c);
        }
        rows.push((w, cells));
    }
    println!("{}\n", notes.join("\n"));
    println!("transactions per second\n");
    print!("{}", render_table(&a.threads, &rows));
    let _ = std::fs::remove_dir(&root);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn deadline_cuts_off_retries_and_counting() {
        let t0 = Instant::now();
        let (from, end) = (t0 + Duration::from_secs(1), t0 + Duration::from_secs(6));
        assert!(!in_window(t0, from, end));
        assert!(in_window(from, from, end));
        assert!(in_window(end, from, end));
        assert!(!in_window(end + Duration::from_millis(1), from, end));
        assert_eq!(next_retry(1, t0, end), Retry::Again);
        assert_eq!(next_retry(1, end, end), Retry::GiveUp);
        assert_eq!(next_retry(MAX_RETRIES, t0, end), Retry::Abort);
        assert_eq!(next_retry(MAX_RETRIES, end, end), Retry::GiveUp);
    }

    #[test]
    fn median_of_runs() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 2.0, 10.0]), 3.0);
        assert_eq!(median(vec![7.0]), 7.0);
        assert_eq!(parse_args(&args("--repeat 3")).unwrap().repeat, 3);
        assert_eq!(parse_args(&[]).unwrap().repeat, 1);
    }

    #[test]
    fn parse_args_defaults() {
        let a = parse_args(&[]).unwrap();
        assert_eq!(a.threads, vec![1, 2, 4, 8]);
        assert_eq!(a.secs, 5);
        assert_eq!(a.flush, FlushPolicy::Sync);
        assert_eq!(a.rows, 100_000);
        assert_eq!(a.workloads, ALL_WORKLOADS.to_vec());
    }

    #[test]
    fn parse_args_flags() {
        let a = parse_args(&args("--threads 2,4 --nosync --secs 1")).unwrap();
        assert_eq!(a.threads, vec![2, 4]);
        assert_eq!(a.flush, FlushPolicy::NoSync);
        assert_eq!(a.secs, 1);
        assert!(parse_args(&args("--bogus 1")).is_err());
    }

    #[test]
    fn xorshift_is_deterministic_per_seed() {
        let mut a = XorShift::new(7);
        let mut b = XorShift::new(7);
        let mut c = XorShift::new(8);
        let (xa, xb): (Vec<_>, Vec<_>) = (0..5).map(|_| (a.next(), b.next())).unzip();
        assert_eq!(xa, xb);
        let xc: Vec<_> = (0..5).map(|_| c.next()).collect();
        assert_ne!(xa, xc);
    }

    #[test]
    fn table_renders_markdown() {
        let cell = Cell {
            tps: 12.4,
            ..Cell::default()
        };
        let rows: Vec<_> = ALL_WORKLOADS.iter().map(|&w| (w, vec![cell; 4])).collect();
        let t = render_table(&[1, 2, 4, 8], &rows);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines.len(), 2 + 4);
        assert_eq!(lines[0], "| workload | 1 | 2 | 4 | 8 |");
        assert_eq!(lines[2].matches('|').count(), 6);
        assert!(lines[2].starts_with("| insert-one | 12 |"));
    }
}
