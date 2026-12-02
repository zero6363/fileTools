#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""把 hashscan_bench.py 的 raw.csv 汇总成 summary.json，并算数据库摘要。

用法：
    python bench/hashscan_summary.py --raw bench/results/hashscan/r2/raw.csv \
        --corpus bench/results/hashscan/corpus.json \
        --rust-db bench/results/hashscan/r2/db/rust_r2_fresh.db \
        --py-db bench/results/hashscan/r2/db/python_r2_fresh.db \
        --out bench/results/hashscan/r2/summary.json
"""

import argparse
import csv
import hashlib
import json
import os
import sqlite3
import statistics


def read_rows(path):
    with open(path, encoding="utf-8", newline="") as handle:
        return list(csv.DictReader(handle))


def logical_digest(path):
    """按 rel_path 排序，对 7 个业务字段做长度前缀编码后 SHA-256。"""
    conn = sqlite3.connect(path)
    try:
        digest = hashlib.sha256()
        sql = ("SELECT rel_path, sha256, file_size, mtime, last_hash_time, status, note"
               " FROM file_records ORDER BY rel_path COLLATE NOCASE, rel_path")
        for row in conn.execute(sql):
            for value in row:
                if value is None:
                    digest.update(b"\xff")
                else:
                    encoded = str(value).encode("utf-8")
                    digest.update(len(encoded).to_bytes(8, "little"))
                    digest.update(encoded)
            digest.update(b"\x00")
        return digest.hexdigest()
    finally:
        conn.close()


def file_digest(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def aggregate(rows, files, corpus_mb):
    result = {}
    for scenario in ("fresh", "rescan", "precheck"):
        result[scenario] = {}
        for impl in ("python", "rust"):
            group = [row for row in rows
                     if row["scenario"] == scenario and row["impl"] == impl]
            wall = [float(row["wall_ms"]) for row in group]
            cpu = [float(row["cpu_ms"]) for row in group]
            peak = [float(row["peak_mb"]) for row in group]
            read = [float(row["read_mb"]) for row in group]
            write = [float(row["write_mb"]) for row in group]
            median = statistics.median(wall)
            result[scenario][impl] = {
                "n": len(group),
                "wall_median": round(median, 1),
                "wall_min": round(min(wall), 1),
                "wall_max": round(max(wall), 1),
                "cpu_median": round(statistics.median(cpu), 1),
                "peak_max": round(max(peak), 1),
                "read_median": round(statistics.median(read), 1),
                "write_median": round(statistics.median(write), 1),
                "files_per_s": round(files / (median / 1000.0), 1),
                "mb_per_s": round(corpus_mb / (median / 1000.0), 1),
                "ms_per_10k": round(median / (files / 10000.0), 1),
            }
        py = result[scenario]["python"]["wall_median"]
        rust = result[scenario]["rust"]["wall_median"]
        result[scenario]["ratio_rust_over_python"] = round(rust / py, 4)
        result[scenario]["speedup_rust"] = round(py / rust, 4)
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--raw", required=True)
    parser.add_argument("--corpus", default="")
    parser.add_argument("--rust-db", default="")
    parser.add_argument("--py-db", default="")
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    rows = read_rows(args.raw)
    corpus_mb = 823.4
    files = 100000
    if args.corpus and os.path.isfile(args.corpus):
        corpus = json.load(open(args.corpus, encoding="utf-8"))
        corpus_mb = corpus["bytes"] / 1048576.0
        files = corpus["files"]

    summary = {
        "files": files,
        "corpus_mb": round(corpus_mb, 1),
        **aggregate(rows, files, corpus_mb),
    }
    if args.rust_db and os.path.isfile(args.rust_db):
        summary["rust_db"] = {
            "size_bytes": os.path.getsize(args.rust_db),
            "physical_sha256": file_digest(args.rust_db),
            "logical_sha256": logical_digest(args.rust_db),
        }
    if args.py_db and os.path.isfile(args.py_db):
        summary["python_db"] = {
            "size_bytes": os.path.getsize(args.py_db),
            "physical_sha256": file_digest(args.py_db),
            "logical_sha256": logical_digest(args.py_db),
        }
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(summary, handle, ensure_ascii=False, indent=2)

    for scenario in ("fresh", "rescan", "precheck"):
        py = summary[scenario]["python"]
        rust = summary[scenario]["rust"]
        print("%-8s Py %8.1f ms  Rust %8.1f ms  Rust/Py %.3fx  Rust %s files/s"
              % (scenario, py["wall_median"], rust["wall_median"],
                 summary[scenario]["ratio_rust_over_python"], rust["files_per_s"]))
    if "rust_db" in summary:
        print("logical same:", summary["rust_db"]["logical_sha256"] == summary["python_db"]["logical_sha256"])
        print("rust db:", summary["rust_db"])
        print("python db:", summary["python_db"])


if __name__ == "__main__":
    main()
