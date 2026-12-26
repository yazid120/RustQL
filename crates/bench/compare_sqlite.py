#!/usr/bin/env python3
"""SQLite runner for `rustql-bench compare`.

    python3 crates/bench/compare_sqlite.py DIR --repeat R --out sqlite.tsv

Loads DIR/schema.sql and DIR/data.sql into a fresh temporary database, runs
DIR/analyze-sqlite.sql, then times each query of DIR/queries.sql (one untimed
warm-up, then the median of R runs) and writes one TSV line per query:
Q<n> <median_ms> <rows> <checksum> <plan>, the same format as
`rustql-bench compare run`. Standard library only.
"""

import argparse
import os
import sqlite3
import statistics
import sys
import tempfile
import time

MASK64 = (1 << 64) - 1


def fnv1a64(data):
    """64-bit FNV-1a, as in crates/bench/src/compare/mod.rs."""
    h = 0xCBF29CE484222325
    for b in data:
        h = ((h ^ b) * 0x100000001B3) & MASK64
    return h


def render(value):
    """A value as the MySQL text protocol renders it; NULL as \\N."""
    if value is None:
        return "\\N"
    if isinstance(value, float):
        # The queries return no doubles; render an integral one as an integer.
        return str(int(value)) if value.is_integer() else repr(value)
    return str(value)


def checksum(rows):
    """Wrapping sum over rows of fnv1a64(values joined by tabs): order-free."""
    total = 0
    for row in rows:
        text = "\t".join(render(v) for v in row)
        total = (total + fnv1a64(text.encode("utf-8"))) & MASK64
    return total


def statements(path):
    """One statement per line; blank and -- lines skipped, trailing ; dropped."""
    out = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line and not line.startswith("--"):
                out.append(line.rstrip(";").rstrip())
    return out


def queries(path):
    """(id, sql) pairs from queries.sql (each query preceded by -- Q<n> <name>)."""
    out, pending = [], None
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            if line.startswith("--"):
                pending = line[2:].split()[0]
            else:
                if pending is None:
                    sys.exit(f"query without a header: {line}")
                out.append((pending, line.rstrip(";").rstrip()))
                pending = None
    return out


def plan_text(con, sql):
    """EXPLAIN QUERY PLAN details joined by ' | '."""
    rows = con.execute("EXPLAIN QUERY PLAN " + sql).fetchall()
    return " | ".join(str(r[-1]).replace("\t", " ") for r in rows)


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("dir")
    p.add_argument("--repeat", type=int, required=True)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    if a.repeat < 1:
        sys.exit("--repeat needs a positive count")

    with tempfile.TemporaryDirectory(prefix="rustql-compare-sqlite-") as tmp:
        con = sqlite3.connect(os.path.join(tmp, "bench.db"), isolation_level=None)
        try:
            start = time.perf_counter()
            con.execute("BEGIN")
            n = 0
            for name in ("schema.sql", "data.sql"):
                for s in statements(os.path.join(a.dir, name)):
                    con.execute(s)
                    n += 1
            con.execute("COMMIT")
            print(f"sqlite: loaded ({n} statements, {time.perf_counter() - start:.1f} s)",
                  file=sys.stderr)
            for s in statements(os.path.join(a.dir, "analyze-sqlite.sql")):
                con.execute(s)

            lines = []
            for qid, sql in queries(os.path.join(a.dir, "queries.sql")):
                plan = plan_text(con, sql)
                warm = con.execute(sql).fetchall()
                times = []
                for _ in range(a.repeat):
                    t0 = time.perf_counter()
                    con.execute(sql).fetchall()
                    times.append((time.perf_counter() - t0) * 1000.0)
                ms = statistics.median(times)
                print(f"sqlite: {qid} {ms:.3f} ms, {len(warm)} rows", file=sys.stderr)
                lines.append(f"{qid}\t{ms:.3f}\t{len(warm)}\t{checksum(warm):016x}\t{plan}\n")
        finally:
            con.close()

    with open(a.out, "w", encoding="utf-8", newline="\n") as f:
        f.writelines(lines)


if __name__ == "__main__":
    main()
