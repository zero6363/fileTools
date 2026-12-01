#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""生成基准语料（只写 bench/_pristine，可重复执行，已存在则跳过）。

语料全部放在 D:\\code\\fileTools\\bench\\_pristine\\<数据集>：
    flat5k    5,000 个文件（8 KB 左右，jpg/txt/png/bin 混排）
    tree10k   10,000 个文件，100 个叶子目录，含同名冲突文件
    empty6k   6,000 个空目录（两层嵌套）
    text3k    3,000 个 16 KB 的 txt（首行是标题，供 ⑱ 用）
    srt1500   1,500 个 srt 字幕
    webp300   300 张 1000x750 webp（供 ⑫ WebP→JPG）
    img300    300 张 1200x900 jpg（供 ⑮ 生成 MD）
    hash2k    2,000 个 512 KB 文件 = 1 GB（供 ㉑ 哈希扫描）
"""

import os
import random
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
# 语料放系统临时盘：D:\code 目录受 Windows 搜索索引 / 安全软件拖累，
# 同样 5000 次改名要 9~40 s，而 %TEMP% 只要 4 s，差距全在环境不在代码。
BASE = os.environ.get("FTBENCH_HOME") or os.path.join(tempfile.gettempdir(), "ftbench")
ROOT = os.path.join(BASE, "_pristine")


def reset_dir(path):
    if os.path.isdir(path):
        shutil.rmtree(path, ignore_errors=True)
    os.makedirs(path, exist_ok=True)


def report(name, files, size_bytes):
    print("[corpus] %-10s %6d 个文件  %8.1f MB" % (name, files, size_bytes / 1048576))


# ---------------------------------------------------------------- flat5k
def make_flat5k():
    base = os.path.join(ROOT, "flat5k")
    if os.path.isdir(base) and len(os.listdir(base)) == 5000:
        return
    reset_dir(base)
    block = os.urandom(8192)
    kinds = [
        (".jpg", 1500),
        (".txt", 2000),
        (".png", 1000),
        (".bin", 500),
    ]
    index = 0
    total = 0
    for ext, count in kinds:
        for _ in range(count):
            index += 1
            payload = str(index).encode() + block[8:]
            with open(os.path.join(base, "IMG_%05d%s" % (index, ext)), "wb") as handle:
                handle.write(payload)
            total += len(payload)
    report("flat5k", index, total)


# ---------------------------------------------------------------- tree10k
def make_tree10k():
    base = os.path.join(ROOT, "tree10k")
    if os.path.isdir(base):
        leaves = sum(1 for _ in os.scandir(base))
        if leaves == 100:
            return
    reset_dir(base)
    block = os.urandom(4096)
    total = 0
    for leaf in range(100):
        leaf_dir = os.path.join(base, "d%03d" % leaf, "sub", "deep")
        os.makedirs(leaf_dir, exist_ok=True)
        for index in range(100):
            if index == 0:
                name = "same.txt"          # 每个叶子目录都有同名文件，逼出「重名改名」分支
            else:
                name = "f%03d.bin" % index
            payload = bytes([leaf, index]) + block[2:]
            with open(os.path.join(leaf_dir, name), "wb") as handle:
                handle.write(payload)
            total += len(payload)
    report("tree10k", 10000, total)


# ---------------------------------------------------------------- empty6k
def make_empty6k():
    base = os.path.join(ROOT, "empty6k")
    if os.path.isdir(base):
        groups = sum(1 for _ in os.scandir(base))
        if groups == 60:
            return
    reset_dir(base)
    for group in range(60):
        group_dir = os.path.join(base, "g%02d" % group)
        os.makedirs(group_dir, exist_ok=True)
        for index in range(100):
            os.makedirs(os.path.join(group_dir, "e%03d" % index, "inner"), exist_ok=True)
    report("empty6k", 6600, 0)


# ---------------------------------------------------------------- text3k
def make_text3k():
    base = os.path.join(ROOT, "text3k")
    if os.path.isdir(base) and len(os.listdir(base)) == 3000:
        return
    reset_dir(base)
    body = ("这是一段用于测试的中文正文，混合 English words 与数字 1234567890。\n" * 400)
    total = 0
    for index in range(3000):
        title = "第 %04d 篇 标题：测试文本" % index
        text = title + "\n" + body
        payload = text.encode("utf-8")[:16 * 1024]
        with open(os.path.join(base, "doc_%04d.txt" % index), "wb") as handle:
            handle.write(payload)
        total += len(payload)
    report("text3k", 3000, total)


# ---------------------------------------------------------------- srt1500
def make_srt1500():
    base = os.path.join(ROOT, "srt1500")
    if os.path.isdir(base) and len(os.listdir(base)) == 1500:
        return
    reset_dir(base)
    total = 0
    for index in range(1500):
        lines = []
        for cue in range(20):
            start = cue * 3
            lines.append("%d\n00:%02d:%02d,000 --> 00:%02d:%02d,900\n字幕文本 %d-%d\n" % (
                cue + 1, start // 60, start % 60, start // 60, start % 60 + 1, index, cue))
        payload = "".join(lines).encode("utf-8")
        with open(os.path.join(base, "movie_%04d.srt" % index), "wb") as handle:
            handle.write(payload)
        total += len(payload)
    report("srt1500", 1500, total)


# ---------------------------------------------------------------- 图片
def _noise_image(size, mode="RGB"):
    from PIL import Image

    width, height = size
    grey = Image.effect_noise(size, 48).convert("L")
    image = Image.merge("RGB", (grey, grey.point(lambda v: v // 2), grey.point(lambda v: 255 - v)))
    return image


def make_webp300():
    base = os.path.join(ROOT, "webp300")
    if os.path.isdir(base) and len(os.listdir(base)) == 300:
        return
    reset_dir(base)
    from PIL import Image

    total = 0
    for index in range(300):
        image = _noise_image((1000, 750))
        path = os.path.join(base, "pic_%03d.webp" % index)
        image.save(path, "WEBP", quality=80)
        total += os.path.getsize(path)
    report("webp300", 300, total)


def make_img300():
    base = os.path.join(ROOT, "img300")
    if os.path.isdir(base) and len(os.listdir(base)) == 300:
        return
    reset_dir(base)
    total = 0
    for index in range(300):
        image = _noise_image((1200, 900))
        path = os.path.join(base, "photo_%03d.jpg" % index)
        image.save(path, "JPEG", quality=85)
        total += os.path.getsize(path)
    report("img300", 300, total)


# ---------------------------------------------------------------- hash2k
def make_hash2k():
    base = os.path.join(ROOT, "hash2k")
    if os.path.isdir(base) and len(os.listdir(base)) == 2000:
        return
    reset_dir(base)
    block = os.urandom(512 * 1024)
    total = 0
    for index in range(2000):
        payload = index.to_bytes(4, "little") + block[4:]
        with open(os.path.join(base, "blob_%04d.bin" % index), "wb") as handle:
            handle.write(payload)
        total += len(payload)
    report("hash2k", 2000, total)


def main():
    random.seed(20261130)
    os.makedirs(ROOT, exist_ok=True)
    make_flat5k()
    make_tree10k()
    make_empty6k()
    make_text3k()
    make_srt1500()
    make_webp300()
    make_img300()
    make_hash2k()
    print("[corpus] 完成：%s" % ROOT)


if __name__ == "__main__":
    sys.exit(main())
