//! `compare report`: reads run TSVs, checks every engine returned the first
//! file's rows, prints Markdown tables of timings and plans.

/// One TSV line: `Q<n>\t<median_ms>\t<rows>\t<checksum>\t<plan>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub query: String,
    pub median_ms: f64,
    pub rows: u64,
    pub checksum: String,
    pub plan: String,
}

impl Line {
    /// The TSV form (without the newline); the plan's tabs and newlines are
    /// already gone (see `mod::plan_text`).
    pub fn to_tsv(&self) -> String {
        format!(
            "{}\t{:.3}\t{}\t{}\t{}",
            self.query, self.median_ms, self.rows, self.checksum, self.plan
        )
    }
}

/// Parses a run TSV.
pub fn parse_tsv(text: &str) -> Result<Vec<Line>, String> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            let f: Vec<&str> = l.splitn(5, '\t').collect();
            let bad = |what: &str| format!("line {}: {what}: '{l}'", i + 1);
            if f.len() != 5 {
                return Err(bad("expected 5 tab-separated fields"));
            }
            Ok(Line {
                query: f[0].to_string(),
                median_ms: f[1].parse().map_err(|_| bad("bad median"))?,
                rows: f[2].parse().map_err(|_| bad("bad row count"))?,
                checksum: f[3].to_string(),
                plan: f[4].to_string(),
            })
        })
        .collect()
}

/// An engine's results: (label, lines).
pub type Run = (String, Vec<Line>);

/// Every run must have the first run's queries with the same row count and
/// checksum; the error names each differing query and engine.
pub fn check(runs: &[Run]) -> Result<(), String> {
    let Some((first_label, first)) = runs.first() else {
        return Ok(());
    };
    let mut problems = Vec::new();
    for (label, lines) in &runs[1..] {
        for want in first {
            match lines.iter().find(|l| l.query == want.query) {
                None => problems.push(format!("{}: {label} has no result", want.query)),
                Some(got) if got.rows != want.rows || got.checksum != want.checksum => {
                    problems.push(format!(
                        "{}: {label} returned {} rows (checksum {}), {first_label} {} rows (checksum {})",
                        want.query, got.rows, got.checksum, want.rows, want.checksum
                    ))
                }
                Some(_) => {}
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// The Markdown report: median ms per query per engine, then each engine's plans.
pub fn render(runs: &[Run]) -> String {
    let mut out = String::from("## Median ms per query\n\n| query |");
    for (label, _) in runs {
        out.push_str(&format!(" {label} |"));
    }
    out.push_str("\n|---|");
    out.push_str(&"---:|".repeat(runs.len()));
    out.push('\n');
    let queries: Vec<&str> = runs
        .first()
        .map(|(_, lines)| lines.iter().map(|l| l.query.as_str()).collect())
        .unwrap_or_default();
    for q in &queries {
        out.push_str(&format!("| {q} |"));
        for (_, lines) in runs {
            match lines.iter().find(|l| l.query == *q) {
                Some(l) => out.push_str(&format!(" {:.3} |", l.median_ms)),
                None => out.push_str(" - |"),
            }
        }
        out.push('\n');
    }
    out.push_str("\n## Rows per query\n\n| query | rows | checksum |\n|---|---:|---|\n");
    if let Some((_, lines)) = runs.first() {
        for l in lines {
            out.push_str(&format!("| {} | {} | {} |\n", l.query, l.rows, l.checksum));
        }
    }
    for (label, lines) in runs {
        out.push_str(&format!("\n## Plans: {label}\n"));
        for l in lines {
            out.push_str(&format!("\n{}\n\n```\n", l.query));
            for step in l.plan.split(" | ") {
                out.push_str(step);
                out.push('\n');
            }
            out.push_str("```\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "Q1\t1.500\t1\t00000000000000aa\t-> Aggregate | -> Table scan on t\n\
                     Q2\t2.000\t3\t00000000000000bb\tSCAN orders\n";

    #[test]
    fn tsv_round_trips() {
        let lines = parse_tsv(A).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].query, "Q1");
        assert_eq!(lines[0].median_ms, 1.5);
        assert_eq!(lines[1].rows, 3);
        assert_eq!(lines[0].plan, "-> Aggregate | -> Table scan on t");
        let back: String = lines.iter().map(|l| l.to_tsv() + "\n").collect();
        assert_eq!(back, A);
        assert!(parse_tsv("Q1\t1.0\tx\tff\tplan\n").is_err());
    }

    #[test]
    fn report_flags_mismatch() {
        let a = parse_tsv(A).unwrap();
        let b = parse_tsv(&A.replace("00000000000000bb", "00000000000000bc")).unwrap();
        let runs = vec![("rustql".to_string(), a.clone()), ("mysql".to_string(), b)];
        let err = check(&runs).unwrap_err();
        assert!(err.contains("Q2") && err.contains("mysql"), "{err}");
        assert!(!err.contains("Q1"), "{err}");
        let same = vec![("rustql".to_string(), a.clone()), ("sqlite".to_string(), a)];
        assert_eq!(check(&same), Ok(()));
    }

    #[test]
    fn report_flags_missing_query() {
        let a = parse_tsv(A).unwrap();
        let b = vec![a[0].clone()];
        let err = check(&[("x".to_string(), a), ("y".to_string(), b)]).unwrap_err();
        assert!(err.contains("Q2") && err.contains("y"), "{err}");
    }

    #[test]
    fn render_tables() {
        let a = parse_tsv(A).unwrap();
        let runs = vec![("rustql".to_string(), a.clone()), ("sqlite".to_string(), a)];
        let md = render(&runs);
        assert!(md.contains("| query | rustql | sqlite |"), "{md}");
        assert!(md.contains("| Q1 | 1.500 | 1.500 |"), "{md}");
        assert!(md.contains("## Plans: sqlite"), "{md}");
        assert!(
            md.contains("```\n-> Aggregate\n-> Table scan on t\n```"),
            "{md}"
        );
    }
}
