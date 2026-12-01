#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Python 版 vs Rust 版文件工具箱：文件处理能力基准。

测量方式（全部用 Win32 API，不依赖第三方库）：
  * 用 CreateProcessW 挂起启动，先塞进 Job 对象再放行 —— 进程一毫秒都不漏算
  * 墙钟：CreateProcess → 进程退出
  * CPU：Job 对象账本（用户 + 内核，含子进程）
  * 峰值内存：Job 对象 PeakJobMemoryUsed（提交峰值，含子进程）
  * 磁盘 IO：Job 对象账本里的 Read/WriteTransferCount
  * 启动：轮询 EnumWindows，等到「属于该 PID 的可见顶层窗口」出现为止

用法：
    python bench/bench.py gen                # 生成语料
    python bench/bench.py ops                # 跑处理场景
    python bench/bench.py startup            # 跑启动场景
    python bench/bench.py all
    python bench/bench.py ops --only group   # 只跑名字含 group 的场景
    python bench/bench.py ops --reps 5
"""

import argparse
import csv
import ctypes
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes as w

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
# 语料与工作区放系统临时盘（见 corpus.py 里的说明），结果仍写回项目目录
BASE = os.environ.get("FTBENCH_HOME") or os.path.join(tempfile.gettempdir(), "ftbench")
PRISTINE = os.path.join(BASE, "_pristine")
WORK = os.path.join(BASE, "_work")
RESULTS = os.path.join(HERE, "results")

PYTHON = r"C:\Users\Admin\AppData\Local\Programs\Python\Python315\python.exe"
PY_CLI = os.path.join(HERE, "py_cli.py")
PY_GUI = os.path.join(REPO, "文件工具箱.py")
PY_EXE = os.path.join(REPO, "文件工具箱.exe")
RUST_EXE = os.path.join(REPO, "rust", "dist", "FileToolbox-Rust", "FileToolbox-Rust.exe")

# ============================================================ Win32
kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
user32 = ctypes.WinDLL("user32", use_last_error=True)

CREATE_SUSPENDED = 0x00000004
CREATE_NO_WINDOW = 0x08000000
STARTF_USESTDHANDLES = 0x00000100
GENERIC_WRITE = 0x40000000
FILE_SHARE_READ = 0x00000001
FILE_SHARE_WRITE = 0x00000002
CREATE_ALWAYS = 2
FILE_ATTRIBUTE_NORMAL = 0x80
INFINITE = 0xFFFFFFFF
WAIT_TIMEOUT = 0x102
JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE = 0x2000
JOB_OBJECT_LIMIT_BREAKAWAY_OK = 0x0800
JobObjectExtendedLimitInformation = 9
JobObjectBasicAndIoAccountingInformation = 8

kernel32.CreateProcessW.argtypes = [
    w.LPCWSTR, w.LPWSTR, ctypes.c_void_p, ctypes.c_void_p, w.BOOL, w.DWORD,
    ctypes.c_void_p, w.LPCWSTR, ctypes.c_void_p, ctypes.c_void_p,
]
kernel32.CreateProcessW.restype = w.BOOL
kernel32.CreateJobObjectW.restype = w.HANDLE
kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, w.LPCWSTR]
kernel32.AssignProcessToJobObject.argtypes = [w.HANDLE, w.HANDLE]
kernel32.AssignProcessToJobObject.restype = w.BOOL
kernel32.QueryInformationJobObject.argtypes = [w.HANDLE, ctypes.c_int, ctypes.c_void_p, w.DWORD, ctypes.c_void_p]
kernel32.QueryInformationJobObject.restype = w.BOOL
kernel32.SetInformationJobObject.argtypes = [w.HANDLE, ctypes.c_int, ctypes.c_void_p, w.DWORD]
kernel32.SetInformationJobObject.restype = w.BOOL
kernel32.OpenProcess.argtypes = [w.DWORD, w.BOOL, w.DWORD]
kernel32.OpenProcess.restype = w.HANDLE
kernel32.TerminateProcess.argtypes = [w.HANDLE, w.UINT]
kernel32.CloseHandle.argtypes = [w.HANDLE]
kernel32.CreateFileW.restype = w.HANDLE
kernel32.CreateFileW.argtypes = [w.LPCWSTR, w.DWORD, w.DWORD, ctypes.c_void_p, w.DWORD, w.DWORD, w.HANDLE]
kernel32.GetStdHandle.argtypes = [w.DWORD]
kernel32.GetStdHandle.restype = w.HANDLE
kernel32.ResumeThread.argtypes = [w.HANDLE]
kernel32.ResumeThread.restype = w.DWORD
kernel32.WaitForSingleObject.argtypes = [w.HANDLE, w.DWORD]
kernel32.WaitForSingleObject.restype = w.DWORD
kernel32.GetExitCodeProcess.argtypes = [w.HANDLE, ctypes.POINTER(w.DWORD)]
kernel32.GetExitCodeProcess.restype = w.BOOL
user32.GetWindowThreadProcessId.argtypes = [w.HWND, ctypes.POINTER(w.DWORD)]
user32.IsWindowVisible.argtypes = [w.HWND]
user32.IsWindowVisible.restype = w.BOOL


class STARTUPINFO(ctypes.Structure):
    _fields_ = [
        ("cb", w.DWORD), ("lpReserved", w.LPWSTR), ("lpDesktop", w.LPWSTR),
        ("lpTitle", w.LPWSTR), ("dwX", w.DWORD), ("dwY", w.DWORD),
        ("dwXSize", w.DWORD), ("dwYSize", w.DWORD), ("dwXCountChars", w.DWORD),
        ("dwYCountChars", w.DWORD), ("dwFillAttribute", w.DWORD), ("dwFlags", w.DWORD),
        ("wShowWindow", w.WORD), ("cbReserved2", w.WORD),
        ("lpReserved2", ctypes.POINTER(ctypes.c_byte)),
        ("hStdInput", w.HANDLE), ("hStdOutput", w.HANDLE), ("hStdError", w.HANDLE),
    ]


class PROCESS_INFORMATION(ctypes.Structure):
    _fields_ = [("hProcess", w.HANDLE), ("hThread", w.HANDLE),
                ("dwProcessId", w.DWORD), ("dwThreadId", w.DWORD)]


class SECURITY_ATTRIBUTES(ctypes.Structure):
    _fields_ = [("nLength", w.DWORD), ("lpSecurityDescriptor", ctypes.c_void_p),
                ("bInheritHandle", w.BOOL)]


class IO_COUNTERS(ctypes.Structure):
    _fields_ = [(name, ctypes.c_ulonglong) for name in (
        "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
        "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]


class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64), ("LimitFlags", w.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t), ("ActiveProcessLimit", w.DWORD),
                ("Affinity", ctypes.c_size_t), ("PriorityClass", w.DWORD),
                ("SchedulingClass", w.DWORD)]


class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
    _fields_ = [("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
                ("IoInfo", IO_COUNTERS), ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t)]


class JOBOBJECT_BASIC_ACCOUNTING_INFORMATION(ctypes.Structure):
    _fields_ = [("TotalUserTime", ctypes.c_int64), ("TotalKernelTime", ctypes.c_int64),
                ("ThisPeriodTotalUserTime", ctypes.c_int64),
                ("ThisPeriodTotalKernelTime", ctypes.c_int64),
                ("TotalPageFaultCount", w.DWORD), ("TotalProcesses", w.DWORD),
                ("ActiveProcesses", w.DWORD), ("TotalTerminatedProcesses", w.DWORD)]


class JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION(ctypes.Structure):
    _fields_ = [("BasicInfo", JOBOBJECT_BASIC_ACCOUNTING_INFORMATION), ("IoInfo", IO_COUNTERS)]


def _visible_window_for_pid(pid):
    found = []

    @ctypes.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
    def callback(hwnd, _lparam):
        owner = w.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(hwnd):
            found.append(hwnd)
            return False
        return True

    user32.EnumWindows(callback, 0)
    return found[0] if found else None


TH32CS_SNAPPROCESS = 0x00000002


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [("dwSize", w.DWORD), ("cntUsage", w.DWORD), ("th32ProcessID", w.DWORD),
                ("th32DefaultHeapID", ctypes.c_size_t), ("th32ModuleID", w.DWORD),
                ("cntThreads", w.DWORD), ("th32ParentProcessID", w.DWORD),
                ("pcPriClassBase", ctypes.c_long), ("dwFlags", w.DWORD),
                ("szExeFile", w.WCHAR * 260)]


kernel32.CreateToolhelp32Snapshot.argtypes = [w.DWORD, w.DWORD]
kernel32.CreateToolhelp32Snapshot.restype = w.HANDLE
kernel32.Process32FirstW.argtypes = [w.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32NextW.argtypes = [w.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]


def _process_tree(root_pid):
    """root_pid 及其所有后代（PyInstaller onefile 的窗口在子进程里）。"""
    parents = {}
    snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snapshot and snapshot != w.HANDLE(-1).value:
        entry = PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        if kernel32.Process32FirstW(snapshot, ctypes.byref(entry)):
            while True:
                parents[entry.th32ProcessID] = entry.th32ParentProcessID
                if not kernel32.Process32NextW(snapshot, ctypes.byref(entry)):
                    break
        kernel32.CloseHandle(snapshot)
    tree = {root_pid}
    changed = True
    while changed:
        changed = False
        for pid, parent in parents.items():
            if parent in tree and pid not in tree:
                tree.add(pid)
                changed = True
    return tree


def _visible_window_in_tree(root_pid):
    for pid in _process_tree(root_pid):
        hwnd = _visible_window_for_pid(pid)
        if hwnd:
            return hwnd
    return None


def measure(command, cwd, timeout=600.0, want_window=False, until_window=False):
    """启动并测量一个进程，返回指标字典。"""
    cmdline = subprocess.list2cmdline(command)
    out_path = os.path.join(RESULTS, "_last_stdout.txt")

    sa = SECURITY_ATTRIBUTES()
    sa.nLength = ctypes.sizeof(SECURITY_ATTRIBUTES)
    sa.bInheritHandle = True
    handle_out = kernel32.CreateFileW(
        out_path, GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
        ctypes.byref(sa), CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, None,
    )

    si = STARTUPINFO()
    si.cb = ctypes.sizeof(STARTUPINFO)
    if handle_out and handle_out != w.HANDLE(-1).value:
        si.dwFlags = STARTF_USESTDHANDLES
        si.hStdOutput = handle_out
        si.hStdError = handle_out
        si.hStdInput = kernel32.GetStdHandle(0xFFFFFFF6)

    pi = PROCESS_INFORMATION()
    flags = CREATE_SUSPENDED | CREATE_NO_WINDOW
    ok = kernel32.CreateProcessW(
        None, ctypes.create_unicode_buffer(cmdline), None, None,
        bool(handle_out), flags, None, cwd, ctypes.byref(si), ctypes.byref(pi),
    )
    if not ok:
        raise OSError(ctypes.get_last_error(), "CreateProcess 失败: %s" % cmdline)

    job = kernel32.CreateJobObjectW(None, None)
    if job:
        limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        kernel32.SetInformationJobObject(job, JobObjectExtendedLimitInformation,
                                         ctypes.byref(limit), ctypes.sizeof(limit))
        kernel32.AssignProcessToJobObject(job, pi.hProcess)

    started = time.perf_counter()
    kernel32.ResumeThread(pi.hThread)

    window_ms = None
    timed_out = False
    if until_window:
        deadline = started + timeout
        while time.perf_counter() < deadline:
            if _visible_window_in_tree(pi.dwProcessId):
                window_ms = (time.perf_counter() - started) * 1000.0
                break
            if kernel32.WaitForSingleObject(pi.hProcess, 5) == 0:
                break
        kernel32.TerminateProcess(pi.hProcess, 0)
        kernel32.WaitForSingleObject(pi.hProcess, 5000)
    else:
        rc = kernel32.WaitForSingleObject(pi.hProcess, int(timeout * 1000))
        if rc == WAIT_TIMEOUT:
            timed_out = True
            kernel32.TerminateProcess(pi.hProcess, 9)
            kernel32.WaitForSingleObject(pi.hProcess, 5000)
    elapsed_ms = (time.perf_counter() - started) * 1000.0

    exit_code = w.DWORD()
    kernel32.GetExitCodeProcess(pi.hProcess, ctypes.byref(exit_code))

    cpu_ms = peak_mb = read_mb = write_mb = 0.0
    if job:
        acct = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION()
        if kernel32.QueryInformationJobObject(
                job, JobObjectBasicAndIoAccountingInformation,
                ctypes.byref(acct), ctypes.sizeof(acct), None):
            cpu_ms = (acct.BasicInfo.TotalUserTime + acct.BasicInfo.TotalKernelTime) / 10000.0
            read_mb = acct.IoInfo.ReadTransferCount / 1048576.0
            write_mb = acct.IoInfo.WriteTransferCount / 1048576.0
        ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        if kernel32.QueryInformationJobObject(
                job, JobObjectExtendedLimitInformation,
                ctypes.byref(ext), ctypes.sizeof(ext), None):
            peak_mb = ext.PeakJobMemoryUsed / 1048576.0

    text = ""
    try:
        with open(out_path, "r", encoding="utf-8", errors="replace") as fh:
            text = fh.read().strip()
    except OSError:
        pass

    kernel32.CloseHandle(pi.hThread)
    kernel32.CloseHandle(pi.hProcess)
    if job:
        kernel32.CloseHandle(job)
    if handle_out and handle_out != w.HANDLE(-1).value:
        kernel32.CloseHandle(handle_out)

    return {
        "wall_ms": round(elapsed_ms, 1),
        "cpu_ms": round(cpu_ms, 1),
        "peak_mb": round(peak_mb, 1),
        "read_mb": round(read_mb, 1),
        "write_mb": round(write_mb, 1),
        "exit_code": exit_code.value,
        "window_ms": None if window_ms is None else round(window_ms, 1),
        "timeout": timed_out,
        "stdout": text[-600:],
    }


# ============================================================ 场景
SCENARIOS = [
    {
        "key": "group_count", "title": "① 按数量分组（每组 200）",
        "dataset": "flat5k", "page": 1, "files": 5000, "reset": True,
        "args": ["--select", "0", "--text", "组", "--text2", "*", "--number", "200"],
    },
    {
        "key": "seq_rename", "title": "⑥ 序号重命名（全量，宽 4）",
        "dataset": "flat5k", "page": 6, "files": 5000, "reset": True,
        "args": ["--number", "4", "--text", "1"],
    },
    {
        "key": "trim_add", "title": "⑦ 名称前加文字（全量）",
        "dataset": "flat5k", "page": 7, "files": 5000, "reset": True,
        "args": ["--select", "1", "--text", "前缀_"],
    },
    {
        "key": "flatten", "title": "③ 扁平化到根目录（含重名改名）",
        "dataset": "tree10k", "page": 3, "files": 10000, "reset": True,
        "args": ["--check1", "--check2", "--check3"],
    },
    {
        "key": "empty_dirs", "title": "④ 删除空文件夹（6,600 个）",
        "dataset": "empty6k", "page": 4, "files": 6600, "reset": True,
        "args": [],
    },
    {
        "key": "txt_merge", "title": "⑰ TXT 合并（3,000 × 16 KB）",
        "dataset": "text3k", "page": 17, "files": 3000, "reset": True,
        "args": ["--text", ".txt"],
    },
    {
        "key": "txt_rename", "title": "⑱ TXT 按首行重命名",
        "dataset": "text3k", "page": 18, "files": 3000, "reset": True,
        "args": [],
    },
    {
        "key": "hashscan", "title": "㉑ 哈希完整建档（1 GB）",
        "dataset": "hash2k", "page": 21, "files": 2000, "reset": False,
        "args": ["--select", "2", "--check1"], "out_db": True,
        "bytes": 1024 * 1024 * 1024,
    },
    {
        "key": "webp", "title": "⑫ WebP 转 JPG（300 张）",
        "dataset": "webp300", "page": 13, "files": 300, "reset": True,
        "args": ["--number", "90", "--check1"],
    },
    {
        "key": "image_md", "title": "⑮ 图片生成 MD（300 张）",
        "dataset": "img300", "page": 15, "files": 300, "reset": True,
        "args": ["--text", "记录", "--check1", "--check2", "--check3"],
    },
    {
        "key": "subtitle", "title": "⑫ 字幕清理（1,500 个 srt）",
        "dataset": "srt1500", "page": 12, "files": 1500, "reset": True,
        "args": ["--text", "mp4 mkv", "--text2", "srt ass", "--check2"],
    },
]


def reset_corpus(dataset):
    src = os.path.join(PRISTINE, dataset)
    dst = os.path.join(WORK, dataset)
    os.makedirs(WORK, exist_ok=True)
    proc = subprocess.run(
        ["robocopy", src, dst, "/MIR", "/MT:16", "/NFL", "/NDL", "/NJH", "/NJS", "/NP",
         "/NODCOPY", "/R:0", "/W:0"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    if proc.returncode >= 8:
        raise RuntimeError("robocopy 重置失败：%s -> %s (%d)" % (src, dst, proc.returncode))


def run_scenario(scenario, reps):
    work_dir = os.path.join(WORK, scenario["dataset"])
    rows = []
    for rep in range(reps):
        order = ["python", "rust"] if rep % 2 == 0 else ["rust", "python"]
        for impl in order:
            if scenario.get("reset", True):
                reset_corpus(scenario["dataset"])
            else:
                # 只读语料（如哈希扫描）：首次复制一份，之后只清数据库
                if not os.path.isdir(work_dir):
                    reset_corpus(scenario["dataset"])
                for name in ("filehash.db", "filehash.db-journal", "filehash.db-wal"):
                    path = os.path.join(work_dir, name)
                    if os.path.exists(path):
                        os.remove(path)

            src = work_dir
            extra = list(scenario["args"])
            if scenario.get("out_db"):
                extra += ["--out", os.path.join(work_dir, "filehash.db")]

            if impl == "python":
                command = [PYTHON, PY_CLI, "--page", str(scenario["page"]), "--src", src] + extra
            else:
                command = [RUST_EXE, "--cli", str(scenario["page"]), "--src", src] + extra

            result = measure(command, cwd=HERE, timeout=900.0)
            ok = result["exit_code"] == 0 and not result["timeout"]
            rows.append({
                "scenario": scenario["key"],
                "title": scenario["title"],
                "impl": impl,
                "rep": rep + 1,
                "files": scenario.get("files", 0),
                "bytes": scenario.get("bytes", 0),
                "ok": int(ok),
                **{k: result[k] for k in
                   ("wall_ms", "cpu_ms", "peak_mb", "read_mb", "write_mb", "exit_code")},
                "stdout": result["stdout"].replace("\n", " | ")[:300],
            })
            print("  %-12s %-6s rep%d  %8.1f ms  cpu %7.1f ms  peak %6.1f MB  rw %7.1f/%7.1f MB %s"
                  % (scenario["key"], impl, rep + 1, result["wall_ms"], result["cpu_ms"],
                     result["peak_mb"], result["read_mb"], result["write_mb"],
                     "" if ok else "!! FAIL " + result["stdout"][:120]), flush=True)
    return rows


# ============================================================ 启动
def run_startup(reps):
    cases = [
        ("py_interp", "Python 解释器裸启动 (python -c pass)", [PYTHON, "-c", "pass"], False),
        ("py_import", "Python 导入 toolbox 全部模块", [PYTHON, PY_CLI, "--page", "0"], False),
        ("py_gui_src", "Python 源码启动 GUI（到窗口可见）", [PYTHON, PY_GUI], True),
        ("py_exe", "文件工具箱.exe 启动（到窗口可见）", [PY_EXE], True),
        ("rust_cli_base", "Rust CLI 空跑（参数错误即退）", [RUST_EXE, "--cli", "999", "--src", HERE], False),
        ("rust_gui", "FileToolbox-Rust.exe 启动（到窗口可见）", [RUST_EXE], True),
    ]
    rows = []
    for key, title, command, window in cases:
        values = []
        for _ in range(reps):
            result = measure(command, cwd=REPO, timeout=120.0, until_window=window)
            values.append(result)
            print("  %-14s %8.1f ms  cpu %7.1f ms  peak %6.1f MB %s"
                  % (key, result["wall_ms"], result["cpu_ms"], result["peak_mb"],
                     "" if result["exit_code"] == 0 or window else "!! exit=%s" % result["exit_code"]),
                  flush=True)
            time.sleep(0.3)
        for index, result in enumerate(values):
            rows.append({
                "scenario": "startup:" + key, "title": title, "impl": key,
                "rep": index + 1, "files": 0, "bytes": 0, "ok": 1,
                "wall_ms": result["window_ms"] if window and result["window_ms"] else result["wall_ms"],
                "cpu_ms": result["cpu_ms"], "peak_mb": result["peak_mb"],
                "read_mb": result["read_mb"], "write_mb": result["write_mb"],
                "exit_code": result["exit_code"], "stdout": "",
            })
    return rows


# ============================================================ 入口
def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["gen", "ops", "startup", "all", "summarize"])
    parser.add_argument("--only", default="")
    parser.add_argument("--reps", type=int, default=3)
    args = parser.parse_args(argv)

    os.makedirs(RESULTS, exist_ok=True)
    csv_path = os.path.join(RESULTS, "raw.csv")
    rows = []
    if os.path.exists(csv_path):
        with open(csv_path, "r", encoding="utf-8", newline="") as fh:
            rows = list(csv.DictReader(fh))
        for row in rows:
            for key in ("wall_ms", "cpu_ms", "peak_mb", "read_mb", "write_mb"):
                row[key] = float(row[key])
            row["rep"] = int(row["rep"])
            row["files"] = int(row["files"])
            row["bytes"] = int(row["bytes"])
            row["ok"] = int(row["ok"])
            row["exit_code"] = int(row["exit_code"])

    if args.mode == "gen":
        subprocess.run([PYTHON, os.path.join(HERE, "corpus.py")], check=True)
        return 0

    old_rows = list(rows)
    if args.mode in ("ops", "all"):
        selected = [s for s in SCENARIOS if not args.only or args.only in s["key"] or args.only in s["title"]]
        print("[bench] %d 个场景 × %d 轮" % (len(selected), args.reps), flush=True)
        for scenario in selected:
            print("[bench] %s" % scenario["title"], flush=True)
            rows += run_scenario(scenario, args.reps)

    if args.mode in ("startup", "all"):
        print("[bench] 启动场景 × %d 轮" % max(args.reps, 5), flush=True)
        rows += run_startup(max(args.reps, 5))

    if args.mode != "summarize":
        # 同一 (场景, 实现, 轮次) 只保留最后一次测量的结果（补跑时覆盖旧行）
        merged = {}
        for row in rows:
            merged[(row["scenario"], row["impl"], row["rep"])] = row
        rows = list(merged.values())
        rows.sort(key=lambda item: (item["scenario"], item["impl"], item["rep"]))
        keys = ["scenario", "title", "impl", "rep", "files", "bytes", "ok",
                "wall_ms", "cpu_ms", "peak_mb", "read_mb", "write_mb", "exit_code", "stdout"]
        with open(csv_path, "w", encoding="utf-8", newline="") as fh:
            writer = csv.DictWriter(fh, fieldnames=keys, extrasaction="ignore")
            writer.writeheader()
            for row in rows:
                writer.writerow(row)
        print("[bench] 原始数据 → %s" % csv_path)

    print("[bench] 完成")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
