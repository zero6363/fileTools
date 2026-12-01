# Python 版 vs Rust 版「文件工具箱」性能实测

> 测试日期：2026-11-30　对象：`文件工具箱.exe`（Python 3.15 + PyInstaller onefile，49 MB）与 `rust\dist\FileToolbox-Rust\FileToolbox-Rust.exe`（Slint，19 MB）
> 机器：i5-12400 / 16 GB / SATA SSD / Windows，Defender 实时防护开启（无法加白名单）
> 语料与工作区放在 `%TEMP%\ftbench`，结果与脚本在 `bench\`

## 一、先看结论

| 维度 | 赢家 | 差距 |
| --- | --- | --- |
| 启动到窗口可见 | **Rust** | 33 ms vs 3,472 ms（**105 倍**；源码跑 Python 也要 1,038 ms） |
| 常驻内存 | **Rust** | 4~9 MB vs 23~30 MB（打包 exe 峰值 47 MB） |
| 纯文本吞吐（3,000 个 16 KB 文件合并） | **Rust** | 1.8 s vs 29.8 s（**16 倍**） |
| 哈希扫描（1 GB / 2,000 个 512 KB 文件） | 平手 | 3.46 s vs 3.66 s（≈290 vs 275 MB/s） |
| 海量小文件改名 / 移动 / 删目录 | **Python** | Python 快 2.3~2.7 倍 |
| 扁平化（10,000 文件、大量重名） | **Python** | 15.3 s vs 143.2 s（**9.4 倍**） |
| WebP 转 JPG（1 MP 图） | **Python** | 0.08 s/张 vs 2.0 s/张（**25 倍**） |

一句话：**Rust 赢在启动、内存和"大块数据吞吐"；Python 赢在"海量小文件的元数据操作"**。后者不是语言的锅，是 Rust 版几处实现选错了系统调用，见第四节。

## 二、测法

- **处理场景**：同一份语料，Rust 走自带 `--cli`（1 起页码），Python 侧写了等价的 `bench/py_cli.py` 直接调用 `toolbox` 里的真实业务函数（不改业务代码）。每项跑 3 轮取中位数，两边交替先后，尽量抵消缓存影响。
- **启动场景**：`CreateProcess` 挂起 → 塞进 Job 对象 → 放行，轮询 `EnumWindows` 等到「属于该进程树的可见窗口」出现；打包 exe 是 PyInstaller onefile，窗口在子进程里，已按进程树匹配。
- **指标**：墙钟、CPU（Job 账本，含子进程）、峰值内存（`PeakJobMemoryUsed`）、磁盘读写字节（`Read/WriteTransferCount`）。
- **不比较输出是否一致**（按要求），只比速度。

## 三、结果

### 3.1 启动

| 场景 | 中位 | 范围 | 峰值内存 | 说明 |
| --- | ---: | ---: | ---: | --- |
| Python 解释器裸启动 `python -c pass` | 76 ms | 73–78 | 8.1 MB | 语言运行时底价 |
| Python 导入 toolbox 全部模块 | 455 ms | 432–457 | 25.6 MB | customtkinter + PIL + 全部页 |
| Python 源码启动 GUI（到窗口） | 1,038 ms | 1,000–1,123 | 34.7 MB | 455 ms 导入 + 建界面 |
| **文件工具箱.exe**（到窗口） | **3,472 ms** | 3,403–3,542 | 46.9 MB | onefile 每次解压：读 80 MB、写 93 MB |
| Rust CLI 空跑（到进程退出） | 94 ms | 92–98 | 3.4 MB | 口径是「到退出」，不是到窗口 |
| **FileToolbox-Rust.exe**（到窗口） | **33 ms** | 32–36 | 4.3 MB | 原生二进制，无解压 |

打包 exe 的 3.5 s 里有约 2.4 s 是 PyInstaller 单文件解压（93 MB 写入 `%TEMP%\_MEIxxxx`）。源码方式只要 1.0 s。

### 3.2 处理场景

倍数列为 **Rust ÷ Python**，大于 1 表示 Rust 更慢。

| # | 场景 | 数据量 | Python | Rust | 倍数 | Py 峰值 | Rust 峰值 |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| ① | 按数量分组（每组 200） | 5,000 个 / 39 MB | 5,269 ms | 12,431 ms | 2.36× | 23.4 MB | 3.9 MB |
| ⑥ | 序号重命名（全量，两阶段） | 5,000 个 | 8,237 ms | 20,385 ms | 2.47× | 28.2 MB | 7.3 MB |
| ⑦ | 名称前加文字 | 5,000 个 | 9,151 ms | 20,960 ms | 2.29× | 28.2 MB | 8.0 MB |
| ③ | 扁平化到根目录（含重名改名） | 10,000 个 / 39 MB | 15,273 ms | 143,246 ms | **9.38×** | 25.7 MB | 5.8 MB |
| ④ | 删除空文件夹 | 6,600 个（实际删 12,060） | 6,164 ms | 16,517 ms | 2.68× | 23.2 MB | 3.5 MB |
| ⑰ | TXT 合并 | 3,000 个 × 16 KB | 29,757 ms | **1,824 ms** | 0.06× | 234.6 MB | 258.7 MB |
| ⑱ | TXT 按首行重命名 | 3,000 个 | 32,996 ms | 31,245 ms | 0.95× | 50.1 MB | 4.3 MB |
| ㉑ | 哈希完整建档 | 2,000 个 / 1 GB | 3,662 ms | **3,463 ms** | 0.95× | 30.0 MB | 6.9 MB |
| ⑬ | WebP 转 JPG（质量 90） | 300 张 / 106 MB | 21,794 ms | ~590,000 ms | **~27×** | 41.0 MB | 9.0 MB |
| ⑮ | 图片生成 MD | 300 张 / 170 MB | 787 ms | 778 ms | 1.01× | 23.3 MB | 3.8 MB |
| ⑫ | 字幕清理（扫描） | 1,500 个 srt | 391 ms | 2,790 ms | 7.13× | 23.5 MB | 4.0 MB |

补充几个口径：

- **CPU 时间**和墙钟基本同量级。例如扁平化 Rust 140.3 s CPU / 143.2 s 墙钟——**时间全烧在内核态的逐文件系统调用上**，不是算力不够。
- **哈希**是唯一真正的 CPU 打满场景：1 GB 两边都 3.4~3.7 s，≈290 MB/s，SHA-256 本身成了上限，语言差异被抹平。
- **TXT 合并**两边峰值都在 235~260 MB（一次把 48 MB 文本堆在内存里），Rust 并未省内存。
- **WebP**：Rust 三轮里两轮中途退出（分别停在第 22 张和第 65 张，没有 RESULT 行、事件日志无崩溃记录），只有一轮跑完 300 张用了 587 s。另外做了 10 张图的对照：Rust 20.2 s / 21.1 s，Python 1.26 s / 1.25 s，都是 10/10 成功，**单张稳定在 2.0 s vs 0.08 s**。所以 27 倍这个数是可靠的，但 300 张规模下 Rust 版有稳定性问题，建议单独排查。
- **方差**：Defender 实时防护让同类操作在不同时间能差 2~5 倍。最典型是 TXT 首行重命名，Python 三轮 6.7 / 33.1 / 33.0 s。表里用的是中位数，判断趋势请看倍数而不是绝对值。

## 四、差距从哪来（逐个坐实）

### 4.1 扁平化 9.4 倍：`Path::exists()` 每次都在打开文件

`rust\crates\ft-app\src\flatten.rs` 里重名处理的写法是：

```rust
let mut candidate = final_path.clone();
while candidate.exists() {          // ← 每个候选名都完整 open 一次文件
    candidate = root.join(format!("{stem}_{index}{ext}"));
    index += 1;
}
```

Rust 的 `Path::exists()` 底层是 `fs::metadata()`，在 Windows 上要 `CreateFileW` 打开句柄再关；Python 的 `os.path.exists` 走的是轻量属性查询（`GetFileAttributesExW` 一类），不开文件。

微基准（同一台机器、同一个 10,000 项目录）：

| 调用 | 每次耗时 |
| --- | ---: |
| Rust `Path::exists()` | **0.289 ms** |
| Python `os.path.exists()` | **0.013 ms** |

差了 22 倍。而 tree10k 语料里 100 个叶子目录用的是同一套 100 个文件名，扁平化时每个名字要依次试 `_1`、`_2`……累计约 **49.5 万次** `exists()`。49.5 万 × 0.289 ms ≈ **143 s**——和实测的 143.2 s 完全对得上。

这也解释了为什么"文件越多、重名越多，慢得越离谱"：1,000 文件 3.7 s、2,500 文件 13.3 s、5,000 文件 40.9 s、10,000 文件 110 s，超线性增长。

### 4.2 改名类慢 2.3~2.7 倍：`fs::rename` 比 `os.rename` 贵

用最小程序（`rustc -O` 编译 30 行）在同样 5,000 个文件上对照：

| 调用 | 每次耗时 |
| --- | ---: |
| Rust `std::fs::rename` | **0.98 ms** |
| Python `os.rename` | **0.54 ms** |

Rust 的 `std::fs::rename` 走 `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)`（允许覆盖已存在目标）；`os.rename` 在 Windows 上禁止覆盖，走的是另一条更轻的调用。在当前杀软过滤驱动下差 1.8 倍，正好是三个改名场景 2.3~2.7 倍差距的主体（剩下是 `exists()` 预检查）。

### 4.3 TXT 合并慢 16 倍：Python 在循环里做字符串 `+=`

`toolbox\tab_docs.py:519`：

```python
for index, (fpath, fname) in enumerate(file_list):
    content = read_text_auto(fpath)
    block = f"===== 文件：{fname} 路径：{fpath} =====\n{content}"   # 每轮先复制一遍 16 KB 正文
    ...
    total_text += block          # 再把已累积的几十 MB 整体复制一遍
```

分阶段实测（3,000 个 16 KB 文件，同一进程内，两轮）：

| 阶段 | 第 1 轮 | 第 2 轮 |
| --- | ---: | ---: |
| `read_text_auto`（含 chardet 编码检测） | 4.30 s | 3.74 s |
| `total_text += block` | **30.25 s** | **24.71 s** |
| 等价改写为 `list.append` + `"".join(parts)` | 0.06 s | 0.08 s |

拼接就是主因：边加边复制，累计搬运约 72 GB。改成 append + join 后，整个合并的预期耗时降到 5 s 上下（读取仍占 4 s，其中 chardet 检测约 2.5 s）。Rust 那边是流式写盘，1.8 s。

### 4.4 WebP 慢 25 倍：纯 Rust 解码器 vs libwebp

Rust 的 `image` crate（`webp` feature）用的是纯 Rust 的 `image-webp`，解一张 1 MP 的 WebP 约 2.0 s；Python 走 Pillow 里的 libwebp，约 0.08 s。这不是语言差距，是**解码库差距**，换 `webp` crate（libwebp 绑定）或调用现成的 `cwebp/dwebp` 就能追平。

### 4.5 启动 105 倍：onefile 解压

`文件工具箱.exe` 每次启动都要把 49 MB 的包解到 `%TEMP%\_MEIxxxx`（实测读 80 MB、写 93 MB、峰值 47 MB），退出再删。Rust 是单个静态链接 exe，窗口 33 ms 就出来了。

## 五、建议

**改 Rust 版（收益从大到小）**

1. `flatten.rs`：进函数时 `read_dir(root)` 一次，把已有文件名装进 `HashSet`，重名编号在内存里自增；`final_path.exists()` 换 `fs::symlink_metadata(...).is_err()` 或 Win32 `GetFileAttributesW`。**这一处能把 143 s 压到 20 s 以内。**
2. 全局搜 `\.exists()`：凡是"只判断存在"的地方都换成 `symlink_metadata`。空目录清理、字幕配对、重命名预检查都用得到。
3. 改名改走 `SetFileInformationByHandle(FileRenameInfoEx)`（或先试不带 `MOVEFILE_REPLACE_EXISTING` 的 `MoveFileExW`），改名类工具有望从 2.5 倍追到 1 倍以内。
4. WebP 换 libwebp 绑定；顺手把 `[profile.release] opt-level = "s"` 改 `3`（体积多约 1 MB，解码/哈希更快）。
5. 排查 WebP 在 300 张规模下 2/3 概率中途退出的问题（退出码 1、无错误输出、无崩溃日志）。

**改 Python 版**

1. `merge_files` 去掉 `total_text += block`，改 `"".join()` 或流式写。这一处就是 16 倍差距的主体，改完预计 5 s 左右。
2. 打包从 `--onefile` 改 `--onedir`，启动 3.5 s → 约 1.0 s；代价是产物变成文件夹（体积反而更小，省掉每次解压）。`打包.bat` 第 8~10 行的注释里已经写了这个取舍。
3. 改名/移动/删目录类工具保持现状——目前这批是 Python 更快，不建议为了"统一技术栈"先迁这部分。

**怎么选用**

- 常驻使用、在乎点开就开：Rust 版。
- 一次性处理几万个小文件的重命名/整理：现在 Python 版更快；等 Rust 修完 1、3 两条再换。
- 大批文本合并、需要低内存常驻：Rust 版。

## 六、复现

```powershell
$py = "$env:LOCALAPPDATA\Programs\Python\Python315\python.exe"
& $py bench\corpus.py                     # 生成语料（约 1.4 GB，写 %TEMP%\ftbench）
& $py bench\bench.py ops --reps 3         # 11 个处理场景 × 3 轮
& $py bench\bench.py startup              # 6 个启动场景 × 5 轮
& $py bench\summary.py                    # 生成汇总表
```

产物：

- `bench\py_cli.py`：Python 侧的无界面 CLI（对齐 Rust `--cli` 参数语义，只调用业务函数）
- `bench\corpus.py`：语料生成（flat5k / tree10k / empty6k / text3k / srt1500 / webp300 / img300 / hash2k）
- `bench\bench.py`：测量框架（Win32 Job 对象 + 窗口轮询）
- `bench\results\raw.csv`：96 条原始记录（含每轮 CPU、内存、IO、退出码）
- `bench\results\summary.md`：自动汇总表

## 七、局限

1. Defender 实时防护无法关闭/加白（非管理员），同一操作跨时间波动可达 2~5 倍；结论以"同批次对照的倍数"为准，绝对毫秒数仅供参考。
2. 处理场景只有 3 轮。对波动大的项（TXT 首行重命名）中位数代表性有限，表中已标出范围。
3. Python 的处理速度用**源码入口**测（打包 exe 没有 CLI）；启动速度用**打包 exe**测。两者都代表该版本的真实形态，但不要把"源码处理耗时"和"exe 启动耗时"相加。
4. 语料是合成的：小文件 4~8 KB、文本 16 KB、图片 1 MP、哈希块 512 KB。真实业务里大视频/大压缩包占比更高时，Rust 的优势会比这张表更大。
5. 项目盘 `D:\code` 本身受 Windows 搜索索引影响，同样的 5,000 次改名在 `D:\code` 下要 9~40 s、在 `%TEMP%` 下 4 s。基准放在临时盘，是为了测代码而不是测目录监控。
