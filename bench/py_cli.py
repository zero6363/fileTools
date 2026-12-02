#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Python 版文件工具箱的「无界面 CLI」，仅用于性能基准。

Rust 版自带 `--cli`（见 rust/crates/ft-app/src/cli.rs），Python 版没有，
所以这里按同样的参数语义包一层，直接调用 toolbox 里的真实业务函数，
不复制、不改写任何业务逻辑。

用法示例：
    python bench/py_cli.py --page 1 --src D:\\样本 --select 0 --text 组 --text2 * --number 200
    python bench/py_cli.py --page 21 --src D:\\样本 --out D:\\样本\\filehash.db --select 2 --check1
    python bench/py_cli.py --page 0            # 基线：只导入全部模块后退出

页码与 Rust `--cli` 一致（1 起）：
    1 分组 / 2 加路径 / 3 扁平化 / 4 删空目录 / 6 序号重命名 / 7 字符处理
    10 横竖屏 / 12 字幕清理 / 13 WebP 转 JPG / 15 图片生成 MD
    17 TXT 合并 / 18 TXT 首行重命名 / 21 哈希扫描
"""

import argparse
import os
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(HERE)
if REPO not in sys.path:
    sys.path.insert(0, REPO)


def quiet(*_args, **_kwargs):
    pass


def build_parser():
    p = argparse.ArgumentParser(add_help=False)
    p.add_argument("--page", type=int, required=True)
    p.add_argument("--src", default="")
    p.add_argument("--out", default=None)
    p.add_argument("--text", default="")
    p.add_argument("--text2", default="")
    p.add_argument("--number", type=int, default=0)
    p.add_argument("--select", type=int, default=0)
    for index in range(1, 6):
        p.add_argument("--check%d" % index, action="store_true")
    return p


# ---------------------------------------------------------------- 基线
def page_noop(_args):
    """把基准会用到的模块全部导入一遍，模拟一次「启动到可以干活」的成本。"""
    from toolbox import (  # noqa: F401
        tab_docs,
        tab_grouping,
        tab_media,
        tab_rename,
        tab_subtitle,
        tab_video,
        tab_hashscan,
    )
    return "imported"


# ---------------------------------------------------------------- ① 分组
def page_grouping(args):
    from toolbox import tab_grouping

    if args.select == 1:
        tab_grouping.group_by_yearmonth(args.src, args.text2, quiet)
    else:
        tab_grouping.group_by_count(
            args.src,
            args.text2 or "*",
            args.number or 50,
            args.text or "Group",
            quiet,
            sort_key="size" if args.check1 else "name",
            descending=args.check2,
        )
    return "grouped"


# ---------------------------------------------------------------- ② 加路径
def page_add_path(args):
    from toolbox import tab_rename

    plan = tab_rename.plan_rename(args.src, args.check1, args.check2)[0]
    done, fail = tab_rename.apply_rename(plan, quiet)
    return "重命名 %d 个，失败 %d 个" % (done, fail)


# ---------------------------------------------------------------- ③ 扁平化
def page_flatten(args):
    from toolbox import tab_grouping

    summary = tab_grouping.flatten_files(
        args.src, args.check1, args.check2, args.check3, quiet
    )
    return "flatten %s" % (summary,)


# ---------------------------------------------------------------- ④ 删空目录
def page_empty_dirs(args):
    from toolbox import tab_grouping

    removed = tab_grouping.remove_empty_dirs_loop(args.src, quiet)
    return "删除 %s 个空目录" % (removed,)


# ---------------------------------------------------------------- ⑥ 序号重命名
def page_seq_rename(args):
    from toolbox import tab_rename

    files = tab_rename.collect_files([args.src], False)
    mode = "prefix" if args.check1 else "all"
    plan = tab_rename.build_seq_plan(files, mode, args.number or 3, int(args.text or "1"))
    done, fail = tab_rename.execute_seq_plan(plan, quiet)
    return "重命名 %d 个，失败 %d 个" % (done, fail)


# ---------------------------------------------------------------- ⑦ 字符处理
def page_trim(args):
    from toolbox import tab_rename

    files = tab_rename.collect_files([args.src], False)
    if args.select == 0:
        plan = tab_rename.build_trim_plan(
            files, int(args.text or "1"), args.number or 1, False, False
        )[0]
    elif args.select == 1:
        plan = tab_rename.build_add_plan(files, args.text, args.check1, False)[0]
    else:
        plan = tab_rename.build_replace_plan(files, args.text, args.text2, args.check1)[0]
    done, fail = tab_rename.execute_seq_plan(plan, quiet)
    return "重命名 %d 个，失败 %d 个" % (done, fail)


# ---------------------------------------------------------------- ⑩ 横竖屏
def page_orientation(args):
    from toolbox import tab_video

    tab_video.run_video_sort(
        args.src, args.text or "mp4 mkv", args.number or 1, args.check1, quiet
    )
    return "sorted"


# ---------------------------------------------------------------- ⑫ 字幕清理
def page_subtitle(args):
    from toolbox import tab_subtitle

    tab_subtitle.run_orphan_scan(
        args.src,
        args.text or "mp4 mkv",
        args.text2 or "srt ass",
        args.check1,
        True,
        args.check2,
        False,
        quiet,
    )
    return "scanned"


# ---------------------------------------------------------------- ⑬ WebP
def page_webp(args):
    from toolbox import tab_media

    tab_media.webp_to_jpg(args.src, None, args.number or 90, args.check1, quiet)
    return "converted"


# ---------------------------------------------------------------- ⑮ 图片 MD
def page_image_md(args):
    from toolbox import tab_docs

    tab_docs.generate_image_md(
        args.src, args.text or "记录", True, True, True, quiet
    )
    return "generated"


# ---------------------------------------------------------------- ⑰ TXT 合并
def page_txt_merge(args):
    from toolbox import tab_docs

    tab_docs.merge_files(args.src, args.text or ".txt", False)
    return "merged"


# ---------------------------------------------------------------- ⑱ TXT 重命名
def page_txt_rename(args):
    from toolbox import tab_docs

    tab_docs.rename_txt_by_first_line(args.src, quiet)
    return "renamed"


# ---------------------------------------------------------------- ㉑ 哈希扫描
def page_hashscan(args):
    from toolbox import tab_hashscan

    db = args.out or os.path.join(args.src, "filehash.db")
    # 与 Rust --select 对齐：0 快速建档 / 1 快速预检 / 2 完整建档 / 3 完整检查 / 4 随机抽查
    modes = {
        0: tab_hashscan.MODE_QUICK,
        1: tab_hashscan.MODE_PRECHECK,
        2: tab_hashscan.MODE_FULL,
        3: tab_hashscan.MODE_VERIFY,
        4: tab_hashscan.MODE_SAMPLE,
    }
    mode = modes.get(args.select, tab_hashscan.MODE_FULL)
    scanner = tab_hashscan.Scanner(
        args.src, db, "", mode, None, None,
        sample_pct=args.number or tab_hashscan.DEFAULT_SAMPLE_PCT,
    )
    stats = scanner.run() or {}
    # 界面在扫描结束后会补一条 scan_history；CLI 这里复用同一个业务函数，
    # 让两版数据库具备可比性（否则 Python 侧永远少一条历史记录）。
    if mode in tab_hashscan.WRITABLE_MODES:
        total = int(scanner.ui.get("total") or 0)
        tab_hashscan.record_history(
            db, "scan", "done",
            total=total, processed=total,
            added=stats.get("new", 0),
            updated=(stats.get("changed", 0) + stats.get("restored", 0)
                     + stats.get("filled", 0)),
            removed=stats.get("removed", 0),
            failed=stats.get("errors", 0),
            detail=tab_hashscan.MODE_NAMES.get(mode, mode),
            started_at=scanner.started_at,
        )
    return "files=%s new=%s same=%s nohash=%s" % (
        scanner.ui.get("total"), stats.get("new"), stats.get("same"),
        stats.get("nohash"))


PAGES = {
    0: page_noop,
    1: page_grouping,
    2: page_add_path,
    3: page_flatten,
    4: page_empty_dirs,
    6: page_seq_rename,
    7: page_trim,
    10: page_orientation,
    12: page_subtitle,
    13: page_webp,
    15: page_image_md,
    17: page_txt_merge,
    18: page_txt_rename,
    21: page_hashscan,
}


def main(argv):
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass

    args = build_parser().parse_args(argv)
    handler = PAGES.get(args.page)
    if handler is None:
        print("RESULT\tERR\t不支持的页码：%d" % args.page)
        return 2
    if args.page != 0 and not os.path.exists(args.src):
        print("RESULT\tERR\t路径不存在：%s" % args.src)
        return 1

    # 与差分测试一致：配置文件写到临时目录，避免污染项目/用户配置
    from toolbox import config

    config.set_config_path(os.path.join(tempfile.gettempdir(), "ft_bench_config.json"))

    try:
        message = handler(args)
    except Exception as error:  # noqa: BLE001
        import traceback

        traceback.print_exc()
        print("RESULT\tERR\t%s" % str(error).replace("\n", " "))
        return 1
    print("RESULT\tOK\t%s" % str(message).replace("\n", " "))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
