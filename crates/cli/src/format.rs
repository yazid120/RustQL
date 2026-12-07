//! Output formatting in the style of the mysql client.

use rustql_engine::{QueryResult, Value};

fn right_aligned(v: &Value) -> bool {
    matches!(v, Value::Int(_) | Value::Double(_))
}

/// Keeps a cell on one line, as the mysql client does.
fn escape_cell(text: &str) -> String {
    text.replace('\n', "\\n").replace('\t', "\\t")
}

/// Renders a result set as a bordered box table (no trailing newline).
pub fn render_table(columns: &[String], rows: &[Vec<Value>]) -> String {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|v| escape_cell(&v.to_string())).collect())
        .collect();
    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in &cells {
        for (i, cell) in row.iter().enumerate() {
            let w = cell.chars().count();
            match widths.get_mut(i) {
                Some(slot) => *slot = (*slot).max(w),
                None => widths.push(w),
            }
        }
    }
    let mut border = String::from("+");
    for w in &widths {
        border.push_str(&"-".repeat(w + 2));
        border.push('+');
    }
    let pad = |text: &str, i: usize, right: bool| -> String {
        let fill = widths
            .get(i)
            .copied()
            .unwrap_or(0)
            .saturating_sub(text.chars().count());
        if right {
            format!(" {}{} |", " ".repeat(fill), text)
        } else {
            format!(" {}{} |", text, " ".repeat(fill))
        }
    };
    let mut lines: Vec<String> = vec![border.clone()];
    let mut header = String::from("|");
    for (i, c) in columns.iter().enumerate() {
        header.push_str(&pad(c, i, false));
    }
    lines.push(header);
    lines.push(border.clone());
    for (row, values) in cells.iter().zip(rows) {
        let mut line = String::from("|");
        for (i, cell) in row.iter().enumerate() {
            let right = values.get(i).is_some_and(right_aligned);
            line.push_str(&pad(cell, i, right));
        }
        lines.push(line);
    }
    if !rows.is_empty() {
        lines.push(border);
    }
    lines.join("\n")
}

/// The summary line printed after a result, e.g. `1 row in set (0.00 sec)`.
pub fn status_line(result: &QueryResult, secs: f64) -> String {
    match result {
        QueryResult::Rows { rows, .. } => match rows.len() {
            0 => format!("Empty set ({secs:.2} sec)"),
            1 => format!("1 row in set ({secs:.2} sec)"),
            n => format!("{n} rows in set ({secs:.2} sec)"),
        },
        QueryResult::Affected { rows } => {
            let noun = if *rows == 1 { "row" } else { "rows" };
            format!("Query OK, {rows} {noun} affected ({secs:.2} sec)")
        }
    }
}

/// The full output for one result: table (only when it has rows) plus the
/// status line, without a trailing newline.
pub fn render_result(result: &QueryResult, secs: f64) -> String {
    match result {
        QueryResult::Rows { columns, rows } if !rows.is_empty() => {
            format!(
                "{}
{}",
                render_table(columns, rows),
                status_line(result, secs)
            )
        }
        _ => status_line(result, secs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_alignment() {
        let cols = vec!["id".to_string(), "name".to_string()];
        let rows = vec![
            vec![Value::Int(1), Value::Text("alice".into())],
            vec![Value::Int(100), Value::Null],
        ];
        let expected = "\
+-----+-------+
| id  | name  |
+-----+-------+
|   1 | alice |
| 100 | NULL  |
+-----+-------+";
        assert_eq!(render_table(&cols, &rows), expected);
    }

    #[test]
    fn status_lines() {
        let rows = |n: usize| QueryResult::Rows {
            columns: vec!["a".into()],
            rows: vec![vec![Value::Int(1)]; n],
        };
        assert_eq!(status_line(&rows(0), 0.0), "Empty set (0.00 sec)");
        assert_eq!(status_line(&rows(1), 0.004), "1 row in set (0.00 sec)");
        assert_eq!(status_line(&rows(2), 0.014), "2 rows in set (0.01 sec)");
        let aff = |n| QueryResult::Affected { rows: n };
        assert_eq!(
            status_line(&aff(1), 0.0),
            "Query OK, 1 row affected (0.00 sec)"
        );
        assert_eq!(
            status_line(&aff(2), 0.0),
            "Query OK, 2 rows affected (0.00 sec)"
        );
        assert_eq!(
            status_line(&aff(0), 0.0),
            "Query OK, 0 rows affected (0.00 sec)"
        );
    }

    #[test]
    fn render_result_forms() {
        let cols = vec!["a".to_string()];
        let empty = QueryResult::Rows {
            columns: cols.clone(),
            rows: vec![],
        };
        assert_eq!(render_result(&empty, 0.0), "Empty set (0.00 sec)");
        let one = QueryResult::Rows {
            columns: cols,
            rows: vec![vec![Value::Int(7)]],
        };
        assert_eq!(
            render_result(&one, 0.0),
            "+---+
| a |
+---+
| 7 |
+---+
1 row in set (0.00 sec)"
        );
        assert_eq!(
            render_result(&QueryResult::Affected { rows: 2 }, 0.0),
            "Query OK, 2 rows affected (0.00 sec)"
        );
    }

    #[test]
    fn render_escapes_newline_and_tab() {
        let cols = vec!["t".to_string()];
        let rows = vec![vec![Value::Text("a\nb\tc".into())]];
        let expected = "+---------+\n| t       |\n+---------+\n| a\\nb\\tc |\n+---------+";
        assert_eq!(render_table(&cols, &rows), expected);
    }
}
