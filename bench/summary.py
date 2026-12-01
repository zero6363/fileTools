#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""把 bench/results/raw.csv 汇总成 Markdown 表格（bench/results/summary.md）。

单独拆出来是为了：跑完基准可以反复调表格，不用重跑。
"""

import csv
import os
import statistics
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
RESULTS = os.path.join(HERE, "results")

LABELS = {
    "group_count": "① 按数量分组",
    "seq_rename": "⑥ 序号重命名",
    "trim_add": "⑦ 名称前加文字",
    "flatten": "③ 扁平化到根目录",
    "empty_dirs": "④ 删除空文件夹",
    "txt_merge": "⑰ TXT 合并",
    "txt_rename": "⑱ TXT 按首行重命名",
    "hashscan": "㉑ 哈希完整建档",
    "webp": "⑫ WebP 转 JPG",
    "image_md": "⑮ 图片生成 MD",
    "subtitle": "⑫ 字幕清理",
}

STARTUP_ORDER = ["startup:py_interp", "startup:py_import", "startup:py_gui_src",
                 "startup:py_exe", "startup:rust_cli_base", "startup:rust_gui"]


def load():
    path = os.path.join(RESULTS, "raw.csv")
    with open(path, "r", encoding="utf-8", newline="") as fh:
        rows = list(csv.DictReader(fh))
    for row in rows:
        for key in ("wall_ms", "cpu_ms", "peak_mb", "read_mb", "write_mb"):
            row[key] = float(row[key])
        row["rep"] = int(row["rep"])
        row["files"] = int(row["files"])
        row["bytes"] = int(row["bytes"])
        row["ok"] = int(row["ok"])
    return rows


def stats(items):
    walls = sorted(i["wall_ms"] for i in items)
    return {
        "wall": statistics.median(walls),
        "min": walls[0],
        "max": walls[-1],
        "cpu": statistics.median(i["cpu_ms"] for i in items),
        "peak": statistics.median(i["peak_mb"] for i in items),
        "read": statistics.median(i["read_mb"] for i in items),
        "write": statistics.median(i["write_mb"] for i in items),
        "ok": all(i["ok"] for i in items),
        "n": len(items),
    }


def fmt(value):
    if value >= 1000:
        return "%.0f" % value
    if value >= 100:
        return "%.1f" % value
    return "%.1f" % value


def main():
    rows = load()
    groups = {}
    for row in rows:
        groups.setdefault((row["scenario"], row["impl"]), []).append(row)
    scenarios = {}
    for (scenario, impl), items in groups.items():
        scenarios.setdefault(scenario, {})[impl] = stats(items)

    out = []
    out.append("| 场景 | Python (ms) | Rust (ms) | 倍数（Py/Rust） | Python 峰值 | Rust 峰值 | 备注 |")
    out.append("| --- | ---: | ---: | ---: | ---: | ---: | --- |")
    for key, label in LABELS.items():
        if key not in scenarios:
            continue
        pair = scenarios[key]
        if "python" not in pair or "rust" not in pair:
            continue
        py, rs = pair["python"], pair["rust"]
        ratio = py["wall"] / rs["wall"] if rs["wall"] else 0
        note = "" if py["ok"] and rs["ok"] else "!! 有失败"
        out.append("| %s | %s | %s | %.2f× | %.1f MB | %.1f MB | %s |" % (
            label, fmt(py["wall"]), fmt(rs["wall"]), ratio,
            py["peak"], rs["peak"], note))

    out.append("")
    out.append("| 启动场景 | Python 侧 (ms) | Rust 侧 (ms) |")
    out.append("| --- | ---: | ---: |")
    for key in STARTUP_ORDER:
        if key not in scenarios:
            continue
        items = scenarios[key]
        impl = next(iter(items))
        stat = items[impl]
        title = ""
        for row in rows:
            if row["scenario"] == key:
                title = row["title"]
                break
        out.append("| %s | %s | %s |" % (
            title,
            fmt(stat["wall"]) if key.startswith("startup:py") or key in ("startup:rust_cli_base",) else "—",
            fmt(stat["wall"]) if key.startswith("startup:rust") else "—"))

    text = "\n".join(out)
    target = os.path.join(RESULTS, "summary.md")
    with open(target, "w", encoding="utf-8") as fh:
        fh.write(text + "\n")
    print(text)
    print("\n[summary] -> %s" % target)


if __name__ == "__main__":
    sys.exit(main())
