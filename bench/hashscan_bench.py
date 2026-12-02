#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Rust 版 vs Python 版：大量小文件「不算哈希」扫描基准。

只测「快速建档 / 快速预检」两条不算哈希的路径：
  * fresh     首次快速建档（空库 → 写 file_records）
  * rescan    无变更复扫（已有库 → 全量比对，不改记录）
  * precheck  快速预检（只读，不写库）

测量用 Win32 Job 对象：墙钟、CPU（含内核）、峰值内存、读写字节。
stdout 统一接到 NUL，避免 Rust CLI 的逐文件日志把磁盘写爆（Python CLI 本来就不打日志）。

用法：
    python bench/hashscan_bench.py gen --top 50 --sub 20 --per 100
    python bench/hashscan_bench.py run --reps 3
    python bench/hashscan_bench.py compare
    python bench/hashscan_bench.py clean
"""

import argparse
import csv
import ctypes
import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from ctypes import wintypes as w

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
sys.path.insert(0, HERE)
import bench  # noqa: E402  （复用它的 Win32 结构体与常量）

BASE = os.environ.get("FT_HASHBENCH_HOME", r"F:\_ft_hashbench")
CORPUS = os.path.join(BASE, "corpus")
DBS = os.path.join(BASE, "dbs")
OUT = os.path.join(HERE, "results", "hashscan")

PYTHON = r"C:\Users\Admin\AppData\Local\Programs\Python\Python315\python.exe"
PY_CLI = os.path.join(HERE, "py_cli.py")
RUST_EXE = os.path.join(REPO, "rust", "target", "release", "ft-app.exe")

kernel32 = bench.kernel32


# ============================================================ 测量
def measure_quiet(command, cwd, timeout=1800.0):
    """启动进程，stdout/stderr 接 NUL，返回墙钟 / CPU / 峰值内存 / IO。"""
    cmdline = subprocess.list2cmdline(command)

    sa = bench.SECURITY_ATTRIBUTES()
    sa.nLength = ctypes.sizeof(sa)
    sa.bInheritHandle = True
    handle_out = kernel32.CreateFileW(
        "NUL", bench.GENERIC_WRITE,
        bench.FILE_SHARE_READ | bench.FILE_SHARE_WRITE,
        ctypes.byref(sa), bench.CREATE_ALWAYS, bench.FILE_ATTRIBUTE_NORMAL, None,
    )
    if not handle_out or handle_out == w.HANDLE(-1).value:
        raise OSError(ctypes.get_last_error(), "打开 NUL 失败")

    si = bench.STARTUPINFO()
    si.cb = ctypes.sizeof(si)
    si.dwFlags = bench.STARTF_USESTDHANDLES
    si.hStdOutput = handle_out
    si.hStdError = handle_out
    si.hStdInput = kernel32.GetStdHandle(0xFFFFFFF6)

    pi = bench.PROCESS_INFORMATION()
    flags = bench.CREATE_SUSPENDED | bench.CREATE_NO_WINDOW
    ok = kernel32.CreateProcessW(
        None, ctypes.create_unicode_buffer(cmdline), None, None,
        True, flags, None, cwd, ctypes.byref(si), ctypes.byref(pi),
    )
    if not ok:
        kernel32.CloseHandle(handle_out)
        raise OSError(ctypes.get_last_error(), "CreateProcess 失败: %s" % cmdline)

    job = kernel32.CreateJobObjectW(None, None)
    if job:
        limit = bench.JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        limit.BasicLimitInformation.LimitFlags = bench.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        kernel32.SetInformationJobObject(
            job, bench.JobObjectExtendedLimitInformation,
            ctypes.byref(limit), ctypes.sizeof(limit),
        )
        kernel32.AssignProcessToJobObject(job, pi.hProcess)

    started = time.perf_counter()
    kernel32.ResumeThread(pi.hThread)
    rc = kernel32.WaitForSingleObject(pi.hProcess, int(timeout * 1000))
    timed_out = rc == bench.WAIT_TIMEOUT
    if timed_out:
        kernel32.TerminateProcess(pi.hProcess, 9)
        kernel32.WaitForSingleObject(pi.hProcess, 5000)
    elapsed_ms = (time.perf_counter() - started) * 1000.0

    exit_code = w.DWORD()
    kernel32.GetExitCodeProcess(pi.hProcess, ctypes.byref(exit_code))

    cpu_ms = peak_mb = read_mb = write_mb = 0.0
    if job:
        acct = bench.JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION()
        if kernel32.QueryInformationJobObject(
                job, bench.JobObjectBasicAndIoAccountingInformation,
                ctypes.byref(acct), ctypes.sizeof(acct), None):
            cpu_ms = (acct.BasicInfo.TotalUserTime + acct.BasicInfo.TotalKernelTime) / 10000.0
            read_mb = acct.IoInfo.ReadTransferCount / 1048576.0
            write_mb = acct.IoInfo.WriteTransferCount / 1048576.0
        ext = bench.JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        if kernel32.QueryInformationJobObject(
                job, bench.JobObjectExtendedLimitInformation,
                ctypes.byref(ext), ctypes.sizeof(ext), None):
            peak_mb = ext.PeakJobMemoryUsed / 1048576.0

    kernel32.CloseHandle(pi.hThread)
    kernel32.CloseHandle(pi.hProcess)
    if job:
        kernel32.CloseHandle(job)
    kernel32.CloseHandle(handle_out)

    return {
        "wall_ms": round(elapsed_ms, 1),
        "cpu_ms": round(cpu_ms, 1),
        "peak_mb": round(peak_mb, 1),
        "read_mb": round(read_mb, 1),
        "write_mb": round(write_mb, 1),
        "exit_code": exit_code.value,
        "timeout": int(timed_out),
    }


# ============================================================ 语料
def _make_one(task):
    directory, index, buf = task
    size = 1024 + (index * 2654435761) % 15360
    path = os.path.join(directory, "f%03d.bin" % index)
    with open(path, "wb") as handle:
        handle.write(buf[:size])


def cmd_gen(args):
    if os.path.isdir(BASE):
        shutil.rmtree(BASE)
    os.makedirs(CORPUS, exist_ok=True)
    dirs = []
    for top in range(args.top):
        for sub in range(args.sub):
            directory = os.path.join(CORPUS, "part%03d" % top, "sub%02d" % sub)
            os.makedirs(directory, exist_ok=True)
            dirs.append(directory)

    buf = bytes(range(256)) * 64  # 16 KB
    tasks = [(directory, index, buf) for directory in dirs for index in range(args.per)]
    started = time.perf_counter()
    with ThreadPoolExecutor(max_workers=12) as pool:
        list(pool.map(_make_one, tasks))
    elapsed = time.perf_counter() - started

    files = 0
    total_bytes = 0
    for directory in dirs:
        with os.scandir(directory) as entries:
            for entry in entries:
                files += 1
                total_bytes += entry.stat().st_size

    info = {
        "root": CORPUS,
        "files": files,
        "bytes": total_bytes,
        "dirs": len(dirs),
        "top": args.top,
        "sub": args.sub,
        "per": args.per,
        "size_min": 1024,
        "size_max": 15360,
        "created_seconds": round(elapsed, 2),
        "created_at": time.strftime("%Y-%m-%d %H:%M:%S"),
    }
    with open(os.path.join(OUT, "corpus.json"), "w", encoding="utf-8") as handle:
        json.dump(info, handle, ensure_ascii=False, indent=2)
    print("[gen] %s 个文件 / %s 个目录 / %.1f MB，用时 %.1f s"
          % (files, len(dirs), total_bytes / 1048576.0, elapsed))


# ============================================================ 运行
def remove_db(path):
    for suffix in ("", "-wal", "-shm", "-journal"):
        target = path + suffix
        if os.path.exists(target):
            os.remove(target)


def db_stats(path):
    if not os.path.isfile(path):
        return {}
    conn = sqlite3.connect(path)
    try:
        result = {
            "db_size_mb": round(os.path.getsize(path) / 1048576.0, 2),
            "records": conn.execute("SELECT COUNT(*) FROM file_records").fetchone()[0],
            "nohash": conn.execute(
                "SELECT COUNT(*) FROM file_records WHERE sha256 IS NULL OR sha256=''"
            ).fetchone()[0],
        }
        row = conn.execute(
            "SELECT op, status, total, processed, added, updated, removed, failed"
            " FROM scan_history ORDER BY id DESC LIMIT 1"
        ).fetchone()
        if row:
            for key, value in zip(
                    ("hist_op", "hist_status", "hist_total", "hist_processed",
                     "hist_added", "hist_updated", "hist_removed", "hist_failed"), row):
                result[key] = value
        return result
    finally:
        conn.close()


def copy_db(src, dst):
    """用 SQLite backup API 复制，自动把 WAL 里已提交的内容带上。"""
    if os.path.exists(dst):
        os.remove(dst)
    source = sqlite3.connect("file:%s?mode=ro" % src.replace("\\", "/"), uri=True)
    target = sqlite3.connect(dst)
    try:
        source.backup(target)
    finally:
        target.close()
        source.close()


def build_command(impl, mode_index, db_path):
    if impl == "python":
        return [
            PYTHON, PY_CLI, "--page", "21", "--src", CORPUS,
            "--out", db_path, "--select", str(mode_index), "--check1",
        ]
    return [
        RUST_EXE, "--cli", "21", "--src", CORPUS,
        "--out", db_path, "--select", str(mode_index), "--check1", "--quiet",
    ]


def run_scenario(impl, scenario, rep, db_path):
    mode_index = 0 if scenario in ("fresh", "rescan") else 1
    command = build_command(impl, mode_index, db_path)
    result = None
    stats = {}
    for attempt in (1, 2):
        if scenario == "fresh":
            remove_db(db_path)
        result = measure_quiet(command, HERE)
        stats = db_stats(db_path)
        if result["exit_code"] == 0 and stats:
            break
        print("  [warn] %s %s rep%d 第 %d 次失败：exit=%s timeout=%s，重试"
              % (impl, scenario, rep, attempt, result["exit_code"], result["timeout"]),
              flush=True)
        time.sleep(1.0)
    else:
        raise SystemExit("%s %s 失败：exit=%s timeout=%s db=%s"
                         % (impl, scenario, result["exit_code"],
                            result["timeout"], stats))
    row = {
        "scenario": scenario,
        "impl": impl,
        "rep": rep,
        **result,
        **stats,
    }
    print("  %-6s %-8s rep%d  %8.1f ms  cpu %7.1f ms  peak %6.1f MB  rw %6.1f/%6.1f MB  rec=%s"
          % (impl, scenario, rep, result["wall_ms"], result["cpu_ms"],
             result["peak_mb"], result["read_mb"], result["write_mb"],
             stats.get("records")), flush=True)
    return row


def cmd_run(args):
    os.makedirs(DBS, exist_ok=True)
    os.makedirs(OUT, exist_ok=True)
    if not os.path.isdir(CORPUS):
        raise SystemExit("语料不存在，先跑 gen")
    if not os.path.isfile(RUST_EXE):
        raise SystemExit("Rust 二进制不存在：%s" % RUST_EXE)

    rows = []
    for rep in range(1, args.reps + 1):
        order = ["python", "rust"] if rep % 2 == 1 else ["rust", "python"]
        for impl in order:
            db_path = os.path.join(DBS, "%s.db" % impl)
            rows.append(run_scenario(impl, "fresh", rep, db_path))
            if rep == 1:
                copy_db(db_path, os.path.join(DBS, "%s_r1_fresh.db" % impl))
            rows.append(run_scenario(impl, "rescan", rep, db_path))
            rows.append(run_scenario(impl, "precheck", rep, db_path))

    path = os.path.join(OUT, "raw.csv")
    fields = [
        "scenario", "impl", "rep", "wall_ms", "cpu_ms", "peak_mb",
        "read_mb", "write_mb", "exit_code", "timeout", "records", "nohash",
        "db_size_mb", "hist_op", "hist_status", "hist_total", "hist_processed",
        "hist_added", "hist_updated", "hist_removed", "hist_failed",
    ]
    with open(path, "w", encoding="utf-8", newline="") as handle:
        writer = csv.DictWriter(handle, fieldnames=fields, extrasaction="ignore")
        writer.writeheader()
        for row in rows:
            writer.writerow(row)
    print("[run] 原始数据 → %s" % path)


# ============================================================ 对比数据库
def _norm_sql(value):
    return " ".join((value or "").split())


def _schema(path):
    conn = sqlite3.connect(path)
    try:
        return [
            (row[0], row[1], _norm_sql(row[2]))
            for row in conn.execute(
                "SELECT type, name, sql FROM sqlite_master"
                " WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name")
        ]
    finally:
        conn.close()


def _load_records(path):
    conn = sqlite3.connect(path)
    conn.row_factory = sqlite3.Row
    try:
        rows = {}
        for row in conn.execute(
                "SELECT rel_path, sha256, file_size, mtime, last_hash_time, status, note"
                " FROM file_records"):
            rows[row["rel_path"].lower()] = dict(row)
        return rows
    finally:
        conn.close()


def _pragma(path, name):
    conn = sqlite3.connect(path)
    try:
        return conn.execute("PRAGMA %s" % name).fetchone()[0]
    finally:
        conn.close()


def cmd_compare(args):
    rust_path = os.path.join(DBS, "rust_r1_fresh.db")
    py_path = os.path.join(DBS, "python_r1_fresh.db")
    # clean 之后 F: 上的库没了，退回 results 里保留的副本
    if not os.path.isfile(rust_path):
        rust_path = os.path.join(OUT, "db", "rust_r1_fresh.db")
    if not os.path.isfile(py_path):
        py_path = os.path.join(OUT, "db", "python_r1_fresh.db")
    for path in (rust_path, py_path):
        if not os.path.isfile(path):
            raise SystemExit("缺少数据库：%s（先跑 run，或保留 results/db 副本）" % path)

    rust_schema = _schema(rust_path)
    py_schema = _schema(py_path)
    rust_rows = _load_records(rust_path)
    py_rows = _load_records(py_path)

    only_rust = sorted(set(rust_rows) - set(py_rows))
    only_py = sorted(set(py_rows) - set(rust_rows))
    common = set(rust_rows) & set(py_rows)

    field_diffs = {"file_size": [], "sha256": [], "status": [], "note": [],
                   "last_hash_time": [], "mtime": []}
    max_mtime_delta = 0.0
    mtime_over_1e6 = 0
    for key in common:
        left, right = rust_rows[key], py_rows[key]
        for field in ("file_size", "sha256", "status", "note", "last_hash_time"):
            if left[field] != right[field]:
                if len(field_diffs[field]) < 10:
                    field_diffs[field].append(
                        (left["rel_path"], left[field], right[field]))
        delta = abs(float(left["mtime"] or 0) - float(right["mtime"] or 0))
        max_mtime_delta = max(max_mtime_delta, delta)
        if delta >= 1e-6:
            mtime_over_1e6 += 1
            if len(field_diffs["mtime"]) < 10:
                field_diffs["mtime"].append((left["rel_path"], left["mtime"], right["mtime"]))

    def history(path):
        conn = sqlite3.connect(path)
        conn.row_factory = sqlite3.Row
        try:
            row = conn.execute(
                "SELECT op, status, total, processed, added, updated, removed, failed, detail"
                " FROM scan_history ORDER BY id LIMIT 1").fetchone()
            return dict(row) if row else {}
        finally:
            conn.close()

    rust_hist = history(rust_path)
    py_hist = history(py_path)
    hist_keys = ("op", "status", "total", "processed", "added", "updated", "removed", "failed")
    hist_diffs = {key: (rust_hist.get(key), py_hist.get(key))
                  for key in hist_keys if rust_hist.get(key) != py_hist.get(key)}

    result = {
        "rust_db": rust_path,
        "py_db": py_path,
        "schema_identical": rust_schema == py_schema,
        "rust_schema": rust_schema,
        "py_schema": py_schema,
        "records": {"rust": len(rust_rows), "python": len(py_rows)},
        "only_rust": len(only_rust),
        "only_python": len(only_py),
        "only_rust_sample": only_rust[:10],
        "only_python_sample": only_py[:10],
        "field_diffs": {key: len(value) for key, value in field_diffs.items()},
        "field_diff_samples": field_diffs,
        "max_mtime_delta": max_mtime_delta,
        "mtime_over_1e6": mtime_over_1e6,
        "history": {"rust": rust_hist, "python": py_hist},
        "history_diff": hist_diffs,
        "db_size_mb": {
            "rust": round(os.path.getsize(rust_path) / 1048576.0, 2),
            "python": round(os.path.getsize(py_path) / 1048576.0, 2),
        },
        "page": {
            "rust": {name: _pragma(rust_path, name)
                     for name in ("page_size", "page_count", "freelist_count")},
            "python": {name: _pragma(py_path, name)
                       for name in ("page_size", "page_count", "freelist_count")},
        },
        "integrity": {
            "rust": _pragma(rust_path, "integrity_check"),
            "python": _pragma(py_path, "integrity_check"),
        },
    }
    result["consistent"] = bool(
        result["schema_identical"]
        and not only_rust and not only_py
        and all(count == 0 for count in result["field_diffs"].values())
        and not hist_diffs
        and result["integrity"]["rust"] == "ok"
        and result["integrity"]["python"] == "ok"
    )

    path = os.path.join(OUT, "compare.json")
    with open(path, "w", encoding="utf-8") as handle:
        json.dump(result, handle, ensure_ascii=False, indent=2)

    print("[compare] 结构%s｜记录 %d vs %d｜仅 Rust %d｜仅 Python %d｜"
          "字段差异 %s｜mtime 最大差 %.3g s｜历史差异 %s｜一致性=%s"
          % ("一致" if result["schema_identical"] else "不一致",
             len(rust_rows), len(py_rows), len(only_rust), len(only_py),
             result["field_diffs"], max_mtime_delta, hist_diffs,
             "一致" if result["consistent"] else "不一致"))
    print("[compare] 结果 → %s" % path)


# ============================================================ 清理
def _force_remove(func, path, _exc):
    try:
        os.chmod(path, 0o777)
        func(path)
    except OSError:
        pass


def cmd_clean(_args):
    freed = 0
    for path in (BASE, r"F:\_ft_scanprobe", r"F:\_ft_hashprobe"):
        if os.path.isdir(path):
            freed += sum(
                os.path.getsize(os.path.join(dp, name))
                for dp, _, files in os.walk(path) for name in files
                if os.path.exists(os.path.join(dp, name))
            )
            shutil.rmtree(path, onerror=_force_remove)
            print("[clean] 已删除 %s" % path)
    print("[clean] 清理约 %.1f MB 测试数据" % (freed / 1048576.0))


# ============================================================ 入口
def main(argv):
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="mode", required=True)

    gen = sub.add_parser("gen")
    gen.add_argument("--top", type=int, default=50)
    gen.add_argument("--sub", type=int, default=20)
    gen.add_argument("--per", type=int, default=100)

    run = sub.add_parser("run")
    run.add_argument("--reps", type=int, default=3)

    sub.add_parser("compare")
    sub.add_parser("clean")

    args = parser.parse_args(argv)
    os.makedirs(OUT, exist_ok=True)
    if args.mode == "gen":
        cmd_gen(args)
    elif args.mode == "run":
        cmd_run(args)
    elif args.mode == "compare":
        cmd_compare(args)
    elif args.mode == "clean":
        cmd_clean(args)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
