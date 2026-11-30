#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""Python ↔ Rust 差分测试。

同一份样本目录复制两份：一份跑 Python 版真实函数，一份跑 Rust 版 --cli，
然后比较整棵目录树（相对路径 + 文件内容哈希 + 空目录）。

用法：
    python rust/tests/diff/run_diff.py                # 跑全部用例
    python rust/tests/diff/run_diff.py --only 1,6,7   # 只跑指定页码
    python rust/tests/diff/run_diff.py --keep         # 保留临时目录便于排查
    python rust/tests/diff/run_diff.py --exe <path>   # 指定 ft-app.exe

退出码：0 全部一致；1 有差异或执行失败。
"""

import argparse
import hashlib
import re
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import traceback
from datetime import datetime

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
if REPO not in sys.path:
    sys.path.insert(0, REPO)

from toolbox import config  # noqa: E402

_CFG = os.path.join(tempfile.gettempdir(), "ft_diff_config.json")
config.set_config_path(_CFG)

from toolbox import (  # noqa: E402
    tab_docs,
    tab_grouping,
    tab_media,
    tab_rename,
    tab_live,
    tab_subtitle,
    tab_video,
)


# --------------------------------------------------------------------------
# 目录树工具
# --------------------------------------------------------------------------

def write_tree(root, files, folders=(), mtimes=None):
    """files: {相对路径: bytes|str}；folders: 额外空目录；mtimes: {相对路径: datetime}"""
    for rel, content in files.items():
        full = os.path.join(root, rel.replace("/", os.sep))
        os.makedirs(os.path.dirname(full) or root, exist_ok=True)
        data = content.encode("utf-8") if isinstance(content, str) else content
        with open(full, "wb") as handle:
            handle.write(data)
    for rel in folders:
        os.makedirs(os.path.join(root, rel.replace("/", os.sep)), exist_ok=True)
    for rel, moment in (mtimes or {}).items():
        full = os.path.join(root, rel.replace("/", os.sep))
        stamp = moment.timestamp()
        os.utime(full, (stamp, stamp))


def snapshot(root):
    """返回 {'files': {rel: (size, sha256)}, 'dirs': [rel...]}

    文本文件会把自身绝对路径替换成 <ROOT> 再算哈希：两份样本根目录不同，
    但合并/索引类输出里带有绝对路径，属于预期差异。
    """
    files = {}
    dirs = []
    for current, subdirs, names in os.walk(root):
        rel_dir = os.path.relpath(current, root)
        if rel_dir != ".":
            dirs.append(rel_dir.replace(os.sep, "/"))
        for name in names:
            full = os.path.join(current, name)
            rel = os.path.relpath(full, root).replace(os.sep, "/")
            rel = normalize_random(rel)
            try:
                size = os.path.getsize(full)
                with open(full, "rb") as handle:
                    data = handle.read()
                if size <= 1 << 20 and rel.lower().endswith((".txt", ".md", ".json", ".csv")):
                    data = normalize_root(data, root)
                    data = normalize_random(data.decode("utf-8", "replace")).encode("utf-8")
                    size = len(data)
                digest = hashlib.sha256(data).hexdigest()
            except OSError as error:
                files[rel] = ("ERR", str(error))
                continue
            files[rel] = (size, digest)
    return {"files": files, "dirs": sorted(dirs)}


RANDOM_TAG = re.compile(r"_[A-Za-z0-9]{6}(?=\.[A-Za-z0-9]+$)")
RANDOM_TAG_TEXT = re.compile(r"_[A-Za-z0-9]{6}(\.[A-Za-z0-9]+)")


def normalize_random(text):
    """⑮ 的缩略图名带 6 位随机后缀（两边各自随机），比较时统一成 _RANDOM。"""
    return RANDOM_TAG_TEXT.sub(r"_RANDOM\1", text)


def normalize_root(data, root):
    """把文本里的绝对根路径换成 <ROOT>，消除 rust/ 与 python/ 目录名差异。"""
    for variant in {root, root.replace(os.sep, "/"), root.replace(os.sep, "\\\\")}:
        data = data.replace(variant.encode("utf-8"), b"<ROOT>")
    return data


def diff_snapshots(left, right, ignore_content=()):
    """比较两份快照，返回差异描述列表。"""
    problems = []
    lf, rf = left["files"], right["files"]
    for rel in sorted(set(lf) - set(rf)):
        problems.append(f"Rust 多出文件：{rel}")
    for rel in sorted(set(rf) - set(lf)):
        problems.append(f"Rust 缺少文件：{rel}")
    for rel in sorted(set(lf) & set(rf)):
        lsize, lhash = lf[rel]
        rsize, rhash = rf[rel]
        ignored = any(key in rel for key in ignore_content)
        if ignored:
            continue
        if lsize != rsize:
            problems.append(f"大小不同：{rel} Rust={lsize} Py={rsize}")
        elif lhash != rhash:
            problems.append(f"内容不同：{rel}")
    for rel in sorted(set(left["dirs"]) ^ set(right["dirs"])):
        side = "Rust" if rel in left["dirs"] else "Python"
        problems.append(f"{side} 独有目录：{rel}/")
    return problems


# --------------------------------------------------------------------------
# 执行器
# --------------------------------------------------------------------------

def quiet(_message, *_args):
    pass


def run_python(case, root):
    case["py"](root)


def run_rust(exe, case, root, workdir):
    args = [exe, "--cli", str(case["page"]), "--src", root]
    for key, value in case.get("args", {}).items():
        if key in ("check1", "check2", "check3"):
            if value:
                args.append(f"--{key}")
        else:
            args.extend([f"--{key}", str(value).replace("{root}", root)])
    proc = subprocess.run(
        args,
        cwd=workdir,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=case.get("timeout", 900),
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    text = proc.stdout.decode("utf-8", "replace")
    body = [line for line in text.splitlines() if not line.startswith("LOG\t")]
    result = next((line for line in body if line.startswith("RESULT\t")), "")
    ok = result.startswith("RESULT\tOK")
    return proc.returncode, ok, result, body


# --------------------------------------------------------------------------
# 用例
# --------------------------------------------------------------------------

def case_group_count():
    files = {f"a{i}.jpg": f"x{i}" for i in range(1, 12)}
    files.update({"b1.png": "p", "b2.png": "q", "notes.txt": "t"})
    return files, (), None


def case_group_month():
    files = {f"m{i}.jpg": f"x{i}" for i in range(1, 7)}
    files["keep.png"] = "p"
    mtimes = {
        "m1.jpg": datetime(2024, 1, 5, 10, 0),
        "m2.jpg": datetime(2024, 1, 20, 10, 0),
        "m3.jpg": datetime(2024, 2, 3, 10, 0),
        "m4.jpg": datetime(2023, 12, 31, 10, 0),
        "m5.jpg": datetime(2024, 2, 29, 10, 0),
        "m6.jpg": datetime(2024, 3, 1, 0, 0),
        "keep.png": datetime(2024, 1, 1, 0, 0),
    }
    return files, (), mtimes


def case_add_path():
    files = {
        "a.txt": "a",
        "sub/b.txt": "b",
        "sub/deep/c.txt": "c",
        "sub/deep/d.txt": "d",
    }
    return files, (), None


def case_flatten():
    files = {
        "k.txt": "root",
        "one/k.txt": "conflict",
        "one/x.txt": "x",
        "two/y.txt": "y",
        "two/deep/z.txt": "z",
    }
    return files, ("empty_a", "two/empty_b"), None


def case_empty_dirs():
    files = {"keep.txt": "k", "a/b/keep2.txt": "k2"}
    folders = ("e1", "e2/e3", "a/e4", "a/b/e5")
    return files, folders, None


def case_seq_rename():
    files = {
        "1.jpg": "1",
        "2.jpg": "2",
        "9.jpg": "9",
        "10.jpg": "10",
        "中文 3.jpg": "3",
        "abc.txt": "t",
    }
    return files, ("sub",), None


def case_trim_delete():
    files = {
        "abcdef.txt": "1",
        "中文文件名.txt": "2",
        "ab.jpg": "3",
        "a.txt": "4",
    }
    return files, (), None


def case_trim_add():
    files = {"a.txt": "1", "中文.txt": "2"}
    return files, (), None


def case_trim_replace():
    files = {"banana.txt": "1", "a-b-c.txt": "2"}
    return files, (), None


def case_txt_merge():
    files = {
        "a.txt": "AAA\nline2",
        "b.txt": "BBB",
        "sub/c.txt": "CCC",
        "ignore.md": "md",
    }
    return files, (), None


def case_txt_rename():
    files = {
        "x.txt": "  hello:world?  \nbody",
        "y.txt": "第一条标题\n内容",
        "z.txt": "\n\n空首行",
        "w.txt": "same",
    }
    return files, ("sub",), None



def minimal_zip(encrypted):
    """构造只含一条记录的最小 zip；encrypted=True 时置通用标志位 bit0。"""
    import struct

    flags = 1 if encrypted else 0
    name = b"a"
    data = bytearray()
    data += b"PK\x03\x04"
    data += struct.pack("<HHHHHIIIHH", 20, flags, 0, 0, 0, 0, 0, 0, len(name), 0)
    data += name
    central_offset = len(data)
    data += b"PK\x01\x02"
    data += struct.pack("<HHHHHHIIIHHHHHII", 20, 20, flags, 0, 0, 0, 0, 0, 0,
                        len(name), 0, 0, 0, 0, 0, 0)
    data += name
    central_size = len(data) - central_offset
    data += b"PK\x05\x06"
    data += struct.pack("<HHHHIIH", 0, 0, 1, 1, central_size, central_offset, 0)
    return bytes(data)


def case_archives():
    return {
        "locked.zip": minimal_zip(True),
        "plain.zip": minimal_zip(False),
        "readme.txt": "not an archive",
        "sub/locked2.zip": minimal_zip(True),
    }, (), None


def case_txt_merge_gbk():
    return {
        "gbk1.txt": "中文标题\n正文".encode("gbk"),
        "gbk2.txt": "第二份\n内容".encode("gbk"),
    }, (), None


def case_txt_rename_gbk():
    return {"g.txt": "中文首行\n正文".encode("gbk")}, (), None



def make_image(fmt="JPEG", color=(200, 30, 30), size=(48, 32), alpha=False):
    from io import BytesIO

    from PIL import Image

    image = Image.new("RGBA" if alpha else "RGB", size, color)
    buffer = BytesIO()
    image.save(buffer, fmt)
    return buffer.getvalue()


def case_webp():
    return {
        "a.webp": make_image("WEBP", (10, 120, 200)),
        "b.webp": make_image("WEBP", (0, 0, 0, 0), alpha=True),
        "c.txt": "not an image",
    }, (), None


def case_subtitle():
    return {
        "a.mp4": b"v",
        "a.srt": "1\n00:00:01,000 --> 00:00:02,000\nhi",
        "a.zh.srt": "1\n00:00:01,000 --> 00:00:02,000\nhi",
        "b.srt": "orphan",
        "c.mp4": b"v2",
        "sub/d.mkv": b"v3",
        "sub/d.ass": "[Script Info]",
    }, (), None


def case_image_md():
    return {
        "p1.jpg": make_image("JPEG", (200, 10, 10)),
        "p2.png": make_image("PNG", (10, 200, 10)),
        "sub/p3.jpg": make_image("JPEG", (10, 10, 200)),
        "note.txt": "ignore",
    }, (), None


def case_image_md_update():
    """已有 md（含手写备注 + 一张已引用图）时走增量更新模式。"""
    return {
        "p1.jpg": make_image("JPEG", (200, 10, 10)),
        "p2.png": make_image("PNG", (10, 200, 10)),
        "sub/p3.jpg": make_image("JPEG", (10, 10, 200)),
        "记录/样本.md": (
            "## 样本\n"
            "\n"
            "![p0.jpg](appdata/Image/样本_p0_ABC123.jpg)\n"
            "\n"
            "手写备注：这一行必须保留。\n"
        ).encode("utf-8"),
        "记录/appdata/Image/样本_p0_ABC123.jpg": make_image("JPEG", (5, 5, 5)),
    }, (), None


def case_txt2img():
    return {
        "s1.txt": "第一行文字，需要换行测试。" * 6,
        "s2.txt": "短文本",
        "empty.txt": "",
    }, (), None



def make_video(width, height, seconds=0.6):
    """用 ffmpeg 生成一段小视频（容器头足够做横竖屏判定）。"""
    ffmpeg = shutil.which("ffmpeg") or r"D://code//ffmpeg//ffmpeg.exe"
    handle = tempfile.NamedTemporaryFile(suffix=".mp4", delete=False)
    handle.close()
    try:
        subprocess.run(
            [
                ffmpeg, "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", f"testsrc=size={width}x{height}:rate=15",
                "-t", str(seconds), "-c:v", "mpeg4", "-pix_fmt", "yuv420p",
                handle.name,
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        with open(handle.name, "rb") as reader:
            return reader.read()
    finally:
        try:
            os.unlink(handle.name)
        except OSError:
            pass


def make_live_jpeg():
    """普通 JPEG + 12KB 伪 mp4 尾（够 10KB 阈值，模拟安卓实况图）。"""
    jpeg = make_image("JPEG", (30, 120, 200), (120, 90))
    return jpeg + b"\x00\x00\x00\x18ftypmp42" + b"\x00" * 12288


def case_live():
    return {
        "live.jpg": make_live_jpeg(),
        "static.jpg": make_image("JPEG", (200, 200, 200), (64, 48)),
        "note.txt": "ignore",
    }, (), None


def case_orientation():
    return {
        "land.mp4": make_video(320, 180),
        "port.mp4": make_video(180, 320),
        "readme.txt": "ignore",
    }, (), None


def case_compress():
    from io import BytesIO

    from PIL import Image

    big = Image.new("RGB", (400, 300), (120, 60, 30))
    buffer = BytesIO()
    big.save(buffer, "JPEG", quality=98)
    second = Image.new("RGB", (240, 160), (10, 200, 60))
    buffer2 = BytesIO()
    second.save(buffer2, "JPEG", quality=95)
    return {"a.jpg": buffer.getvalue(), "b.jpg": buffer2.getvalue()}, ("sub",), None


def case_robocopy():
    return {
        "a.txt": "a",
        "sub/b.txt": "b",
        "sub/deep/c.bin": bytes(range(64)),
    }, ("empty_dir",), None



def run_python_compress(root):
    from toolbox import tab_compress as tc

    options = tc.load_compress_config()
    options.update(
        {
            "save_mode": 0,
            "quality": 80,
            "force": False,
            "enable_compress": True,
            "out_fmt": 0,
            "multithread": False,
        }
    )
    for src in list(tc.iter_compress_files(root)):
        tc.compress_one(src, options)


def run_python_robocopy(root):
    from toolbox import tab_speedcopy as sc

    target = os.path.join(os.path.dirname(root), "copy")
    os.makedirs(target, exist_ok=True)
    args = sc.build_robocopy_args(root, target, threads=4, restart=True, retry=1, wait=2,
                                  show_files=False)
    sc.run_robocopy(args, quiet)



def run_python_audio(root):
    from toolbox import tab_audio as ta

    out = os.path.join(root, "out")
    os.makedirs(out, exist_ok=True)
    ffmpeg = shutil.which("ffmpeg") or r"D://code//ffmpeg//ffmpeg.exe"
    ffprobe = shutil.which("ffprobe") or r"D://code//ffmpeg//ffprobe.exe"
    files = ta.scan_videos(root, {".mp4"}, True)
    runtime = {"stop": threading.Event(), "lock": threading.Lock(), "stats": {}}
    options = {
        "ffmpeg": ffmpeg,
        "ffprobe": ffprobe,
        "container": "auto",
        "dest": out,
        "keep_structure": True,
        "threads": 2,
    }
    ta.extract_job(files, options, runtime, quiet)


def case_audio():
    return {
        "clip1.mp4": make_video(160, 120),
        "sub/clip2.mp4": make_video(160, 120),
        "note.txt": "ignore",
    }, (), None


CASES = [
    {
        "name": "① 按数量分组（每 4 个，后缀 *）",
        "page": 1,
        "tree": case_group_count,
        "rust_args": {"select": 0, "number": 4, "text": "组", "text2": "*"},
        "py": lambda root: tab_grouping.group_by_count(root, "*", 4, "组", quiet),
    },
    {
        "name": "① 按数量分组（按大小倒序）",
        "page": 1,
        "tree": case_group_count,
        "rust_args": {"select": 0, "number": 5, "text": "G", "text2": "*", "check1": True, "check2": True},
        "py": lambda root: tab_grouping.group_by_count(
            root, "*", 5, "G", quiet, sort_key="size", descending=True
        ),
    },
    {
        "name": "① 按年月分组（jpg）",
        "page": 1,
        "tree": case_group_month,
        "rust_args": {"select": 1, "text2": "jpg"},
        "py": lambda root: tab_grouping.group_by_yearmonth(root, "jpg", quiet),
    },
    {
        "name": "② 文件名添加路径（递归 + 根目录名）",
        "page": 2,
        "tree": case_add_path,
        "rust_args": {"check1": True, "check2": True},
        "py": lambda root: tab_rename.apply_rename(
            tab_rename.plan_rename(root, True, True)[0], quiet
        ),
    },
    {
        "name": "③ 移动到根目录（递归 + 重名改名 + 删空目录）",
        "page": 3,
        "tree": case_flatten,
        "rust_args": {"check1": True, "check2": True, "check3": True},
        "py": lambda root: tab_grouping.flatten_files(root, True, True, True, quiet),
    },
    {
        "name": "④ 删除空文件夹（嵌套）",
        "page": 4,
        "tree": case_empty_dirs,
        "rust_args": {},
        "py": lambda root: tab_grouping.remove_empty_dirs_loop(root, quiet),
    },
    {
        "name": "⑥ 序号重命名（全部改序号，宽度 3，起始 1）",
        "page": 6,
        "tree": case_seq_rename,
        "rust_args": {"number": 3, "text": "1"},
        "py": lambda root: tab_rename.execute_seq_plan(
            tab_rename.build_seq_plan(tab_rename.collect_files([root], False), "all", 3, 1),
            quiet,
        ),
    },
    {
        "name": "⑥ 序号重命名（前加序号）",
        "page": 6,
        "tree": case_seq_rename,
        "rust_args": {"number": 2, "text": "5", "check1": True},
        "py": lambda root: tab_rename.execute_seq_plan(
            tab_rename.build_seq_plan(
                tab_rename.collect_files([root], False), "prefix", 2, 5
            ),
            quiet,
        ),
    },
    {
        "name": "⑦ 删除字符（第 2 位起删 2 个）",
        "page": 7,
        "tree": case_trim_delete,
        "rust_args": {"select": 0, "text": "2", "number": 2},
        "py": lambda root: tab_rename.execute_seq_plan(
            tab_rename.build_trim_plan(
                tab_rename.collect_files([root], False), 2, 2, False, False
            )[0],
            quiet,
        ),
    },
    {
        "name": "⑦ 添加文字（名称前加 X）",
        "page": 7,
        "tree": case_trim_add,
        "rust_args": {"select": 1, "text": "X", "check1": False},
        "py": lambda root: tab_rename.execute_seq_plan(
            tab_rename.build_add_plan(
                tab_rename.collect_files([root], False), "X", False, False
            )[0],
            quiet,
        ),
    },
    {
        "name": "⑦ 替换文字（a → b，留空即删）",
        "page": 7,
        "tree": case_trim_replace,
        "rust_args": {"select": 2, "text": "a", "text2": "b"},
        "py": lambda root: tab_rename.execute_seq_plan(
            tab_rename.build_replace_plan(
                tab_rename.collect_files([root], False), "a", "b", False
            )[0],
            quiet,
        ),
    },
    {
        "name": "⑰ TXT 合并（来源头 + 分隔线）",
        "page": 17,
        "tree": case_txt_merge,
        "rust_args": {"text": ".txt"},
        "py": lambda root: tab_docs.merge_files(root, ".txt", False),
        "ignore_content": ("合并结果",),
    },
    {
        "name": "⑱ TXT 重命名（首行 + 清洗）",
        "page": 18,
        "tree": case_txt_rename,
        "rust_args": {},
        "py": lambda root: tab_docs.rename_txt_by_first_line(root, quiet),
    },
    {
        "name": "⑰ TXT 合并（GBK 编码）",
        "page": 17,
        "tree": case_txt_merge_gbk,
        "rust_args": {"text": ".txt"},
        "py": lambda root: tab_docs.merge_files(root, ".txt", False),
        "ignore_content": ("合并结果",),
    },
    {
        "name": "⑱ TXT 重命名（GBK 编码）",
        "page": 18,
        "tree": case_txt_rename_gbk,
        "rust_args": {},
        "py": lambda root: tab_docs.rename_txt_by_first_line(root, quiet),
    },
    {
        "name": "⑲ 加密包分类（递归，只移加密包）",
        "page": 19,
        "tree": case_archives,
        "rust_args": {"text": "加密", "text2": "zip rar 7z", "check1": True},
        "py": lambda root: tab_media.sort_encrypted_archives(
            root, "zip rar 7z", "加密", True, quiet
        ),
    },
    {
        "name": "⑫ WebP 转 JPG（质量 90 + 删原文件）",
        "page": 13,
        "tree": case_webp,
        "rust_args": {"number": 90, "check1": True},
        "py": lambda root: tab_media.webp_to_jpg(root, None, 90, True, quiet),
        "ignore_content": (".jpg",),
    },
    {
        "name": "⑭ 字幕清理（无视频字幕 → novideo）",
        "page": 12,
        "tree": case_subtitle,
        "rust_args": {"text": "mp4 mkv", "text2": "srt ass", "check2": True},
        "py": lambda root: tab_subtitle.run_orphan_scan(
            root, "mp4 mkv", "srt ass", True, True, False, False, quiet
        ),
    },
    {
        "name": "⑭ 字幕清理（反向：无字幕视频 → nosrt）",
        "page": 12,
        "tree": case_subtitle,
        "rust_args": {"text": "mp4 mkv", "text2": "srt ass", "check2": True, "check1": True},
        "py": lambda root: tab_subtitle.run_orphan_scan(
            root, "mp4 mkv", "srt ass", True, True, True, False, quiet
        ),
    },
    {
        "name": "⑮ 图片生成 MD（递归 + 标题 + 原图名）",
        "page": 15,
        "tree": case_image_md,
        "rust_args": {"text": "记录", "check1": True, "check2": True, "check3": True},
        "py": lambda root: tab_docs.generate_image_md(root, "记录", True, True, True, quiet),
    },
    {
        "name": "⑮ 图片生成 MD（已有 md → 只追加新增）",
        "page": 15,
        "tree": case_image_md_update,
        "rust_args": {"text": "记录", "check1": True, "check2": True, "check3": True},
        "py": lambda root: tab_docs.generate_image_md(root, "记录", True, True, True, quiet),
    },
    {
        "name": "⑯ TXT 转图片（字号 16 / 每行 20 字）",
        "page": 16,
        "tree": case_txt2img,
        "rust_args": {
            "text": "C:/Windows/Fonts/simhei.ttf",
            "text2": "20",
            "number": 16,
            "out": "{root}/out",
        },
        "py": lambda root: tab_docs.txt_to_images(
            root, os.path.join(root, "out"), "C:/Windows/Fonts/simhei.ttf", 16, 20, 2, quiet
        ),
        "ignore_content": (".png",),
    },
    {
        "name": "⑤ 实况图分组（静态/实况/提取视频）",
        "page": 5,
        "tree": case_live,
        "rust_args": {"check1": True, "check2": True, "check3": True},
        "py": lambda root: tab_live.run_live_sort(root, True, True, True, quiet),
    },
    {
        "name": "⑩ 横竖屏识别（MP4 容器头）",
        "page": 10,
        "tree": case_orientation,
        "rust_args": {"text": "mp4 mkv", "check1": True},
        "py": lambda root: tab_video.run_video_sort(root, "mp4 mkv", 1, True, quiet),
    },
    {
        "name": "⑬ 图片压缩（覆盖原图，质量 80）",
        "page": 14,
        "tree": case_compress,
        "rust_args": {"select": 0, "number": 80, "check2": True},
        "py": lambda root: run_python_compress(root),
    },
    {
        "name": "㉒ Robocopy 复制（含空目录）",
        "page": 22,
        "tree": case_robocopy,
        "rust_args": {"number": 4, "check1": True, "out": "{root}/../copy"},
        "py": lambda root: run_python_robocopy(root),
    },
    {
        "name": "⑪ 音轨提取（mp4 → m4a，保持目录结构）",
        "page": 11,
        "tree": case_audio,
        "rust_args": {"text": "mp4", "number": 2, "check1": True, "check2": True,
                      "out": "{root}/out"},
        "py": lambda root: run_python_audio(root),
        "timeout": 600,
    },
]



# --------------------------------------------------------------------------
# ⑳ ReSoBackup 互操作：Python 备份 → Rust 恢复，Rust 备份 → Python 恢复
# --------------------------------------------------------------------------

def run_interop(exe, base):
    from toolbox import tab_rsbackup

    work = os.path.join(base, "interop")
    os.makedirs(work, exist_ok=True)
    original = os.path.join(work, "payload.bin")
    payload = bytes(range(256)) * 800  # 200 KB，确定性内容
    with open(original, "wb") as handle:
        handle.write(payload)

    problems = []

    # 1) Python 备份 → Rust 恢复
    py_out = os.path.join(work, "py_shards")
    meta_path, _prefix = tab_rsbackup.rs_run_backup(
        original, 6, 4, "pw123", py_out, True, False, quiet
    )
    rust_restore = os.path.join(work, "rust_restore")
    os.makedirs(rust_restore, exist_ok=True)
    case = {
        "page": 20,
        "args": {"select": 1, "text2": "pw123", "out": rust_restore},
        "timeout": 300,
    }
    code, ok, result, body = run_rust(exe, case, meta_path, base)
    if not ok:
        problems.append(f"Rust 恢复 Python 分片失败：{result}")
    else:
        restored = os.path.join(rust_restore, "payload.bin")
        if not os.path.isfile(restored):
            problems.append("Rust 恢复后没有 payload.bin")
        elif open(restored, "rb").read() != payload:
            problems.append("Rust 恢复出的内容与原文件不一致")

    # 2) Rust 备份 → Python 恢复
    rust_out = os.path.join(work, "rust_shards")
    os.makedirs(rust_out, exist_ok=True)
    case = {
        "page": 20,
        "args": {
            "select": 0,
            "number": 6,
            "text": 4,
            "text2": "pw123",
            "check1": True,
            "out": rust_out,
        },
        "timeout": 300,
    }
    code, ok, result, body = run_rust(exe, case, original, base)
    if not ok:
        problems.append(f"Rust 备份失败：{result}")
    else:
        rmeta = next(
            (os.path.join(rust_out, name) for name in os.listdir(rust_out) if name.endswith(".rsmeta")),
            None,
        )
        py_restore = os.path.join(work, "py_restore")
        os.makedirs(py_restore, exist_ok=True)
        try:
            restored = tab_rsbackup.rs_run_restore(
                rmeta or os.path.join(rust_out, sorted(os.listdir(rust_out))[0]),
                "pw123",
                py_restore,
                quiet,
            )
            if open(restored, "rb").read() != payload:
                problems.append("Python 恢复 Rust 分片的内容与原文件不一致")
        except Exception as error:
            problems.append(f"Python 恢复 Rust 分片失败：{error}")

    return problems



# --------------------------------------------------------------------------
# ㉑ 哈希库互操作：Rust 建档 → Python 读库校验 → 变更后再预检
# --------------------------------------------------------------------------

def run_hashscan_interop(exe, base):
    from toolbox import tab_hashscan

    work = os.path.join(base, "hash")
    os.makedirs(work, exist_ok=True)
    original = {"a.txt": b"alpha", "b.bin": bytes(range(256))}
    write_tree(work, original)
    db = os.path.join(work, "filehash.db")
    problems = []

    case = {"page": 21, "args": {"select": 2, "check1": True, "out": db}, "timeout": 600}
    _code, ok, result, _body = run_rust(exe, case, work, base)
    if not ok:
        return [f"Rust 完整建档失败：{result}"]

    handle = tab_hashscan.HashDB(db)
    handle.open(readonly=True)
    total, active, deleted, total_bytes, nohash = handle.stats()
    if (total, active, deleted) != (2, 2, 0):
        problems.append(f"库统计不符：total={total} active={active} deleted={deleted}")
    if total_bytes != 261:
        problems.append(f"有效字节数不符：{total_bytes} != 261")
    if nohash != 0:
        problems.append(f"完整建档后仍有 {nohash} 条没有哈希")
    row = handle.get("a.txt")
    if not row or row[1] != hashlib.sha256(b"alpha").hexdigest():
        problems.append(f"a.txt 的 sha256 不对：{row[1] if row else '缺失'}")
    handle.close()

    # 改一个、加一个、删一个，再让 Rust 快速预检
    write_tree(work, {"a.txt": b"alpha2", "c.txt": b"gamma"})
    os.remove(os.path.join(work, "b.bin"))
    case = {"page": 21, "args": {"select": 1, "check1": True, "out": db}, "timeout": 600}
    _code, ok, result, _body = run_rust(exe, case, work, base)
    if not ok:
        problems.append(f"Rust 快速预检失败：{result}")
        return problems
    for token in ("新增 1", "变更 1", "缺失 1"):
        if token not in result:
            problems.append(f"预检汇总缺少「{token}」：{result}")

    # Python 再读一次，确认预检没有把库写乱（只读模式不应改库）
    handle = tab_hashscan.HashDB(db)
    handle.open(readonly=True)
    total_after = handle.stats()[0]
    handle.close()
    if total_after != 2:
        problems.append(f"预检后库记录数变了：{total_after} != 2")

    return problems


# --------------------------------------------------------------------------
# 主流程
# --------------------------------------------------------------------------

def find_exe(explicit):
    if explicit:
        return os.path.abspath(explicit)
    candidates = [
        os.path.join(REPO, "rust", "target", "x86_64-pc-windows-msvc", "release", "ft-app.exe"),
        os.path.join(REPO, "rust", "target", "x86_64-pc-windows-gnu", "release", "ft-app.exe"),
        os.path.join(REPO, "rust", "target", "release", "ft-app.exe"),
    ]
    for path in candidates:
        if os.path.isfile(path):
            return path
    raise SystemExit("找不到 ft-app.exe，请先构建或用 --exe 指定。")


def stage_exe(exe, base):
    """把 exe 放进带 bin/mozjpeg 的目录，模拟发布包布局。

    程序按「exe 所在目录 / bin」找 mozjpeg；直接跑 target\release 下的 exe
    会回退到内置编码器，压缩结果与 Python 没有可比性。
    """
    if os.path.isdir(os.path.join(os.path.dirname(exe), "bin", "mozjpeg")):
        return exe
    stage = os.path.join(base, "_stage")
    os.makedirs(stage, exist_ok=True)
    target = os.path.join(stage, "FileToolbox-Rust.exe")
    if not os.path.isfile(target) or os.path.getmtime(target) < os.path.getmtime(exe):
        shutil.copy2(exe, target)
        source_bin = os.path.join(REPO, "bin")
        if os.path.isdir(source_bin):
            shutil.copytree(source_bin, os.path.join(stage, "bin"), dirs_exist_ok=True)
    return target


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe")
    parser.add_argument("--only", help="只跑指定页码，逗号分隔")
    parser.add_argument("--keep", action="store_true", help="保留临时目录")
    parser.add_argument("--verbose", action="store_true")
    options = parser.parse_args()

    exe = find_exe(options.exe)
    wanted = None
    if options.only:
        wanted = {int(item) for item in options.only.split(",") if item.strip()}

    base = tempfile.mkdtemp(prefix="ft_diff_")
    exe = stage_exe(exe, base)
    print(f"Rust  : {exe}")
    print(f"临时区: {base}")
    print()

    failures = 0
    ran = 0
    for case in CASES:
        if wanted and case["page"] not in wanted:
            continue
        ran += 1
        slug = f"p{case['page']}_{abs(hash(case['name'])) % 10000:04d}"
        # 两侧样本根目录用同样的叶子名：② 会把根目录名写进文件名，
        # 名字不同会被误判成差异（顺便覆盖中文目录名）。
        rust_dir = os.path.join(base, slug, "rust", "样本")
        py_dir = os.path.join(base, slug, "python", "样本")
        os.makedirs(rust_dir)
        os.makedirs(py_dir)

        files, folders, mtimes = case["tree"]()
        write_tree(rust_dir, files, folders, mtimes)
        write_tree(py_dir, files, folders, mtimes)

        error = None
        try:
            run_python(case, py_dir)
        except Exception:
            error = "Python 侧异常：\n" + traceback.format_exc()

        case_view = dict(case)
        case_view["args"] = case.get("rust_args", {})
        code, ok, result, body = run_rust(exe, case_view, rust_dir, base)
        if error is None and not ok:
            error = f"Rust 侧失败（exit={code}）：{result}"

        problems = []
        if error is None:
            problems = diff_snapshots(
                snapshot(rust_dir), snapshot(py_dir), case.get("ignore_content", ())
            )

        if error or problems:
            failures += 1
            print(f"[FAIL] {case['name']}")
            if error:
                print("       " + error.replace("\n", "\n       ").rstrip())
            for item in problems[:12]:
                print("       - " + item)
            if len(problems) > 12:
                print(f"       ... 还有 {len(problems) - 12} 处差异")
            if options.verbose and body:
                for line in body[-8:]:
                    print("       | " + line)
            print(f"       现场：{os.path.join(base, slug)}")
        else:
            print(f"[ OK ] {case['name']}")

    # ㉑ 哈希库互操作
    if not wanted or 21 in wanted:
        ran += 1
        problems = run_hashscan_interop(exe, base)
        if problems:
            failures += 1
            print("[FAIL] ㉑ 哈希库互操作（Rust 建档 → Python 读库）")
            for item in problems:
                print("       - " + item)
        else:
            print("[ OK ] ㉑ 哈希库互操作（Rust 建档 → Python 读库）")

    # ⑳ 跨实现互操作（不是并行跑，而是 A 备份 B 恢复）
    if not wanted or 20 in wanted:
        ran += 1
        problems = run_interop(exe, base)
        if problems:
            failures += 1
            print("[FAIL] ⑳ ReSoBackup 互操作（Python ⇄ Rust）")
            for item in problems:
                print("       - " + item)
        else:
            print("[ OK ] ⑳ ReSoBackup 互操作（Python ⇄ Rust）")

    print()
    print(f"共 {ran} 个用例，失败 {failures} 个。")
    if not options.keep and failures == 0:
        shutil.rmtree(base, ignore_errors=True)
    else:
        print(f"保留现场：{base}")
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.exit(main())
