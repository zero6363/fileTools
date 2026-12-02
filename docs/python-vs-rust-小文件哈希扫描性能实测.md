# Python 版 vs Rust 版「哈希扫描」小文件性能实测（含优化后复测）

> 测试日期：2026-12-02　对象：Python 3.15 源码（`bench/py_cli.py` 调用 `toolbox.tab_hashscan.Scanner`）与 Rust release CLI（`rust/target/release/ft-app.exe`）
> 机器：i5-12400（6C/12T）/ 15.8 GB / F: BR 512GB SATA SSD / Windows 11 26300 / Defender 实时防护开启
> 数据：F: 盘 100,000 个 1–16 KB 小文件，1,000 个目录，共 823.4 MB；测完已全部清理
> 第一轮原始数据：`bench/results/hashscan/r1/`；优化后复测（R2）原始数据：`bench/results/hashscan/r2/`

## 〇、优化后复测结论（最新，R2）

> 复测时间：2026-12-02 16:xx（本地）。这一轮先按第九节改了 Rust 扫描实现，再用完全相同的语料、场景和测量方法重跑 3 轮。

**Rust 版已反超：三个场景的墙钟都低于 Python，复扫/预检快约 1.56–1.58 倍，首次建档快 1.21 倍。**

| 场景 | Python 中位 | Rust 中位 | 谁更快 | Rust 吞吐 | Rust 第一轮 → 第二轮 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 首次快速建档 | 2,816.1 ms | **2,327.1 ms** | Rust 快 **1.21×** | 42,972 文件/s | 23,698.8 → 2,327.1 ms（**10.18×**） |
| 无变更复扫 | 1,618.1 ms | **1,022.9 ms** | Rust 快 **1.58×** | 97,761 文件/s | 21,574.2 → 1,022.9 ms（**21.09×**） |
| 快速预检 | 1,617.5 ms | **1,034.4 ms** | Rust 快 **1.56×** | 96,674 文件/s | 22,561.0 → 1,034.4 ms（**21.81×**） |

- Rust CPU 也全面低于 Python：首次建档 1,687.5 vs 2,625.0 ms（低 35.7%），复扫 921.9 vs 1,468.8 ms（低 37.2%），预检 968.8 vs 1,421.9 ms（低 31.9%）。
- 数据库**逐字段完全一致**：10 万条记录、路径集合、`file_size`、`sha256`、`status`、`note`、`last_hash_time`、`mtime` 全部 0 差异，`mtime` 最大差 **0.000000 s**；逻辑摘要 SHA-256 两边相同；物理文件仍不同（预期）。
- 代价是内存：Rust 三个场景峰值都在 **68.6–68.8 MB**；Python 首次 71.4 MB、复扫 43.2 MB、预检 31.5 MB。Rust 在只读/复扫场景比第一轮（34.5 MB）高，因为现在会把 10 万条枚举结果和 TEMP 表放在内存/临时表里。

> 下面第一节起保留 2026-12-02 14:xx 的第一轮记录，用来对照“优化前有多慢”；最新结论以本节和第九节为准。

## 一、第一轮结论（优化前，保留对照）

**（第一轮）不算哈希、只做扫描和建档时，Python 版明显更快，且差距随数据库变大而扩大。**

| 场景 | Python 中位 | Rust 中位 | Rust ÷ Python | Python 吞吐 | Rust 吞吐 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 首次快速建档（空库 → 写 10 万条） | **2,573.9 ms** | 23,698.8 ms | **9.21×** | 38,852 文件/s | 4,220 文件/s |
| 无变更复扫（同库再扫一遍） | **1,417.7 ms** | 21,574.2 ms | **15.22×** | 70,537 文件/s | 4,635 文件/s |
| 快速预检（只读，不写库） | **1,491.6 ms** | 22,561.0 ms | **15.13×** | 67,042 文件/s | 4,432 文件/s |

补充两个关键口径：

- Python 每轮包含约 **0.5 s** 的解释器启动 + 模块导入（裸导入中位 527 ms），Rust CLI 启动约 **20 ms**。把启动开销扣掉后，扫描核心的差距约为 **12–24 倍**，比表里的 9–15 倍更大。
- 两边数据库**逻辑内容完全一致**：10 万条记录逐字段比对 0 差异，mtime 最大差 0.000000 s，逻辑摘要 SHA-256 相同；差异只在物理文件布局和库文件大小（Rust 11.02 MB，Python 13.57 MB）。

一句话：**Rust 版胜在复扫/建档时的内存和 I/O 更省，Python 版胜在“把 10 万次逐文件数据库操作变成一条集合 SQL”**。这不是语言差距，是扫描主循环的实现方式差距。

## 二、测试对象与方法

| 项 | Python 版 | Rust 版 |
| --- | --- | --- |
| 入口 | `C:\Users\Admin\AppData\Local\Programs\Python\Python315\python.exe bench\py_cli.py` | `rust\target\release\ft-app.exe --cli 21` |
| 版本 | Python 3.15.0 | rustc 1.100.0 / cargo 1.100.0，release（opt-level=3、LTO） |
| 扫描实现 | `toolbox/tab_hashscan.py` 的 `Scanner` | `rust/crates/ft-app/src/hashscan.rs` 的 `run` |

**语料**：`F:\_ft_hashbench\corpus` 下 50 个 `part` × 20 个 `sub` × 100 个文件，共 100,000 个文件 / 1,000 个目录；单文件大小 `1024 + (i × 2654435761 mod 15360)` 字节，即 1–16 KB，总计 823.4 MB。文件内容为固定字节模式（本测试不算哈希，内容不影响结果）。测试结束后已删除 `F:\_ft_hashbench` 及 10k 预测试目录，共释放约 1.05 GB，F: 根目录不再有测试文件。

**三个场景**（都用「不算哈希」的模式）：

1. **首次快速建档**：空库，`--select 0`（`MODE_QUICK`），枚举 → 比对 → 把 10 万条新记录写进 `file_records`，`sha256` 留空。
2. **无变更复扫**：同一个库再跑一次快速建档，所有文件 size+mtime 未变，不产生写入。
3. **快速预检**：`--select 1`（`MODE_PRECHECK`），只读打开库，只比对不写库。

**测量**：每个场景、每个实现跑 3 轮，交替先后（Py→Rust / Rust→Py / Py→Rust），取中位数；每轮「首次建档」前删除数据库。用 Win32 Job 对象记账：墙钟、CPU（用户+内核）、`PeakJobMemoryUsed`、`Read/WriteTransferCount`。stdout/stderr 统一接到 `NUL`；Rust CLI 额外加 `--quiet` 关闭逐文件日志（Python CLI 本来就不打日志），避免日志 I/O 污染扫描耗时。

**数据库对比**：两边各写独立数据库，首轮建档完成后用 SQLite backup API 复制一份；比较表/索引结构、10 万行逐字段（`rel_path`、`sha256`、`file_size`、`mtime`、`last_hash_time`、`status`、`note`）、`scan_history` 数值字段、`integrity_check`，并计算两边按 `rel_path` 排序拼接所有字段的逻辑 SHA-256。

## 三、结果

### 3.1 墙钟与吞吐

中位数 [最小值–最大值]，单位 ms；吞吐按 100,000 文件折算。

| 场景 | 实现 | 墙钟中位 | 范围 | 文件/s | MB/s | 每 1 万文件 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 首次建档 | Python | **2,573.9** | 2,549.4–3,161.8 | **38,852** | **319.9** | 257 ms |
| 首次建档 | Rust | 23,698.8 | 22,392.3–31,981.9 | 4,220 | 34.7 | 2,370 ms |
| 无变更复扫 | Python | **1,417.7** | 1,415.3–1,757.4 | **70,537** | **580.8** | 142 ms |
| 无变更复扫 | Rust | 21,574.2 | 21,517.5–23,872.3 | 4,635 | 38.2 | 2,157 ms |
| 快速预检 | Python | **1,491.6** | 1,445.9–1,729.6 | **67,042** | **552.0** | 149 ms |
| 快速预检 | Rust | 22,561.0 | 22,350.7–23,019.4 | 4,432 | 36.5 | 2,256 ms |

Rust 三组中位数都落在 21.5–23.7 s，随文件数基本线性增长；Python 因为固定启动开销占比大，10 万文件反而显示出更好的摊薄效果。

### 3.2 CPU、内存与磁盘 I/O

| 场景 | 实现 | CPU 中位 | 峰值内存 | 读 / 写 |
| --- | --- | ---: | ---: | ---: |
| 首次建档 | Python | 2,234.4 ms | 71.4 MB | 42.5 / 60.7 MB |
| 首次建档 | Rust | 22,953.1 ms | **61.7 MB** | **5.1 / 17.9 MB** |
| 无变更复扫 | Python | 1,312.5 ms | 43.0 MB | 31.7 / 10.7 MB |
| 无变更复扫 | Rust | 21,203.1 ms | **34.5 MB** | **13.5 / 0.0 MB** |
| 快速预检 | Python | 1,375.0 ms | **31.7 MB** | 19.6 / 10.7 MB |
| 快速预检 | Rust | 22,312.5 ms | 34.5 MB | **15.0 / 0.0 MB** |

Rust 的 CPU 时间是 Python 的 **10.3–16.2 倍**，但读盘量在复扫/建档时只有 Python 的 1/2 到 1/8（15.0 vs 19.6 MB 的预检最接近）。原因很直接：Rust 把时间花在 10 万次逐文件 SQL 上；Python 把枚举结果先批量写进 TEMP 表，再用一条 JOIN 完成比对，代价是临时表要落盘（读 31.7 MB、写 10.7 MB）。

内存方面，Rust 在「首次建档」和「复扫」更低（61.7 vs 71.4 MB、34.5 vs 43.0 MB）；「快速预检」两边接近，Python 31.7 MB 反而略低。

### 3.3 扣掉启动开销

| 项 | Python | Rust |
| --- | ---: | ---: |
| CLI 启动 / 模块导入 | ~527 ms（3 次：750 / 520 / 527） | ~20 ms（3 次：40 / 20 / 19） |
| 首次建档「扫描核心」估算 | ~2,047 ms | ~23,679 ms（约 11.6×） |
| 无变更复扫「扫描核心」估算 | ~891 ms | ~21,554 ms（约 24.2×） |
| 快速预检「扫描核心」估算 | ~965 ms | ~22,541 ms（约 23.4×） |

启动开销只是把差距放大，不改变结论。

## 四、数据库一致性

两边首轮「快速建档」数据库的逐项对比：

| 检查项 | Rust 库 | Python 库 | 判定 |
| --- | --- | --- | --- |
| 表 / 索引结构 | `file_records`、`scan_history`、3 个索引 | 完全相同 | ✅ 一致 |
| `file_records` 行数 | 100,000 | 100,000 | ✅ |
| 路径集合差异 | 0 | 0 | ✅ |
| `file_size` 不一致 | 0 | 0 | ✅ |
| `sha256` 不一致 | 0（10 万条全为 NULL） | 0（10 万条全为 NULL） | ✅ |
| `status` 不一致 | 0（全为 `active`） | 0（全为 `active`） | ✅ |
| `note` 不一致 | 0（全为 NULL） | 0（全为 NULL） | ✅ |
| `last_hash_time` 不一致 | 0（全为 NULL） | 0（全为 NULL） | ✅ |
| `mtime` 最大差 | 0.000000 s | 0.000000 s | ✅（>1e-6 的 0 条） |
| `scan_history` 数值字段 | total 100000 / processed 100000 / added 100000 / updated 0 / removed 0 / failed 0 | 同左 | ✅（`detail` 文案不同） |
| `integrity_check` | ok | ok | ✅ |
| 逻辑摘要 SHA-256 | `a63122adb05e402c02b09acc70b7ea2ab6dac96b9ac4ad0564f727a42fd0aff0` | 同左 | ✅ 完全一致 |
| 物理文件 SHA-256 | `69b1f9dc9cf7c740c1356c6eee98fe37f49d98a310ac9fcbc5bef30cd57a0d85` | `1c9713b341fe9fc8ca2efc346294e9cc8ccf7cf5e014f035cfa80ee96147bf9e` | ❌ 不同（预期） |
| 库文件大小 / 页数 | 11.02 MB / 2,821 页 | 13.57 MB / 3,474 页 | 不同（不影响内容） |

**结论：逻辑内容完全一致，物理文件不一致。**

- `rel_path` 逐条对齐后，所有业务字段 0 差异；`mtime` 是精确相等，不是“落在容差内”。10 万条记录里 `sha256` 全为空，符合“不算哈希”的快速建档语义。
- `scan_history` 的 `op`、`status`、`total`、`processed`、`added`、`updated`、`removed`、`failed` 全部一致；只有 `detail` 文案不同（Python 写“快速建档”，Rust 为 NULL）和运行时间戳不同。
- 两个 DB 的**逻辑摘要相同**（按 `rel_path` 排序，把 7 个业务字段拼起来做 SHA-256），说明内容层面可以直接互相替换。
- 物理文件 SHA-256 和大小不同是正常的：两边的写入顺序不同，SQLite B 树页填充率不同。Python 库比 Rust 大 **23.1%**（3,474 vs 2,821 页），但 `freelist_count` 都是 0，没有空洞，只是页利用率差异。

## 五、差距从哪来

### 5.1 主因：Rust 在循环里逐文件查库、逐文件写库

`rust/crates/ft-app/src/hashscan.rs` 的 `run()` 对每个文件执行：

```rust
for (rel, absolute, size, mtime) in &files {
    let stored = get_stored(&connection, rel)?;   // 每个文件一次 SELECT
    ...
    tx.execute("INSERT OR REPLACE INTO file_records ...", ...)?; // 每个新文件一次 INSERT
}
```

- `get_stored()` 是 `SELECT ... FROM file_records WHERE rel_path = ?1`（函数在 `hashscan.rs:1031`，循环调用在 `hashscan.rs:1653`），每个文件调用一次。
- `rusqlite::Connection::execute` 每次调用都会 prepare + execute + finalize；循环里没有复用语句，也没有 `prepare_cached`。10 万文件意味着约 **10 万次 SELECT + 10 万次 INSERT** 的 prepare/finalize。
- 复扫/预检虽然没有写入，但仍然每个文件一次 `get_stored()`，所以 21–22 s 的 CPU 主要花在 10 万次索引查询上。

Python 侧走的是集合式路线（`toolbox/tab_hashscan.py`）：

- 枚举时把 `(rel_path, size, mtime)` 以 2,000 条一批写进 TEMP 表 `seen`（`tab_hashscan.py:1393–1420`）。
- 用一个 `LEFT JOIN file_records` 直接生成 `todo`（`tab_hashscan.py:1442–1457`），10 万条差异一次算完。
- 处理时按 2,000 条一块读 `todo`（`tab_hashscan.py:1320`），`_process_one()` 里用连接缓存的 prepared statement 逐条 INSERT（`tab_hashscan.py:1712`）。

一边是 20 万次“准备 SQL + 执行”，一边是“一条 JOIN + 10 万次缓存语句执行”。CPU 差 10–16 倍，主要来自这里。

这也解释了为什么 11-30 的旧报告里「1 GB / 2,000 个 512 KB 文件完整哈希建档」是平手（3.46 s vs 3.66 s）：那个场景 SHA-256 计算占主导，扫描循环的差距被哈希时间淹没；这次把哈希去掉，扫描和数据库循环成为主项，Rust 的逐文件 SQL 就暴露出来了。

### 5.2 枚举方式也有差距

- Python 用 `os.scandir()` + `DirEntry.stat()`（`tab_hashscan.py:1042–1069`）。Windows 上目录项自带 size/mtime，取元数据基本不需要再打开文件。
- Rust 用 `fs::read_dir()` 之后对每个 entry 调 `fs::symlink_metadata()`（`hashscan.rs:968`），每个文件都是一次独立的元数据查询；在 Defender 过滤驱动下，这类逐文件查询会更贵。
- 枚举差距是次要因素，但在 10 万小文件规模下会叠加到总时间里。

### 5.3 内存与 I/O 的取舍

- Rust 的峰值内存更低：复扫 34.5 MB vs Python 43.0 MB。Rust 用内存里的 `HashSet` 记录本次见到的路径；Python 则建 `seen` / `todo` 两张 TEMP 表，并明确设了 `PRAGMA temp_store=FILE`，所以复扫时读 31.7 MB、写 10.7 MB，Rust 只读 13.5 MB、不写。
- 但在这个 workload 上，**CPU 是瓶颈，不是磁盘**：F: 是 SATA SSD，823 MB 文件在系统缓存里也基本能兜住；Python 多出来的临时表 I/O 远小于它省下的 SQL 准备开销。
- 换句话说，Python 是“多花一点 I/O 和内存，换 10–16 倍的 CPU 节省”；在这台机器、这个语料上，这笔交易非常划算。

### 5.4 为什么 Rust 的库反而更小

Rust 的 `walk()` 最后按自然序对全部路径排序（`hashscan.rs:988`），插入数据库时接近“按主键顺序追加”；Python 按 `os.scandir` 的目录顺序插入，顺序更随机。顺序插入让 B 树页填充更满，所以 Rust 11.02 MB / 2,821 页，Python 13.57 MB / 3,474 页，逻辑内容却完全相同。这不是正确性问题；如果在意磁盘占用，Python 侧可以在建档后 `VACUUM`，或按 `rel_path` 排序后再插入，但要付出额外时间。

### 5.5 一个稳定性观察

Rust 首轮「首次建档」的第一次启动出现了一次 `exit=0xFFFFFFFF`，数据库只建了空表、0 条记录；重试后正常。10k 预测试和 100k 正式测试都出现过一次，且都发生在该轮第一次 Rust 首次建档（空库刚创建）时。由于基准把 stdout 接到了 NUL，没有保留错误文本；怀疑与 Defender 对新数据库/进程的首次扫描或文件锁有关，建议单独排查。表中 Rust 的统计使用重试成功的那 3 轮，首次失败不计入中位数。

## 六、建议

> 以下是第一轮（优化前）的建议，R2 已按这些方向落地；最新建议见 9.6。

**如果目标是“大量小文件、不算哈希的快速扫描”**：

1. **当前直接用 Python 版**。100k 文件首次建档 2.6 s、复扫 1.4 s，已经很快（约 3.9 万–7 万文件/s）；Rust 版要 22–24 s。
2. **Rust 版优先改 `hashscan.rs` 的主循环**，收益从大到小：
   - 进循环前一次性把库里的 `(rel_path, id, sha256, file_size, mtime, status)` 读进 `HashMap`，或者建 TEMP 表做 `LEFT JOIN`，去掉 10 万次 `get_stored()`。
   - 用 `prepare_cached` 复用 SELECT / INSERT / UPDATE 语句；现在每次 `execute` 都重新 prepare。
   - `--quiet` 目前只是把日志闭包换成空操作，`format!` 仍然会在每个文件上执行；可以在 `hashscan.rs` 里按“日志是否启用”跳过字符串拼接。
   - 枚举阶段可评估 `jwalk` / 并行元数据读取；但在 SSD 上先修 SQL 循环更划算。
3. **Python 版**：现有集合式实现已经很适合这个场景；如果在意库体积，可在首次建档后 `VACUUM`，或用排序后的顺序插入，代价是额外时间。GUI 的 `ROW_CAP=100000` 意味着 10 万文件会保留全部结果行（首次建档峰值 71 MB），如果以后测百万级，建议把预览行上限调小或做成虚拟列表。

**如果目标是“常驻低内存”**：Rust 仍占优（复扫 34.5 MB vs 43.0 MB），但需要先修 5.1 的逐文件 SQL，否则省下的内存抵不过 15 倍的时间。

## 七、复现

> 这一节是第一轮的复现命令；优化后 R2 的复现（含 `hashscan_summary.py`）见 9.7。

```powershell
$py = "$env:LOCALAPPDATA\Programs\Python\Python315\python.exe"

# 1. 生成 10 万个小文件（F:\_ft_hashbench，约 823 MB）
& $py bench\hashscan_bench.py gen --top 50 --sub 20 --per 100

# 2. 跑 3 轮（首次建档 / 无变更复扫 / 快速预检）
& $py bench\hashscan_bench.py run --reps 3

# 3. 对比两个首轮数据库
& $py bench\hashscan_bench.py compare

# 4. 清理 F: 上的语料和临时库
& $py bench\hashscan_bench.py clean
```

Rust 侧二进制：`rust\target\release\ft-app.exe`，由 `cargo build --release -p ft-app` 生成。本次为基准在 `rust/crates/ft-app/src/cli.rs` 增加了 `--quiet`（只影响 CLI 日志，不改扫描逻辑）；`rust\dist\FileToolbox-Rust\FileToolbox-Rust.exe` 是 14:07 的旧构建，不含该开关。

## 八、局限

1. **语料是合成的**：100k 个 1–16 KB 文件、两级目录、823 MB。真实数据如果目录更深、单文件更大、或包含大量硬链接/权限异常，比例会变化；R2 还发现 Windows 目录枚举（`FindFirstFileW` vs `read_dir + symlink_metadata`）是比 SQL 更大的单项，长路径/UNC/权限异常场景需要单独回归。
2. **Defender 实时防护开启且无法关闭/加白**：绝对毫秒数会随杀软状态和系统缓存波动，结论以同批次倍数为准。Rust 首次建档的一次异常退出也提醒了环境干扰的存在。
3. **没有清系统缓存**：每轮之间靠交替先后抵消缓存影响；F: 是 SATA SSD，随机元数据性能比 HDD 好，HDD 上两边都会更慢，比例可能不同。
4. **Python 用源码 + CLI 测**：包含解释器和模块导入（约 0.5 s），但不含 Tk 界面渲染；Rust 用 Slint 同源的 CLI，不含窗口渲染。两者都调用真实业务函数，适合比较扫描核心，不适合直接外推到“双击打开 GUI 后点开始”的体感。
5. **数据库对比只比首轮建档库**：复扫/预检会追加 `scan_history` 行或保持只读，未纳入逐字段比较；首轮库已经能验证两版的记录写入语义。
6. **`--quiet` 构建与发布包不同**：发布包里的 CLI 会逐文件打印日志，在大量小文件场景下 stdout 开销非常显著；本报告的数字应理解为“关闭日志后的扫描核心性能”，不是旧发布包 CLI 的原始表现。

## 九、优化后复测（R2）

### 9.1 改了什么

1. **集合式比对**：枚举结果先批量写 TEMP `seen`（`rel_path TEXT COLLATE NOCASE PRIMARY KEY, file_size, mtime`），再用一条 `CREATE TEMP TABLE todo AS SELECT ... FROM seen LEFT JOIN file_records` 算出差异；quick 模式只把 `r.id IS NULL`、`status` 非 `active`、size/mtime 变了的行放进 `todo`。对齐 Python `Scanner` 的 `seen`/`todo` 两表法。
2. **缓存语句 + 批量提交**：INSERT/UPDATE/DELETE 全部用 `prepare_cached` 复用；每 2,000 条提交一次。`summary.same` 在 quick 模式直接取 `seen_count - todo_n`，不再逐文件查库。
3. **Windows 目录枚举**：`walk` 改用 `FindFirstFileW/FindNextFileW`，目录项自带 size、mtime、属性，避免 10 万次 `open/stat`；非 Windows 保留 `read_dir` 回退。这是本轮最大的单项收益。
4. **自然排序键缓存**：`sort_by_cached_key(natural_key)` 只算一次键，替换每次比较都 `lower/chunks` 的 `sort_by(natural_cmp)`。
5. **mtime 精确对齐**：按 CPython `_PyTime_AsSecondsDouble` 的“整秒 + 纳秒分别转 f64”算法转换 FILETIME，保证与 Python `os.stat().st_mtime` 逐位一致（R2 最大差 0）。

对应代码：`rust/crates/ft-app/src/hashscan.rs` 的 `run_with_progress`、`walk_entries`、`filetime_secs`，以及 `rust/crates/ft-app/src/fsops.rs` 的 `natural_key`。

### 9.2 墙钟与吞吐

中位数 [最小值–最大值]，单位 ms；吞吐按 100,000 文件 / 823.4 MB 折算。

| 场景 | 实现 | 墙钟中位 | 范围 | 文件/s | MB/s | 每 1 万文件 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 首次建档 | Python | 2,816.1 | 2,802.3–2,886.1 | 35,510 | 292.4 | 282 ms |
| 首次建档 | Rust | **2,327.1** | 2,256.7–2,423.8 | **42,972** | **353.8** | **233 ms** |
| 无变更复扫 | Python | 1,618.1 | 1,599.0–1,642.4 | 61,801 | 508.8 | 162 ms |
| 无变更复扫 | Rust | **1,022.9** | 1,019.9–1,031.7 | **97,761** | **804.9** | **102 ms** |
| 快速预检 | Python | 1,617.5 | 1,577.1–1,830.4 | 61,824 | 509.0 | 162 ms |
| 快速预检 | Rust | **1,034.4** | 978.5–1,035.5 | **96,674** | **796.0** | **103 ms** |

### 9.3 CPU / 内存 / IO

| 场景 | 实现 | CPU 中位 | 峰值内存 | 读 / 写 |
| --- | --- | ---: | ---: | ---: |
| 首次建档 | Python | 2,625.0 ms | 71.4 MB | 42.5 / 60.7 MB |
| 首次建档 | Rust | **1,687.5 ms** | **68.8 MB** | **21.1 / 29.9 MB** |
| 无变更复扫 | Python | 1,468.8 ms | **43.2 MB** | 31.7 / 10.7 MB |
| 无变更复扫 | Rust | **921.9 ms** | 68.8 MB | **20.4 / 7.4 MB** |
| 快速预检 | Python | 1,421.9 ms | **31.5 MB** | 19.6 / 10.7 MB |
| 快速预检 | Rust | **968.8 ms** | 68.7 MB | 20.4 / **7.4 MB** |

Rust 的 CPU 和 I/O 全面更低，但内存换时间：复扫/预检把 10 万条枚举结果和 TEMP 表都留在进程里，峰值从第一轮的 34.5 MB 涨到 68.7 MB。如果内存是硬约束，下一步应把 `walk` 改成流式枚举、分批写 `seen`，而不是退回逐文件 SQL。

### 9.4 第一轮 → 第二轮

| 场景 | R1 Rust | R2 Rust | Rust 自身提升 | R1 Rust ÷ Python | R2 Rust ÷ Python |
| --- | ---: | ---: | ---: | ---: | ---: |
| 首次建档 | 23,698.8 ms | 2,327.1 ms | **10.18×** | 9.21× | **0.826×** |
| 无变更复扫 | 21,574.2 ms | 1,022.9 ms | **21.09×** | 15.22× | **0.632×** |
| 快速预检 | 22,561.0 ms | 1,034.4 ms | **21.81×** | 15.13× | **0.639×** |

R2 的 Python 绝对时间比 R1 慢（首次 2,816 vs 2,574 ms），主要是 Defender/系统缓存状态波动；结论应看同一批次的 Rust÷Python 比值。R2 三个比值都小于 1，表示 Rust 更快。

### 9.5 数据库一致性（R2）

| 项 | Rust R2 | Python R2 | 结果 |
| --- | --- | --- | --- |
| 表 / 索引结构 | 同左 | 同左 | ✅ 完全一致 |
| 记录数 | 100,000 | 100,000 | ✅ |
| 仅 Rust / 仅 Python 路径 | 0 / 0 | 0 / 0 | ✅ |
| `file_size` / `sha256` / `status` / `note` / `last_hash_time` 差异 | 0 | 0 | ✅ |
| `mtime` 最大差 | 0.000000 s | 0.000000 s | ✅ 逐位一致（>1e-6 的 0 条） |
| `scan_history` 数值字段 | total/processed/added=100000，updated/removed/failed=0 | 同左 | ✅（`detail` 文案不同） |
| `integrity_check` | ok | ok | ✅ |
| 逻辑摘要 SHA-256 | `94a9cb60633029ab1cf6c5f76b2bffcd2005e9a0a1068cbaa2ba8f1b83b7c470` | 同左 | ✅ 完全一致 |
| 物理文件 SHA-256 | `aa5f0cf8bc32ae1d40d06d356cf7bba5d84c3279f36b6ad04ba80d4de9f8eeb7` | `c6105d940995b762e57004685784b491577d7d5e0798b1052f0938b15a295a14` | ❌ 不同（预期） |
| 库大小 / 页数 | 11.02 MB / 2,821 页 | 13.57 MB / 3,474 页 | 不同（不影响内容） |

**结论：R2 的逻辑内容逐位一致，物理文件仍不同。** Python 库比 Rust 大 23.1%（Rust 比 Python 小 18.8%），`freelist_count` 都是 0；差异来自写入顺序/B 树页填充率，不是正确性问题。

注意：R2 的语料是重新生成的，文件 mtime 与 R1 不同，所以 R2 的逻辑摘要 `94a9cb...` 不应和 R1 的 `a63122...` 直接比较；R2 内部两版完全一致。

### 9.6 建议（更新）

1. **这个场景默认用 Rust 版**：100k 小文件首次建档 2.33 s、复扫 1.02 s，已经快于 Python 的 2.82 s / 1.62 s。
2. **Python 版保留为对照/回退**：它的集合式实现仍是行为基准，尤其适合验证 Rust 的数据库语义。
3. **如果内存优先**：把 `walk` 改成流式枚举 + 分批写 `seen`，或按目录批次处理，把峰值从 68.7 MB 压回 30–40 MB；不要为了省内存退回逐文件 SQL。
4. **百万级文件要重新评估**：TEMP `seen`/`todo` 和 `summary.rows` 都会线性增长；GUI 预览行应设上限/虚拟列表，并定期 `VACUUM`。
5. **把 R2 的 `compare` 当回归门槛**：路径、字段、mtime、`scan_history` 数值、`integrity_check` 全过才合并。

### 9.7 复现（R2）

```powershell
$py = "$env:LOCALAPPDATA\Programs\Python\Python315\python.exe"

# 1. 重新生成 10 万个小文件（会先删除 F:\_ft_hashbench）
& $py bench\hashscan_bench.py gen --top 50 --sub 20 --per 100

# 2. 跑 3 轮（首次建档 / 无变更复扫 / 快速预检）
& $py bench\hashscan_bench.py run --reps 3

# 3. 对比两个首轮数据库
& $py bench\hashscan_bench.py compare

# 4. 汇总中位数/吞吐/数据库摘要（输出 summary.json）
& $py bench\hashscan_summary.py `
  --raw bench\results\hashscan\raw.csv `
  --corpus bench\results\hashscan\corpus.json `
  --rust-db F:\_ft_hashbench\dbs\rust_r1_fresh.db `
  --py-db F:\_ft_hashbench\dbs\python_r1_fresh.db `
  --out bench\results\hashscan\summary.json

# 5. 清理 F: 上的语料和临时库
& $py bench\hashscan_bench.py clean
```

Rust 侧二进制：`rust\target\release\ft-app.exe`，由 `cargo build --release -p ft-app` 生成。R2 构建包含 `--quiet`、TEMP `seen`/`todo`、`FindFirstFileW` 枚举、`sort_by_cached_key` 和 CPython 对齐的 mtime 转换；`hashscan` 的 13 个单元测试全部通过。

> 环境备注：本机直接用 PowerShell 的 `& ft-app ... --quiet` 调用时，出现过进程提前退出、0 条记录的现象；用 `cmd /c`、`Start-Process -Wait` 或 Python `subprocess` 均正常。基准脚本用的是 Win32 `CreateProcessW`，不影响本报告数字；手工复现建议用 `cmd /c` 或 `Start-Process`。
