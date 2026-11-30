# -*- coding: utf-8 -*-
"""⑫ 图片压缩（移植自 image_compressor）
mozjpeg 静态二进制随包分发（bin/mozjpeg/），Pillow(libjpeg-turbo) 为备选编码器"""
import logging
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
import tkinter as tk
from tkinter import filedialog, messagebox
from . import ui, ui as ttk
from .theme import FONTS

from . import config
from .common import (APP_TITLE, BgJob, _module_available, add_table_hscroll,
                     app_data_roots, clean_path, clear_log, make_log_panel,
                     make_tip, natural_key, paste_path_to, run_task,
                     setup_tree_columns)
from .theme import COLOR


# ⑫ 图片压缩（移植自 image_compressor）
# mozjpeg 静态二进制随包分发（bin/mozjpeg/），Pillow(libjpeg-turbo) 为备选编码器
# ============================================================

COMPRESS_IMAGE_EXTS = {'.jpg', '.jpeg', '.png', '.webp', '.bmp', '.tif', '.tiff'}

# 处理结果分类（底部筛选按钮的顺序，"全部"固定在最前）
RESULT_CATS = ("压缩成功", "变大", "通过", "动图", "只读", "失败", "未处理")
FILTER_KEYS = ("全部",) + RESULT_CATS


def skip_category(msg):
    """把「跳过·xxx」原因映射到底部筛选分类。

    · 动图 / 只读：各自单独一类；
    · 体积更大 → 变大；
    · 其余（质量已达标 / 体积未变小）→ 通过：原图本就是最优，保留原图。
    """
    if "动图" in msg:
        return "动图"
    if "只读" in msg:
        return "只读"
    if "更大" in msg:
        return "变大"
    return "通过"


def skip_label(msg):
    """跳过原因 → 「节省」列的短文案。"""
    if "动图" in msg:
        return "跳过·动图"
    if "只读" in msg:
        return "跳过·只读"
    if "更大" in msg:
        return "变大"
    if "质量" in msg:
        return "通过·质量达标"
    return "通过·未变小"


def _tool_base_dir():
    """工具箱自身所在目录（exe 时为 exe 所在目录）"""
    if getattr(sys, "frozen", False):
        return os.path.dirname(sys.executable)
    return os.path.dirname(os.path.abspath(__file__))


def _bundled(rel):
    """资源定位（onedir / onefile / 源码 三态通用）：
    PyInstaller 打包后资源在 _internal（onedir）或 _MEIPASS（onefile），
    源码运行在项目根；统一按候选根探测第一个存在的文件。"""
    roots = app_data_roots()
    for root in roots:
        p = os.path.join(root, rel)
        if os.path.isfile(p):
            return p
    return os.path.join(roots[0], rel)


MOZ_CJPEG = _bundled(os.path.join("bin", "mozjpeg", "cjpeg.exe"))
MOZ_JPEGTRAN = _bundled(os.path.join("bin", "mozjpeg", "jpegtran.exe"))

# 配置统一存 toolbox_config.json 的 compress 分区（见 toolbox/config.py）
COMPRESS_LOG_PATH = os.path.join(_tool_base_dir(), "compressor.log")

clogger = logging.getLogger("imgpress")
clogger.propagate = False
clogger.setLevel(logging.INFO)
clogger.addHandler(logging.NullHandler())  # 默认不输出，由 setup_logging 控制

CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def setup_logging(enable_log, log_path=COMPRESS_LOG_PATH):
    """按开关挂载/移除文件日志。默认不创建也不写入日志文件。"""
    for h in list(clogger.handlers):
        if isinstance(h, logging.FileHandler):
            clogger.removeHandler(h)
            try:
                h.close()
            except Exception:
                pass
    if enable_log:
        try:
            fh = logging.FileHandler(log_path, encoding="utf-8")
            fh.setFormatter(logging.Formatter("%(asctime)s [%(levelname)s] %(message)s"))
            clogger.addHandler(fh)
            clogger.info("日志已开启: %s", log_path)
        except Exception:
            pass


class SkipCompress(Exception):
    """主动跳过（如源文件只读），属于正常跳过而非错误"""

    def __init__(self, reason):
        super().__init__(reason)
        self.reason = reason


def load_compress_config():
    """读取记住的设置；不存在则返回默认（默认统一为 JPG）"""
    default = {
        'save_mode': 0,
        'outdir': '',
        'out_fmt': 1,            # 默认统一为 JPG
        'encoder': 0,            # 0=mozjpeg(默认, 体积更小) / 1=libjpeg-turbo
        'enable_compress': True,
        'keep_exif': True,
        'quality': 100,
        'multithread': True,
        'force': False,
        'enable_log': False,
        'collect_failed': False,
        'faildir': 'dist',
        'remember': True,
    }
    try:
        data = config.get_section("compress")
        if data:
            default.update({k: v for k, v in data.items() if k in default})
            clogger.info("已读取上一次设置")
    except Exception as e:
        clogger.warning("读取配置失败, 使用默认: %s", e)
    return default


def save_compress_config(options):
    if not options.get('remember', False):
        return
    try:
        config.set_section("compress", options)
        clogger.info("已保存设置到 %s", config.config_path())
    except Exception as e:
        clogger.warning("保存配置失败: %s", e)


# IJG 标准亮度量化矩阵 (Annex K)，用于由 DQT 反推质量
_STD_LUMA = [
    16, 11, 12, 14, 12, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26,
    58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51,
    87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81,
    104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98,
    112, 100, 103, 99,
]


def _ijg_table(q):
    """根据 IJG 算法生成质量 q 对应的亮度量化表

    结果只有 100 种，缓存起来：以前每估一张图都要重算 100 个表
    （3000 张 = 30 万次表构造），光这一步就占导入耗时的六成。
    """
    cached = _IJG_CACHE.get(q)
    if cached is not None:
        return cached
    s = 5000 // q if q < 50 else 200 - 2 * q
    table = [max(1, min(255, (v * s + 50) // 100)) for v in _STD_LUMA]
    _IJG_CACHE[q] = table
    return table


_IJG_CACHE = {}


def estimate_jpeg_quality(path):
    """解析 JPEG 的 DQT 量化表，估算质量(1-100)；非 JPEG 或解析失败返回 None"""
    try:
        with open(path, "rb") as f:
            head = f.read(65536)
    except OSError:
        return None
    if head[:2] != b"\xff\xd8":
        return None
    i = 2
    n = len(head)
    tables = []
    while i + 4 < n:
        if head[i] != 0xFF:
            i += 1
            continue
        marker = head[i + 1]
        i += 2
        if marker == 0xD9 or marker == 0xDA:  # 图像数据开始
            break
        if marker == 0xDB:  # DQT
            seg_len = (head[i] << 8) | head[i + 1]
            j = i + 2
            end = i + seg_len
            while j < end:
                pq_tq = head[j]
                precision = (pq_tq >> 4) & 0x0F
                j += 1
                count = 128 if precision else 64
                step = 2 if precision else 1
                table = []
                for k in range(0, count, step):
                    if j + step <= len(head):
                        if precision:
                            table.append((head[j] << 8) | head[j + 1])
                        else:
                            table.append(head[j])
                    j += step
                if len(table) == 64:
                    tables.append(table)
            i = end
        else:
            if i + 1 < n:
                seg_len = (head[i] << 8) | head[i + 1]
                i += seg_len
            else:
                break
    if not tables:
        return None
    t = tables[0]  # 取亮度表
    best_q, best_d = 1, None
    for q in range(1, 101):
        ref = _ijg_table(q)
        d = 0
        for a, b in zip(ref, t):
            diff = a - b
            d += diff * diff
        if best_d is None or d < best_d:
            best_d, best_q = d, q
            if d == 0:                 # 完全吻合，后面不用再比了
                break
    return best_q


def human_size(n):
    if n is None or n < 0:
        return "-"
    for unit in ('B', 'KB', 'MB', 'GB'):
        if n < 1024 or unit == 'GB':
            if unit == 'B':
                return f"{n} B"
            return f"{n:.1f} {unit}"
        n /= 1024.0


def collect_compress_images(path):
    """递归收集单个文件或文件夹下所有图片路径（同步版；界面导入走 iter_compress_files）"""
    return list(iter_compress_files(path))


def iter_compress_files(path):
    """逐个产出图片路径（生成器），子目录先按名称自然排序再进。

    做成生成器是为了让后台线程边遍历边交结果：几千张图的目录不必先攒齐
    一个大列表再交给界面，第一批可以立刻显示出来。
    """
    if os.path.isfile(path):
        if os.path.splitext(path)[1].lower() in COMPRESS_IMAGE_EXTS:
            yield path
        return
    if not os.path.isdir(path):
        return
    stack = [path]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                entries = list(it)
        except OSError:
            continue
        files, subdirs = [], []
        for e in entries:
            try:
                if e.is_dir(follow_symlinks=False):
                    subdirs.append(e.path)
                elif os.path.splitext(e.name)[1].lower() in COMPRESS_IMAGE_EXTS:
                    files.append(e.path)
            except OSError:
                continue
        for f in sorted(files, key=natural_key):
            yield f
        for d in sorted(subdirs, key=natural_key, reverse=True):
            stack.append(d)


_JPEQ_EXTS = (".jpg", ".jpeg", ".jpe", ".jfif")


def image_entry(fp):
    """读一张图加进列表所需的信息：(路径, 字节数, 估算质量)。
    只读文件头 64KB + stat，**必须在后台线程调用**（几千张卡的就是这里）。"""
    try:
        size = os.path.getsize(fp)
    except OSError:
        return None
    q = None
    if fp.lower().endswith(_JPEQ_EXTS):
        # 只有 JPEG 才有 DQT 量化表可估；PNG/WebP 去读一遍纯属浪费 IO
        q = estimate_jpeg_quality(fp)
    return fp, size, q


def _retry_read(func, src, attempts=3, delay=0.3):
    """对可能被其它进程临时锁定的读操作做有限重试"""
    last = None
    for _ in range(attempts):
        try:
            return func()
        except (OSError, PermissionError) as e:
            last = e
            clogger.warning("读取被拒, 重试中: %s | %s", src, e)
            time.sleep(delay)
    raise last


def _run_cmd(cmd):
    """执行外部命令，失败抛异常并附上 stderr；隐藏子进程控制台窗口"""
    r = subprocess.run(cmd, capture_output=True, creationflags=CREATE_NO_WINDOW)
    if r.returncode != 0:
        msg = r.stderr.decode('utf-8', 'replace').strip() or r.stdout.decode('utf-8', 'replace').strip()
        raise RuntimeError(f"{os.path.basename(cmd[0])} 失败({r.returncode}): {msg[:300]}")
    return r


def _real_format(src):
    """以真实内容为据判定格式（Pillow 读取文件头），避免 .jpg 实为其它格式"""
    from PIL import Image
    try:
        with _retry_read(lambda: Image.open(src), src) as im:
            return im.format
    except Exception as e:
        clogger.warning("无法识别图片格式: %s | %s", src, e)
        return None


def _is_readonly(path):
    """判断文件是否只读（无写入权限）：用于提前跳过避免覆盖写入失败"""
    try:
        if (os.stat(path).st_mode & 0o222) == 0:
            return True
        return not os.access(path, os.W_OK)
    except OSError:
        return False


def _is_animated(src):
    """判断是否为动图（多帧）。压缩会摊平成单帧从而丢失动画，故动图不压缩、直接跳过。

    JPEG 系没有动画，必须显式排除：手机双摄 / 景深照片是普通 JPG 里
    塞了一段 MPF 多画面数据（主图 + 景深图 / 预览图），Pillow 会把它
    识别成 MPO 格式、is_animated=True —— 以前就是因此把这类 JPG 误判
    成动图跳过的。多画面只压主画面即可，不算动图。
    """
    from PIL import Image
    try:
        with _retry_read(lambda: Image.open(src), src) as im:
            fmt = (im.format or "").upper()
            if fmt in ("JPEG", "MPO"):
                return False
            if getattr(im, 'is_animated', False):
                return True
            try:
                return getattr(im, 'n_frames', 1) > 1
            except Exception:
                return False
    except Exception as e:
        clogger.warning("无法判断是否为动图: %s | %s", src, e)
        return False


def _flatten(im, options):
    """去透明：RGBA/带透明 PNG 填白底后转 RGB"""
    from PIL import Image
    if im.mode in ('RGBA', 'LA') or (im.mode == 'P' and 'transparency' in im.info):
        bg = Image.new('RGB', im.size, (255, 255, 255))
        bg.paste(im, mask=im.convert('RGBA').split()[-1])
        return bg
    if im.mode not in ('L', 'RGB'):
        return im.convert('RGB')
    return im


def _make_ppm(src, options):
    """非 JPEG 源转 RGB 后存为临时 PPM，供 mozjpeg cjpeg 读取"""
    from PIL import Image
    fd, ppm = tempfile.mkstemp(suffix='.ppm')
    os.close(fd)
    try:
        with _retry_read(lambda: Image.open(src), src) as im:
            im = _flatten(im, options)
            im.save(ppm, 'PPM')
        return ppm
    except Exception:
        if os.path.exists(ppm):
            os.remove(ppm)
        raise


def _pillow_encode(src, options, tmp, target_q):
    """libjpeg-turbo 模式：用 Pillow 自带的 libjpeg-turbo 编码 JPEG"""
    from PIL import Image
    with _retry_read(lambda: Image.open(src), src) as im:
        im = _flatten(im, options)
        save_kw = dict(quality=target_q, optimize=True, progressive=True)
        if options['keep_exif']:
            exif = im.info.get('exif')
            icc = im.info.get('icc_profile')
            if exif:
                save_kw['exif'] = exif
            if icc:
                save_kw['icc_profile'] = icc
        im.save(tmp, 'JPEG', **save_kw)


def _compress_other(src, options, target, orig_size, existing_q, src_is_jpeg):
    """非 JPEG 目标（PNG/WebP/TIFF）压缩，沿用 Pillow 无损逻辑"""
    from PIL import Image
    tmp = target + ".tmp"
    try:
        with _retry_read(lambda: Image.open(src), src) as im:
            icc = im.info.get('icc_profile') if options['keep_exif'] else None
            fmt_map = {'.png': 'PNG', '.webp': 'WEBP', '.tif': 'TIFF', '.tiff': 'TIFF'}
            fmt = fmt_map.get(os.path.splitext(target)[1].lower())
            if fmt is None:
                return src, None, "不支持的格式", None
            save_kw = {}
            if fmt == 'PNG':
                save_kw.update(optimize=True)
                if icc:
                    save_kw['icc_profile'] = icc
            elif fmt == 'WEBP':
                if im.mode == 'P':
                    im = im.convert('RGBA')
                save_kw.update(quality=options['quality'] if options['enable_compress'] else 100,
                               method=6)
            elif fmt == 'TIFF':
                save_kw.update(compression='tiff_lzw')
            im.save(tmp, fmt, **save_kw)
        new_size = os.path.getsize(tmp)
        # 压缩后体积 >= 压缩前 -> 不替换，保留原图（适用于所有保存方式）
        if new_size >= orig_size:
            os.remove(tmp)
            msg = ("跳过·压缩后体积未变小" if new_size == orig_size
                   else "跳过·压缩后体积更大")
            clogger.info("跳过(压缩后未变小): %s (%d -> %d)", src, orig_size, new_size)
            return src, None, msg, None
        if os.path.abspath(tmp) != os.path.abspath(target) and os.path.exists(target):
            os.remove(target)
        os.replace(tmp, target)
    except Exception:
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except OSError:
                pass
        raise
    clogger.info("已压缩(非JPEG): %s -> %s (%d -> %d)", src, target, orig_size, new_size)
    return src, new_size, None, None


def _compress_inner(src, options):
    target, out_ext = _target_path_for(src, options)
    # 只读属性且需要原地覆盖该文件 -> 无法写入，直接跳过并提示
    if options['save_mode'] == 0 and os.path.abspath(target) == os.path.abspath(src) \
            and _is_readonly(src):
        raise SkipCompress("跳过·源文件为只读属性，无法覆盖写入")
    # 动图（多帧 GIF / 动画 WebP 等）：压缩会摊平为单帧、丢失动画，直接跳过
    if _is_animated(src):
        raise SkipCompress("跳过·动图（多帧动画）")
    clogger.info("开始处理: %s -> 目标格式 %s, 目标路径 %s", src, out_ext, target)
    orig_size = _retry_read(lambda: os.path.getsize(src), src)
    is_jpeg_target = out_ext.lower() in ('.jpg', '.jpeg')
    src_ext = os.path.splitext(src)[1].lower()
    real_fmt = _real_format(src)          # 以真实内容为据，避免 .jpg 实为其它格式导致 jpegtran 崩溃
    # MPO(多画面 JPEG)本质仍是 JPEG 流：按 JPEG 处理（估质量、走 jpegtran
    # 优化），而不是当成非 JPEG 再转一圈 PPM
    src_is_jpeg = real_fmt in ('JPEG', 'MPO')
    existing_q = estimate_jpeg_quality(src) if src_is_jpeg else None
    target_q = options['quality'] if options['enable_compress'] else 100
    encoder = options.get('encoder', 0)  # 0=mozjpeg(默认) / 1=libjpeg-turbo
    moz_ok = os.path.isfile(MOZ_CJPEG) and os.path.isfile(MOZ_JPEGTRAN)

    # 目标不是 JPEG：走 Pillow 原格式无损压缩
    if not is_jpeg_target:
        return _compress_other(src, options, target, orig_size, existing_q, src_is_jpeg)

    # ---- 目标为 JPEG ----
    # 跳过：源量化质量已低于目标质量，且未勾选强行 -> 再压也无益（只会变大或画质更差）
    if src_is_jpeg and existing_q is not None and not options['force'] \
            and existing_q < target_q:
        raise SkipCompress("跳过·源量化质量低于目标质量")

    ppm_tmp = None
    tmp = target + ".tmp"
    try:
        if encoder == 0 and moz_ok:
            # mozjpeg：cjpeg 按目标质量重编码（自带 Huffman 优化）
            try:
                if src_is_jpeg:
                    _run_cmd([MOZ_CJPEG, '-quality', str(target_q), '-optimize',
                              '-progressive', '-outfile', tmp, src])
                else:
                    ppm_tmp = _make_ppm(src, options)
                    _run_cmd([MOZ_CJPEG, '-quality', str(target_q), '-optimize',
                              '-progressive', '-outfile', tmp, ppm_tmp])
            except Exception as e:
                # cjpeg 失败且为 JPEG -> 回退 jpegtran 无损优化（更稳）
                if src_is_jpeg:
                    clogger.warning("cjpeg 重编码失败, 回退 jpegtran 无损优化: %s | %s", src, e)
                    _run_cmd([MOZ_JPEGTRAN, '-optimize', '-copy', 'all', '-outfile', tmp, src])
                else:
                    raise
        else:
            # libjpeg-turbo (Pillow 自带)；或 mozjpeg 二进制缺失时自动回退
            if encoder == 0 and not moz_ok:
                clogger.warning("mozjpeg 二进制缺失，本次回退 libjpeg-turbo: %s", src)
            _pillow_encode(src, options, tmp, target_q)

        new_size = os.path.getsize(tmp)
        # 跳过：压缩后体积 >= 压缩前 -> 不替换，保留原图
        if new_size >= orig_size:
            try:
                os.remove(tmp)
            except OSError:
                pass
            raise SkipCompress("跳过·压缩后体积未变小" if new_size == orig_size
                               else "跳过·压缩后体积更大")

        need_delete_src = (os.path.abspath(tmp) != os.path.abspath(target))
        if need_delete_src and os.path.exists(target):
            os.remove(target)
        os.replace(tmp, target)
    except SkipCompress:
        raise
    except Exception:
        # 任何异常都要清理临时文件，避免残留 .tmp
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except OSError:
                pass
        raise
    finally:
        if ppm_tmp and os.path.exists(ppm_tmp):
            try:
                os.remove(ppm_tmp)
            except OSError:
                pass

    # 统一为 JPG 且覆盖原图时，旧扩展名文件（如 .png）应被删除
    if options['save_mode'] == 0 and os.path.abspath(target) != os.path.abspath(src) \
            and os.path.exists(src):
        try:
            os.remove(src)
            clogger.info("删除原文件: %s", src)
        except OSError as e:
            clogger.warning("删除原文件失败 %s: %s", src, e)

    clogger.info("已压缩: %s -> %s (%d -> %d 字节)", src, target, orig_size, new_size)
    return src, new_size, None, target_q


def compress_one(src, options):
    try:
        return _compress_inner(src, options)
    except SkipCompress as e:
        clogger.info("跳过: %s | %s", src, e.reason)
        return src, None, e.reason, None
    except Exception as e:
        clogger.exception("压缩失败: %s | %s", src, e)
        return src, None, f"{type(e).__name__}: {e}", None


def _collect_failed(src, options):
    """把压缩失败的原文件复制到 dist（或自定义）文件夹，便于排查"""
    if not options.get('collect_failed'):
        return
    try:
        d = options.get('faildir') or 'dist'
        if os.path.isabs(d):
            target_dir = d
        else:
            target_dir = os.path.join(os.path.dirname(os.path.abspath(src)), d)
        os.makedirs(target_dir, exist_ok=True)
        base = os.path.basename(src)
        dst = os.path.join(target_dir, base)
        if os.path.abspath(dst) == os.path.abspath(src):
            return
        if os.path.exists(dst):
            stem, ext = os.path.splitext(base)
            i = 1
            while os.path.exists(dst):
                dst = os.path.join(target_dir, f"{stem}_{i}{ext}")
                i += 1
        shutil.copy2(src, dst)
        clogger.info("失败文件已复制至: %s", dst)
    except Exception as e:
        clogger.warning("复制失败文件出错 %s: %s", src, e)


def _avoid_collision(target, src, root, ext):
    """当目标路径已存在且不是源文件自身时，自动加 _2/_3 重命名"""
    if os.path.abspath(target) == os.path.abspath(src) or not os.path.exists(target):
        return target
    parent = os.path.dirname(target)
    base = os.path.basename(target)
    stem, _ = os.path.splitext(base)
    i = 2
    while True:
        cand = os.path.join(parent, f"{stem}_{i}{ext}")
        if not os.path.exists(cand):
            return cand
        i += 1


def _target_path_for(src, options):
    mode = options['save_mode']
    root, ext = os.path.splitext(src)
    src_ext = ext.lower()
    # 统一为 JPG：除 JPEG 外全部改成 .jpg
    if options['out_fmt'] == 1 and src_ext not in ('.jpg', '.jpeg'):
        ext = '.jpg'
    if mode == 0:
        # 覆盖时，若统一 JPG 导致扩展名变化，目标文件名也要改
        target = (root + ext) if ext.lower() != src_ext else src
    elif mode == 1:
        target = root + "_压缩" + ext
    else:
        outdir = options['outdir']
        os.makedirs(outdir, exist_ok=True)
        target = os.path.join(outdir, os.path.basename(root) + ext)
    return _avoid_collision(target, src, root, ext), ext


def _size_of(text):
    try:
        if text.endswith('KB'):
            return float(text[:-2]) * 1024
        if text.endswith('MB'):
            return float(text[:-2]) * 1024 ** 2
        if text.endswith('GB'):
            return float(text[:-3]) * 1024 ** 3
        if text.endswith('B'):
            return float(text[:-1])
    except ValueError:
        pass
    return None


class CompressOptionsDialog(ui.Toplevel):
    """图片压缩操作选项对话框"""

    def __init__(self, master, options):
        super().__init__(master)
        self.options = options
        self.result = None
        self.title("操作选项")
        self.resizable(False, False)
        self.transient(master)
        self.grab_set()

        pad = dict(padx=10, pady=4)

        # ---- 保存路径 ----
        box1_card, box1 = ui.make_card(self, "保存路径")
        box1_card.pack(fill="x", **pad)
        self.var_save_mode = tk.IntVar(value=options['save_mode'])
        for val, text in ((0, "覆盖原图"), (1, "原路径重命名"), (2, "保存到指定路径")):
            ttk.Radiobutton(box1, text=text, variable=self.var_save_mode,
                            value=val, command=self._pick_dir_state).pack(side="left", padx=8, pady=6)
        row = ui.Frame(box1)
        row.pack(fill="x", padx=8, pady=(0, 6))
        self.var_outdir = tk.StringVar(value=options.get('outdir', '') or '')
        self.ent_outdir = ttk.Entry(row, textvariable=self.var_outdir, width=32, state="disabled")
        self.ent_outdir.pack(side="left", fill="x", expand=True)
        self.btn_paste = ui.Button(row, text="粘贴", width=6, state="disabled",
                                   command=lambda: paste_path_to(self.var_outdir))
        self.btn_paste.pack(side="left", padx=(6, 0))
        self.btn_pick = ui.Button(row, text="浏览…", width=8, command=self._pick_dir, state="disabled")
        self.btn_pick.pack(side="left", padx=(6, 0))
        ui.Label(box1, text="说明：执行覆盖操作不可逆，请确认已备份。",
                  foreground=COLOR["text_muted"]).pack(anchor="w", padx=8, pady=(0, 6))

        # ---- 压缩设置 ----
        box2_card, box2 = ui.make_card(self, "压缩设置")
        box2_card.pack(fill="x", **pad)
        row2 = ui.Frame(box2)
        row2.pack(fill="x", padx=8, pady=6)
        self.var_enable = tk.BooleanVar(value=options.get('enable_compress', True))
        ttk.Checkbutton(row2, text="设置图片压缩", variable=self.var_enable).pack(side="left")
        self.var_keep_exif = tk.BooleanVar(value=options.get('keep_exif', True))
        ttk.Checkbutton(row2, text="保留 Exif", variable=self.var_keep_exif).pack(side="left", padx=(20, 0))

        row_enc = ui.Frame(box2)
        row_enc.pack(fill="x", padx=8, pady=(0, 6))
        ui.Label(row_enc, text="编码器：").pack(side="left")
        self.var_encoder = tk.IntVar(value=options.get('encoder', 0))
        ttk.Radiobutton(row_enc, text="mozjpeg (默认·体积更小)", variable=self.var_encoder,
                        value=0).pack(side="left", padx=(8, 0))
        ttk.Radiobutton(row_enc, text="libjpeg-turbo", variable=self.var_encoder,
                        value=1).pack(side="left", padx=(12, 0))

        # 失败收集
        box_fail_card, box_fail = ui.make_card(self, "压缩失败收集")
        box_fail_card.pack(fill="x", **pad)
        self.var_collect = tk.BooleanVar(value=options.get('collect_failed', False))
        ttk.Checkbutton(box_fail, text="压缩失败的文件复制到",
                        variable=self.var_collect).pack(side="left", padx=8, pady=6)
        self.var_faildir = tk.StringVar(value=options.get('faildir', 'dist') or 'dist')
        ttk.Entry(box_fail, textvariable=self.var_faildir, width=26).pack(side="left", padx=4, pady=6)
        ui.Button(box_fail, text="粘贴", width=5,
                  command=lambda: paste_path_to(self.var_faildir)).pack(
            side="left", padx=(0, 4), pady=6)
        ui.Label(box_fail, text="（相对源文件目录或绝对路径）", foreground=COLOR["text_muted"]).pack(side="left", pady=6)

        box_fmt_card, box_fmt = ui.make_card(self, "结果格式")
        box_fmt_card.pack(fill="x", **pad)
        self.var_out_fmt = tk.IntVar(value=options.get('out_fmt', 1))
        ttk.Radiobutton(box_fmt, text="保持原格式", variable=self.var_out_fmt,
                        value=0).pack(side="left", padx=8, pady=6)
        ttk.Radiobutton(box_fmt, text="统一为 JPG", variable=self.var_out_fmt,
                        value=1).pack(side="left", padx=8, pady=6)
        ui.Label(box_fmt, text="统一为 JPG 时，PNG/WebP/TIFF/BMP 均按质量重压缩为 JPEG",
                  foreground=COLOR["text_muted"]).pack(anchor="w", padx=8, pady=(0, 6))

        box3_card, box3 = ui.make_card(self, "图片质量")
        box3_card.pack(fill="x", **pad)
        qrow = ui.Frame(box3)
        qrow.pack(fill="x", padx=10, pady=(4, 0))
        ui.Label(qrow, text="低").pack(side="left")
        self.var_quality = tk.IntVar(value=options.get('quality', 100))
        self.qscale = ttk.Scale(qrow, from_=50, to=100, orient="horizontal",
                                variable=self.var_quality, command=self._qlabel)
        self.qscale.pack(side="left", fill="x", expand=True, padx=8)
        ui.Label(qrow, text="高").pack(side="left")
        self.qlabel = ui.Label(qrow, text="", width=5)
        self.qlabel.pack(side="left", padx=(10, 0))
        self._qlabel()
        ui.Label(box3, text="说明：默认 mozjpeg 对 JPEG 做无损优化（Huffman 重排，画质不变、体积更小）；\n"
                             "质量滑条调低才触发有损重编码；PNG / TIFF 始终无损压缩。",
                  foreground=COLOR["text_muted"]).pack(anchor="w", padx=10, pady=(0, 6))

        # ---- 其他 ----
        box4 = ui.Frame(self)
        box4.pack(fill="x", **pad)
        self.var_thread = tk.BooleanVar(value=options.get('multithread', True))
        ttk.Checkbutton(box4, text="多线程", variable=self.var_thread).pack(side="left")
        self.var_remember = tk.BooleanVar(value=options.get('remember', True))
        ttk.Checkbutton(box4, text="记住本次设置", variable=self.var_remember).pack(side="left", padx=(20, 0))
        self.var_force = tk.BooleanVar(value=options.get('force', False))
        ttk.Checkbutton(box4, text="强行再次压缩", variable=self.var_force).pack(side="left", padx=(20, 0))
        self.var_log = tk.BooleanVar(value=options.get('enable_log', False))
        ttk.Checkbutton(box4, text="开启日志（compressor.log）", variable=self.var_log).pack(side="left", padx=(20, 0))

        btnrow = ui.Frame(self)
        btnrow.pack(fill="x", padx=10, pady=10)
        # 与系统 messagebox 统一：主操作（确定）在左，取消在右
        btn_cancel = ui.Button(btnrow, text="取消", command=self.destroy, width=10)
        btn_cancel.pack(side="right", padx=6)
        btn_ok = ui.Button(btnrow, text="确定", command=self._ok, width=10)
        btn_ok.pack(side="right")
        # 回车 / 空格默认「取消」（焦点在别的按钮上就触发那个）；输入框里空格照常输入。
        ui.bind_dialog_keys(self, btn_cancel, (btn_cancel, btn_ok))

        self._pick_dir_state()
        self.protocol("WM_DELETE_WINDOW", self.destroy)
        self.update_idletasks()
        self._center()

    def _center(self):
        """相对 master（主窗口）居中，并防止超出屏幕（统一走 ui.center_window）"""
        try:
            ui.center_window(self, parent=self.master)
        except Exception:
            pass

    def _qlabel(self, *_):
        self.qlabel.config(text=f"{self.var_quality.get()}%")

    def _pick_dir_state(self):
        if self.var_save_mode.get() == 2:
            self.ent_outdir.config(state="normal")
            self.btn_pick.config(state="normal")
            self.btn_paste.config(state="normal")
        else:
            self.ent_outdir.config(state="disabled")
            self.btn_pick.config(state="disabled")
            self.btn_paste.config(state="disabled")

    def _pick_dir(self):
        d = filedialog.askdirectory(parent=self, title="选择保存目录")
        if d:
            self.var_outdir.set(os.path.normpath(d))

    def _ok(self):
        if self.var_save_mode.get() == 2 and not self.var_outdir.get().strip():
            messagebox.showwarning("提示", "请先选择保存目录。", parent=self)
            return
        self.result = {
            'save_mode': self.var_save_mode.get(),
            'outdir': self.var_outdir.get().strip(),
            'out_fmt': self.var_out_fmt.get(),
            'encoder': self.var_encoder.get(),
            'enable_compress': self.var_enable.get(),
            'keep_exif': self.var_keep_exif.get(),
            'quality': int(self.var_quality.get()),
            'multithread': self.var_thread.get(),
            'force': self.var_force.get(),
            'collect_failed': self.var_collect.get(),
            'faildir': self.var_faildir.get().strip() or 'dist',
            'enable_log': self.var_log.get(),
            'remember': self.var_remember.get(),
        }
        self.destroy()


# ============================================================


# ⑫ 图片压缩标签页 UI
# ============================================================

def build_compress_tab(parent, app=None):
    parent.grid_columnconfigure(0, weight=1)
    parent.grid_rowconfigure(1, weight=1)
    make_tip(parent, 0, "图片批量压缩：默认 mozjpeg 编码器（JPEG 走 Huffman 无损优化，画质不变体积更小），"
                        "备选 libjpeg-turbo；支持 JPEG/PNG/WebP/TIFF/BMP，可直接拖入文件或文件夹。",
             colspan=1, autowrap=True)

    options = load_compress_config()
    setup_logging(options.get('enable_log', False))
    state = {
        "compressing": False,
        "order": [],       # 全部行的 iid（含被筛选隐藏的行），即列表真实顺序
        "cats": {},        # iid -> 结果分类（None = 未处理）
        "attached": set(), # 当前挂在表格上的 iid（被筛选隐藏的行已 detach）
        "filter": "全部",
        "cat_counts": {k: 0 for k in RESULT_CATS},
    }

    # ---- 文件树 ----
    tree_frame = ui.Frame(parent)
    tree_frame.grid(row=1, column=0, columnspan=3, sticky="nsew", padx=6, pady=4)
    tree_frame.grid_rowconfigure(0, weight=1)
    tree_frame.grid_columnconfigure(0, weight=1)

    cols = ("name", "path", "size", "qval", "newsize", "saved")
    tree = ttk.Treeview(tree_frame, columns=cols, show="headings")
    headers = [("name", "图片名", 120, "w"),
               ("path", "路径", 200, "w"),
               ("size", "图片大小", 110, "e"),
               ("qval", "量化质量", 96, "e"),
               ("newsize", "压缩后大小", 120, "e"),
               ("saved", "节省", 110, "e")]
    # 大小列按「439.53 KB」实际宽度留足，高分屏下还会由
    # setup_tree_columns 按字体行高比例放大。
    min_widths = {"size": 100, "newsize": 100, "saved": 100}
    for cid, text, width, anchor in headers:
        tree.heading(cid, text=text)
        # 首次运行允许列拉伸填满窗口；用户拖动后由 setup_tree_columns
        # 固定列宽并记住，内容超宽时交给底部横向滚动条。
        tree.column(cid, width=width, minwidth=min_widths.get(cid, 50),
                    anchor=anchor)
    vsb = ttk.Scrollbar(tree_frame, orient="vertical", command=tree.yview)
    tree.configure(yscrollcommand=vsb.set)
    tree.grid(row=0, column=0, sticky="nsew")
    vsb.grid(row=0, column=1, sticky="ns")
    add_table_hscroll(tree, tree_frame, row=1, column=0)
    setup_tree_columns(tree, "compress.main")
    ttk.attach_tree_hover(tree)     # 路径列悬停看全文
    tree.tag_configure("done", foreground=COLOR["success"])
    tree.tag_configure("fail", foreground=COLOR["error"])
    tree.tag_configure("warn", foreground=COLOR["warning"])
    tree.tag_configure("pass", foreground=COLOR["text_muted"])

    # ---- 右键菜单：打开图片所在文件夹 / 打开图片 / 复制路径 ----
    def _selected_paths():
        return [tree.set(i, 'path') for i in tree.selection()
                if tree.set(i, 'path')]

    def open_selected_folder():
        """在资源管理器中打开图片所在文件夹并选中该图（同 ⑳ 哈希扫描页）"""
        paths = _selected_paths()
        if not paths:
            return
        p = paths[0]
        try:
            if os.path.isfile(p):
                subprocess.Popen(f'explorer /select,"{os.path.normpath(p)}"',
                                 creationflags=CREATE_NO_WINDOW)
            elif os.path.isdir(p):
                os.startfile(p)
            else:
                os.startfile(os.path.dirname(p) or ".")
        except Exception:
            try:
                os.startfile(os.path.dirname(p))
            except Exception:
                pass

    def open_selected_image():
        paths = _selected_paths()
        if paths and os.path.isfile(paths[0]):
            try:
                os.startfile(paths[0])
            except Exception:
                pass

    def copy_selected_paths():
        paths = _selected_paths()
        if not paths:
            return
        parent.clipboard_clear()
        parent.clipboard_append("\n".join(paths))

    ctx_menu = tk.Menu(tree, tearoff=0)
    ctx_menu.add_command(label="打开图片所在文件夹", command=open_selected_folder)
    ctx_menu.add_command(label="打开图片", command=open_selected_image)
    ctx_menu.add_separator()
    ctx_menu.add_command(label="复制图片路径", command=copy_selected_paths)

    def on_right_click(e):
        iid = tree.identify_row(e.y)
        if not iid:
            return                      # 空白区域不弹菜单
        if iid not in tree.selection():
            tree.selection_set(iid)
        try:
            ctx_menu.tk_popup(e.x_root, e.y_root)
        finally:
            ctx_menu.grab_release()

    tree.bind("<Button-3>", on_right_click)
    tree.bind("<Double-1>", lambda _e: open_selected_folder())

    # ---- 按钮行 ----
    frame_btn = ui.Frame(parent)
    frame_btn.grid(row=2, column=0, columnspan=3, sticky="ew", padx=6, pady=4)
    btn_add_files = ui.Button(frame_btn, text="添加图片", command=lambda: add_files_dialog())
    btn_add_files.pack(side="left")
    btn_add_dir = ui.Button(frame_btn, text="添加文件夹", command=lambda: add_folder_dialog())
    btn_add_dir.pack(side="left", padx=6)
    btn_options = ui.Button(frame_btn, text="操作选项", command=lambda: show_options())
    btn_options.pack(side="left")
    btn_compress = ui.Button(frame_btn, text="一键压缩", command=lambda: start_compress(),
                             bg=COLOR["accent"], fg=COLOR["text_on_accent"],
                             disabledforeground=COLOR["text_on_accent"],
                             activebackground=COLOR["accent_active"], activeforeground=COLOR["text_on_accent"],
                             font=FONTS["base"],
                             padx=12, pady=2, cursor="hand2")
    btn_compress.pack(side="right")
    btn_clear = ui.Button(frame_btn, text="清空列表", command=lambda: clear_list())
    btn_clear.pack(side="right", padx=6)

    # ---- 进度行 ----
    frame_prog = ui.Frame(parent)
    frame_prog.grid(row=3, column=0, columnspan=3, sticky="ew", padx=6, pady=(0, 6))
    frame_prog.grid_columnconfigure(0, weight=1)
    pbar = ttk.Progressbar(frame_prog, mode="determinate")
    pbar.grid(row=0, column=0, sticky="ew")
    label_status = ui.Label(frame_prog, text="就绪", width=46, anchor="e")
    label_status.grid(row=0, column=1, sticky="e", padx=(10, 0))

    # ---- 底部结果筛选：全部 / 压缩成功 / 变大 / 通过 / 动图 / 只读 / 失败 / 未处理 ----
    filter_bar = ui.Frame(parent)
    filter_bar.grid(row=4, column=0, columnspan=3, sticky="w", padx=6, pady=(0, 6))
    ui.Label(filter_bar, text="筛选：", auto_wrap=False,
             foreground=COLOR["text_secondary"]).pack(side="left")
    filter_btns = {}
    for _key in FILTER_KEYS:
        _b = ui.Button(filter_bar, text=_key, font=FONTS["sm"],
                       bg=COLOR["surface_alt"], fg=COLOR["text"],
                       activebackground=COLOR["border"])
        _b.pack(side="left", padx=(0, 5))
        _b.config(command=lambda k=_key: set_filter(k))
        filter_btns[_key] = _b

    # ---- 功能函数 ----
    def set_status(text):
        label_status.config(text=text)
        if app is not None and getattr(app, "status", None) is not None:
            app.status.config(text=f"图片压缩：{text}")

    def existing_paths():
        # 用 order 全量而不是 get_children()：被筛选隐藏的行也算已存在，
        # 不然筛选状态下再拖入同一文件夹会出现重复行
        return {tree.set(i, 'path') for i in state["order"]}

    def add_paths(paths):
        """把拖入 / 选择到的路径加进列表。

        展开文件夹、stat、读 JPEG 量化表全是磁盘 IO：几千张图放在主线程做，
        窗口就整块白掉、点哪都没反应。这里全部交给后台线程，主线程只负责
        把结果一批批插进表格 —— 导入期间窗口照样能拖动、能点按钮。
        """
        paths = [p for p in (paths or []) if p]
        if not paths:
            return
        if state.get("import_job") is not None:
            # 正在导入：先排队，等当前这批结束自动接着导，不打断也不丢
            state.setdefault("import_queue", []).extend(paths)
            set_status(f"正在导入…（另有 {len(state['import_queue'])} 项排队）")
            return

        existing = existing_paths()
        counter = {"n": 0, "bytes": 0}
        job = BgJob(
            parent,
            work=lambda j: _import_worker(j, paths, existing),
            on_item=lambda batch: _import_batch(batch, counter),
            on_done=lambda added: _import_done(added, counter),
            on_error=lambda exc: _import_failed(exc),
            interval=50, max_per_tick=4 * 40,      # 每 tick 最多 4 批（160 行）
        )
        state["import_job"] = job
        set_status("正在读取图片信息…")
        job.start()

    def _import_worker(job, paths, existing):
        """后台线程：展开目录 → stat + 估算质量 → 每 40 张交一批"""
        added = 0
        batch = []
        for p in paths:
            if job.cancelled:
                return added
            p = os.path.normpath(p)
            for fp in iter_compress_files(p):
                if job.cancelled:
                    return added
                key = os.path.normcase(fp)
                if key in existing:
                    continue
                info = image_entry(fp)
                if info is None:
                    continue
                existing.add(key)
                batch.append(info)
                added += 1
                if len(batch) >= 40:
                    job.report(batch)
                    batch = []
        if batch:
            job.report(batch)
        return added

    def _import_batch(batch, counter):
        """主线程：把一批图片插进表格（不重算全表，边导边看）"""
        added = 0
        new_iids = []
        for fp, size, q in batch:
            iid = tree.insert('', 'end',
                              values=(os.path.basename(fp), fp, human_size(size),
                                      str(q) if q is not None else "-", "-", "-"))
            state["order"].append(iid)
            state["cats"][iid] = None
            state["attached"].add(iid)
            state["cat_counts"]["未处理"] += 1
            new_iids.append(iid)
            counter["n"] += 1
            counter["bytes"] += size
            added += 1
        # 正在按分类查看时，新导入的都是「未处理」，不应出现在当前视图里
        if state["filter"] != "全部" and new_iids:
            try:
                tree.detach(*new_iids)
            except tk.TclError:
                pass
            state["attached"].difference_update(new_iids)
        if added:
            set_status(f"正在读取图片信息… 已添加 {len(state['order'])} 项，"
                       f"合计 {human_size(counter['bytes'])}")
            refresh_counts()

    def _import_done(added, counter):
        state["import_job"] = None
        queued = state.get("import_queue") or []
        state["import_queue"] = []
        if added:
            set_status(f"已添加 {added} 张图片")
        update_count()
        if queued:
            add_paths(queued)

    def _import_failed(exc):
        state["import_job"] = None
        state["import_queue"] = []
        update_count()
        messagebox.showerror("导入出错", f"读取图片时出错：\n{exc}")

    def add_files_dialog():
        files = filedialog.askopenfilenames(
            title="选择图片",
            filetypes=[("图片文件", "*.jpg *.jpeg *.png *.webp *.bmp *.tif *.tiff"),
                       ("所有文件", "*.*")])
        if files:
            add_paths(list(files))

    def add_folder_dialog():
        d = filedialog.askdirectory(title="选择文件夹")
        if d:
            # 目录展开也放后台：几万张图的盘走一遍 os.walk 要好几十秒
            add_paths([d])

    def clear_list():
        if state["compressing"]:
            messagebox.showwarning("提示", "正在压缩, 请等待完成后再操作。")
            return
        job = state.get("import_job")
        if job is not None:
            job.cancel()                 # 停掉还在跑的导入，别再往表里插
            state["import_job"] = None
        state["import_queue"] = []
        iids = list(state["order"])
        n = len(iids)
        if iids:
            tree.delete(*iids)           # 含被筛选隐藏的行，一并删掉
        state["order"].clear()
        state["cats"].clear()
        state["attached"].clear()
        for k in state["cat_counts"]:
            state["cat_counts"][k] = 0
        pbar['value'] = 0
        refresh_counts()
        update_count()
        set_status(f"已清空 {n} 项")

    def update_count():
        n = len(tree.get_children())
        total = 0
        for i in tree.get_children():
            s = tree.set(i, 'size')
            v = _size_of(s)
            if v:
                total += v
        set_status(f"共 {n} 项，合计 {human_size(total)}")

    # ---- 底部筛选 ----
    def refresh_counts():
        """刷新筛选按钮的条数与选中高亮（导入批次 / 每个压缩结果后调用）"""
        counts = state["cat_counts"]
        total = len(state["order"])
        for key, b in filter_btns.items():
            n = total if key == "全部" else counts.get(key, 0)
            txt = f"{key} {n}"
            on = (key == state["filter"])
            try:
                b.config(text=txt,
                         bg=COLOR["accent"] if on else COLOR["surface_alt"],
                         fg=COLOR["text_on_accent"] if on else COLOR["text"],
                         activebackground=(COLOR["accent_active"] if on
                                           else COLOR["border"]))
                # 文字带条数会变宽，按内容重算按钮宽度（CTk 宽度是建好的定值）
                b.configure(width=max(56, min(260,
                            ui._text_px(txt, FONTS["sm"]) + 34)))
            except Exception:
                pass

    def apply_filter():
        """按当前分类重建可见行：先全部摘下，再按列表原顺序挂回匹配的行"""
        cur = state["filter"]
        if cur == "全部" and len(state["attached"]) == len(state["order"]):
            refresh_counts()
            update_count()
            return
        visible = []
        for iid in state["order"]:
            # 未出结果的行 cats 里是 None，对应「未处理」分类
            cat = state["cats"].get(iid) or "未处理"
            if cur == "全部" or cat == cur:
                visible.append(iid)
        hidden = list(state["attached"])
        if hidden:
            try:
                tree.detach(*hidden)
            except tk.TclError:
                pass
        for iid in visible:
            try:
                tree.move(iid, "", "end")   # move 会把 detach 的行重新挂回
            except tk.TclError:
                pass
        state["attached"] = set(visible)
        refresh_counts()
        update_count()

    def set_filter(key):
        state["filter"] = key
        apply_filter()

    def _bump_cat(iid, cat):
        """行出结果：从未处理挪到对应分类的计数"""
        state["cats"][iid] = cat
        counts = state["cat_counts"]
        counts["未处理"] = max(0, counts["未处理"] - 1)
        counts[cat] = counts.get(cat, 0) + 1

    def _sync_visibility(iid, cat):
        """压缩进行中按当前筛选实时收放该行（worker 线程调用，与既有
        的表格直接更新保持同一线程模型）"""
        cur = state["filter"]
        attached = state["attached"]
        try:
            if cur == "全部" or cur == cat:
                if iid not in attached:
                    tree.move(iid, "", "end")
                    attached.add(iid)
            elif iid in attached:
                tree.detach(iid)
                attached.discard(iid)
        except tk.TclError:
            pass

    def show_options():
        # 每次打开都先同步本地(已保存)设置
        nonlocal options
        options = load_compress_config()
        setup_logging(options.get('enable_log', False))
        dlg = CompressOptionsDialog(parent, options)
        parent.wait_window(dlg)
        if dlg.result:
            options.update(dlg.result)
            setup_logging(options.get('enable_log', False))
            save_compress_config(options)
            set_status("操作选项已更新" + (" (已记住)" if options.get('remember') else ""))
        return dlg.result

    def toggle_buttons(enabled):
        st = "normal" if enabled else "disabled"
        for b in (btn_compress, btn_clear, btn_add_files, btn_add_dir, btn_options):
            b.config(state=st)

    def start_compress():
        if state["compressing"]:
            return
        if state.get("import_job") is not None:
            messagebox.showinfo("提示", "还在读取图片信息，等导入完成再开始压缩。")
            return
        # 压缩始终针对全量列表（筛选只是视图），不受当前分类视图影响
        items = list(state["order"])
        if not items:
            messagebox.showinfo("提示", "列表为空, 请先添加图片。")
            return
        # 每次压缩前先弹出操作选项(与本地设置同步)，取消则放弃本次压缩
        if show_options() is None:
            return
        if options['save_mode'] == 0:
            if not messagebox.askyesno(
                    "确认覆盖",
                    "当前保存方式为【覆盖原图】, 压缩后将直接替换原文件且不可恢复!\n\n确定继续?"):
                return
        state["compressing"] = True
        toggle_buttons(False)
        pbar['value'] = 0
        pbar['maximum'] = len(items)
        threading.Thread(target=compress_worker, args=(list(items),), daemon=True).start()

    def compress_worker(items):
        path2iid = {tree.set(i, 'path'): i for i in items}
        total = len(items)
        saved_bytes = 0
        run_n = {k: 0 for k in RESULT_CATS}   # 本轮各分类数量（区别于累计的筛选条数）

        def task(p):
            return compress_one(p, options)

        paths = [tree.set(i, 'path') for i in items]
        workers = min(8, (os.cpu_count() or 2)) if options['multithread'] else 1
        done = 0
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = {pool.submit(task, p): p for p in paths}
            for fut in as_completed(futures):
                p = futures[fut]
                done += 1
                try:
                    src, new_size, err, new_q = fut.result()
                except Exception as e:
                    src, new_size, err, new_q = p, None, str(e), None
                iid = path2iid.get(src)
                if iid:
                    vals = tree.item(iid, 'values')
                    qval = vals[3]
                    if err and err.startswith("跳过"):
                        cat = skip_category(err)
                        tag = "warn" if cat in ("动图", "只读", "变大") else "pass"
                        tree.item(iid, values=(vals[0], vals[1], vals[2], qval,
                                               vals[2], skip_label(err)),
                                  tags=(tag,))
                        run_n[cat] += 1
                    elif err:
                        cat, tag = "失败", "fail"
                        tree.item(iid, values=(vals[0], vals[1], vals[2], qval,
                                               "-", "失败"),
                                  tags=("fail",))
                        _collect_failed(p, options)
                        run_n[cat] += 1
                    elif new_size is None:
                        # 兜底：正常流程到不了（跳过/失败都带 err）
                        cat, tag = "通过", "pass"
                        tree.item(iid, values=(vals[0], vals[1], vals[2], qval,
                                               vals[2], "跳过"),
                                  tags=("pass",))
                        run_n[cat] += 1
                    else:
                        orig = _size_of(vals[2])
                        pct = (1 - new_size / orig) * 100 if orig else 0.0
                        cat, tag = "压缩成功", "done"
                        tree.item(
                            iid,
                            values=(vals[0], vals[1], vals[2],
                                    (str(new_q) if new_q is not None else qval),
                                    human_size(new_size),
                                    f"-{pct:.1f}%" if orig else "-"),
                            tags=("done",))
                        run_n[cat] += 1
                        saved_bytes += max(0, (orig or 0) - new_size)
                    _bump_cat(iid, cat)
                    _sync_visibility(iid, cat)
                parent.after(0, _progress, done, total)

        ok, fail = run_n["压缩成功"], run_n["失败"]
        msg = (f"完成: 压缩成功 {ok}  变大 {run_n['变大']}  通过 {run_n['通过']}  "
               f"动图 {run_n['动图']}  只读 {run_n['只读']}  失败 {fail}"
               f"  |  共节省 {human_size(saved_bytes)}")
        skipped = run_n["变大"] + run_n["通过"] + run_n["动图"] + run_n["只读"]
        if skipped or fail:
            detail = (f"压缩成功 {ok}  变大 {run_n['变大']}  通过 {run_n['通过']}"
                      f"  动图 {run_n['动图']}  只读 {run_n['只读']}  失败 {fail}\n\n"
                      "  · 变大：压缩后体积反而更大，已保留原图\n"
                      "  · 通过：质量已达标 / 压缩无收益，保留原图\n"
                      "  · 动图：多帧动画，压缩会丢失动画，未处理\n"
                      "  · 只读：文件为只读属性，未覆盖原图\n\n"
                      "可点击表格下方的分类按钮筛选查看。")
            if run_n["只读"]:
                detail += "\n\n『只读』的文件未覆盖原图，取消只读属性后可重新压缩。"
            parent.after(0, lambda t=detail: messagebox.showinfo("压缩完成 · 结果统计", t))
        parent.after(0, _done, msg)

    def _progress(done, total):
        pbar['value'] = done
        set_status(f"压缩中… {done}/{total}")
        refresh_counts()              # 筛选条数在主线程跟着进度走

    def _done(msg):
        state["compressing"] = False
        toggle_buttons(True)
        set_status(msg)
        pbar['value'] = pbar['maximum']
        refresh_counts()

    def on_drop(paths):
        """拖放回调：路径原样交给后台展开（这里绝不做目录遍历）"""
        if state["compressing"]:
            return
        add_paths(list(paths))

    refresh_counts()
    update_count()
    if app is not None:
        app.register_drop_handler(parent, on_drop)


# ============================================================
