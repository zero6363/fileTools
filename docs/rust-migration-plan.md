# 文件工具箱 Rust 迁移方案

> 版本：v1（2026-11-27）
> 对应现状：文件工具箱 v2.11，22 个工具，约 2.3 万行 Python
> 分支：`feat/rust-migration`
> 状态：方案评审稿（未开始写代码）

---

## 0. 摘要

一句话：**保留现有 Python 版作为参考实现和回退路径，在同一个仓库里新建 `rust/` 工作区，用 Rust 重写全部业务逻辑，UI 换用 Slint 1.19，按页差分测试、逐页验收，最后整体切换。**

| 决策项 | 结论 |
| --- | --- |
| 目标程序 | Windows 10/11 桌面应用，便携目录 / 安装包双形态 |
| UI 框架 | **Slint 1.19 + Rust**（原生渲染，无 WebView） |
| 代码组织 | Cargo workspace（7 个领域 crate）+ `ui/` Slint 工程 |
| 兼容策略 | 配置、`filehash.db`、RSBK 分片、输出命名规则全部 1:1 兼容 |
| 迁移方式 | Python 版继续发布；按页迁移 + 与 Python 做差分测试；全部验收后再切换 |
| UI 设计 | 规范正文 `docs/ui-spec.md`；视觉说明与四张预览图见 `docs/slint-ui-design.md` |
| 规模估算 | 约 152 人日（含 10% 缓冲约 167 人日） |
| 周期估算 | 单人全职 7–8 个月；两人并行 4–4.5 个月 |
| 最大风险 | Slint 外部文件拖放、⑧⑨ FFmpeg 行为一致性、㉑ 数据库行为/性能、⑳ 分片格式兼容 |

**分批交付**（推荐）：第一批先做 13 个“纯文件/文本/图片”工具（①–⑦、⑫⑬、⑮–⑱，约 3.5 个月）形成可用 beta，第二批再做 9 个媒体与校验工具（⑧⑨⑩⑪⑭、⑲⑳㉑㉒，约 4.5 个月）。这样能尽早验证新架构、尽早收回投入，也避免一次性押上全部工期。

---

## 1. 现状盘点

### 1.1 规模与模块

| 分组 | 模块 | 行数 | 职责 |
| --- | --- | ---: | --- |
| 基础设施 | `common.py` / `config.py` / `theme.py` / `ui.py` / `dialogs.py` / `main.py` | 4,144 | 日志、后台任务、拖放、控件封装、主题、主窗口 |
| 文件整理 | `tab_grouping.py` / `tab_live.py` / `tab_rename.py` | 1,417 | ①–⑦ |
| 媒体处理 | `tab_encode.py` / `tab_video_merge.py` / `tab_video.py` / `tab_audio.py` / `tab_media.py` / `tab_compress.py` / `tab_subtitle.py` | 8,106 | ⑧–⑭ |
| 文本文档 | `tab_docs.py` | 689 | ⑮–⑱ |
| 校验备份 | `tab_hashscan.py` / `tab_rsbackup.py` / `tab_speedcopy.py` | 8,908 | ⑲–㉒ |
| 合计 | 20 个模块 + `__init__.py` | **23,266** | 22 个工具（不含根目录入口脚本 12 行） |

其中 ㉑ 硬盘哈希扫描单文件 7,576 行，占总代码量约三分之一，是工期的决定性因素。

### 1.2 外部依赖

| 依赖 | 用途 | Rust 侧处理 |
| --- | --- | --- |
| `tkinter` + `customtkinter` | 全部界面 | 换成 Slint 1.19（见第 3 节） |
| `Pillow` | ⑫⑬⑯ 图片解码/编码/文字绘制 | `image` + `webp` + `jpeg-encoder` + `ab_glyph` |
| `chardet` | ⑯⑰⑱ 文本编码猜测 | `chardetng` + `encoding_rs` |
| `pycryptodome` | ⑳ AES-256-GCM | `aes-gcm` |
| `pyzipper` / `rarfile` / `py7zr` | ⑲ 加密包识别 | `zip` / `unrar` / `sevenz-rust2` + 头部探测 |
| `sqlite3` | ㉑ 哈希库 | `rusqlite`（bundled SQLite） |
| `ctypes` Win32 | 拖放、DPI、多屏、回收站、剪贴板 | `windows` crate（外部拖放用 `WM_DROPFILES` 桥接，见 §4.9） |
| `subprocess` | FFmpeg / Robocopy / mozjpeg | `tokio::process` + Job Object 杀进程树 |
| `winsound` | 完成提示音 | `windows` 的 `PlaySound` |
| `mozjpeg` 二进制 | ⑬ 默认 JPEG 编码器 | v1 继续作为 sidecar；v2 可选 `mozjpeg` crate |
| `ffmpeg` / `ffprobe` | ⑧⑨⑪ | 继续使用外部程序（不内置） |
| `MediaInfo.dll` | ⑧ 帧率模式 / 杜比视界 | **取消**，统一用 ffprobe（需先验证字段覆盖） |
| `robocopy.exe` | ㉒ | 继续调用系统自带 exe |

### 1.3 迁移必须保真的契约

这些是用户已经依赖、且不能因为换语言而变化的东西：

1. **输出命名**：`.crf{q}.mp4` / `.640p_crf{q}.mp4`、`001.ext`、`001-原名`、`<首片段>_合并.<容器>`、重名 `_1/_2`、`success/` `error/` `oversize/` `已合并/` `novideo/` `nosrt/`、`appdata/Image`、`~ae_xxxx.part`。
2. **安全不变量**：绝不覆盖；两阶段批量重命名；临时文件 + 原子替换；单文件名 >255 字符跳过并单独列出；只读文件跳过；Robocopy 不用 `/MIR`；只读扫描不写库；目录读不到时**不删除**库记录；删除类操作只动数据库、不动硬盘文件（镜像同步除外，且走回收站）。
3. **配置分区**：`window` / `compress` / `ffmpeg` / `hashscan` / `speedcopy` / `audioextract` / `subtitleclean` / `notify` / `tables`，全部写在同一份 `toolbox_config.json`。
4. **哈希库结构**：`file_records` / `scan_history` 的表结构、索引、`rel_path` 规则（`/` 分隔、相对扫描根、`COLLATE NOCASE`）、`status` 值、WAL 模式。
5. **RSBK 分片格式**：31 字节头、GF(2⁸)/0x11d、scrypt 参数、AES-GCM nonce/tag 布局、`.rsmeta` JSON 字段、分片尾部内嵌元数据。
6. **文案与日志**：大量用户是按日志排查问题的（“跳过（目标已存在同名文件）”“变更 大小 +2.25 MB · 时间 +1 天”），迁移时尽量保留原文案与字段顺序。

### 1.4 现状痛点（Rust 版顺带解决）

- CTk 每个控件是一个独立 Win32 窗口：一页两三百个控件，切页、滚动、DPI 都需要专门打补丁（`place` + `lift`、常驻滚动条、密集自校验、列宽按 DPI 换算）。
- Python 后台任务靠线程 + 队列 + `after` 轮询；CPU 密集任务（哈希、压缩）受 GIL 限制，只能靠外部进程或多进程。
- 单文件 exe 约 37 MB，onefile 每次启动解压到 `%TEMP%`，冷启动 1–3 秒；依赖打包与降级分支多。
- Tk 的 Treeview 在 10 万行、跨页多选、列宽记忆、悬停看全文这些场景下需要大量手工代码。

新架构的价值不是“换语言”，而是：**把文件操作、并发、错误处理做成可测试的 Rust 内核；把表格/表单交给 Slint 组件；让 Python 时代的 UI 补丁整体消失。**

---

## 2. 目标与非目标

### 2.1 目标

- 22/22 功能等价，行为差异有清单、有理由、有用户可见说明。
- 所有业务逻辑在 Rust 中，UI 只做展示与交互；核心逻辑不依赖 Slint，可单独测试。
- 配置、数据库、分片、输出命名向下兼容：Rust 版产出的文件，Python 版仍能继续使用。
- 冷启动 ≤ 1.5 秒（便携目录形态）；空闲内存 ≤ 200 MB。
- 文件枚举/哈希性能不低于 Python 版（目标：41.9 万文件快速建档 ≤ 10 秒，Python 实测 16.6 秒）。
- 可打包为安装包和“拷贝即用”的便携目录。

### 2.2 非目标

- **功能结构 1:1，视觉按新设计**。页面分组、字段顺序、按钮语义保持不变；视觉与控件规格按 `docs/slint-ui-design.md`（白底细线、单强调色、无卡片阴影），不做交互模型的大改。
- **不改变输出格式与命名规则**。包括 Markdown 结构、TXT 合并的分隔头、图片压缩的目录策略。
- **不引入联网、账号、云同步**。
- **本期不做 macOS/Linux 适配**。⑩㉒ 等大量 Win32 行为（回收站、OEM 代码页、命名互斥体）都是 Windows 专有。
- **不搬运 Python 的 UI 补丁层**（place/lift 切页、Canvas 折行、CTk 重绘缓存、滚动条显隐防振荡）。新 UI 层没有这些问题。
- **不保留 MediaInfo.dll**，除非 ffprobe 验证后发现关键字段缺口（见 §6.5.1）。
- 不在本期做自动更新、代码签名、深色主题（可作为后续增量）。

### 2.3 完成口径

每个页面必须同时满足：

1. **差分测试通过**：同一份输入，Python 与 Rust 产出的目录树/数据库/命令参数一致（允许的差异需白名单说明）。
2. **人工冒烟通过**：按页面验收清单逐条操作（含错误路径：只读、占用、同名冲突、超长文件名、无权限目录）。
3. **文案与日志评审通过**：关键提示、日志字段、状态值保持可读且可对照。

---

## 3. UI 框架：Slint 1.19（已决策）

> 2026-11-27 更新：原方案推荐 Tauri 2 + React；用户确认改为 **Slint**。详细的视觉、组件与页面规格见 `docs/slint-ui-design.md`，本节只记录技术选型与边界。

### 3.1 结论与理由

选 **Slint 1.19 + Rust**，不再引入 WebView 与前端技术栈：

1. **纯 Rust 单栈**：UI 用 `.slint` 声明，逻辑与数据模型都在 Rust；不需要 Node、Vite、TS 工具链。
2. **原生渲染**：Slint 编译为原生代码，Windows 上走 winit + 原生绘制；无 WebView2 依赖，便携目录拷走即用。
3. **桌面能力已补齐**：1.13 起 Windows 右键菜单原生外观；1.17 加入内置 `Tooltip`、应用内拖放、系统托盘；日常桌面交互不再需要自绘。
4. **启动与体积**：单 exe 约 10–20 MB（含资源），冷启动明显低于 Python onefile 与 WebView 方案。
5. **表格可控**：`ListView` 天然虚拟化，自定义 `DataTable` 可以做到 36px 行高、列宽拖拽、跨页勾选、悬停全文、右键菜单，完全贴合本项目。
6. **许可可用**：GPLv3 / 免版税 / 商业三选一；个人或开源项目可用 GPLv3，闭源分发用免版税许可（分发前按 Slint 条款确认）。

### 3.2 与备选方案的关系

| 方案 | 为什么不选 / 何时回退 |
| --- | --- |
| Tauri 2 + React | 表格生态最强，但引入 WebView2、Node/TS 双栈与 IPC 序列化；作为“Slint 表格做不出来”时的回退方案 |
| egui / eframe | 纯 Rust、实现快，但密集表格/表单要大量自绘，中文需内置字体，视觉只能做到 80% |
| Qt（cxx-qt） | 控件最全，但 LGPL/商业许可 + CMake/Qt 构建链 + 40 MB+ 包体，不适合单人维护 |
| iced / Dioxus | 表格与桌面生态不足 |

Slint 的代价，必须在工期里算：

- **表格要自研**：`StandardTableView` 只支持文本单元格，不能做复选框、状态色、悬停全文；需要基于 `ListView` 写 `DataTable`（约 5–7 人日）。
- **外部拖放缺失**：1.19 的 `DropArea` 只支持应用内拖放，资源管理器拖入需要 Win32 桥接（见 §4.9），P0 必须先验证。
- **内置控件视觉不合**：Fluent 默认样式与本方案的“白底细线”不同，输入框/按钮/勾选要自绘。

### 3.3 Slint 能力与边界

| 能力 | 结论 |
| --- | --- |
| 中文 / IME | `TextInput` 走 winit IME，Windows 中文输入可用；字体用系统微软雅黑 |
| 虚拟化列表 | `ListView` 只实例化可见项，500 行/页无压力 |
| 表格 | 自定义 `DataTable`：表头 + `ListView` + 列宽模型；见设计文档 §7 |
| 右键菜单 | `ContextMenuArea` + `Menu` / `MenuItem`，Windows 原生外观 |
| 悬停全文 | 1.17+ 内置 `Tooltip`，可直接挂在截断单元格上 |
| 对话框 | 内置 `Dialog` 是独立窗口；本设计用窗口内 `Modal` 统一遮罩与视觉 |
| 文件对话框 | 用 `rfd` crate（原生 Windows 对话框），不依赖 Slint 内置 |
| 外部拖放 | **不支持**；用 `WM_DROPFILES` / OLE `IDropTarget` 桥接，见 §4.9 |
| 字体 | 系统字体优先；可内置 Noto Sans SC 兜底 |
| 高 DPI | Slint 逻辑像素 + 系统缩放，100%–200% 需逐档验收 |

### 3.4 设计系统落地

设计令牌与组件规格以 `docs/slint-ui-design.md` 为准：白底 `#FFFFFF`、标题 `#171A2B`、正文 `#232838`、强调蓝紫 `#4655B8`（#ps8 蓝紫色系）、1px 线 `#D6DAE7`、控件 32px、表格行 36px、页面留白 28/40px；正文对比度 ≥ 7:1。

组件对应关系（`ui.py` → Slint）：

| 现有组件 | Slint 组件 | 说明 |
| --- | --- | --- |
| `Button` / `StepButton` | `Button` + `NumberField` | 自绘；主/次/幽灵/危险四档 |
| `Label` / `RowLabel` | `Text` + `FieldRow` | 说明文字用布局换行，不再算 `wraplength` |
| `Entry` / `Combobox` / `Checkbutton` / `Radiobutton` / `Slider` | `TextField` / `SelectField` / `Checkbox` / `Segmented` / `Slider` | 自绘，统一 32px 高 |
| `Textbox`（日志） | `LogPanel` | 等宽 11.5px，自动跟随末尾 |
| `ProgressBar` | `ProgressStrip` | 3px 线 + 百分比 + 停止 |
| `ScrollPage` | `ScrollView` + `PageShell` | 页头/页脚固定，仅内容滚动 |
| `Toplevel` + `dialogs.py` | `Modal` | 520/640/720/900 四档，遮罩 + 面板 |
| `Treeview` | `DataTable` | 虚拟化 + 列宽 + 跨页选择 + 右键 + Tooltip |
| `Listbox` | `VirtualList` / `ListView` | 拖入文件列表、分组预览 |

---

## 4. 目标架构

### 4.1 目录结构

```text
rust/
├─ Cargo.toml                  # workspace
├─ rust-toolchain.toml         # 固定 stable 版本，保证可复现
├─ crates/
│  ├─ ft-core/                 # 领域逻辑：不依赖 UI
│  │  ├─ src/fsops.rs          # move/copy/unique/two-phase/长路径/原子写
│  │  ├─ src/naming.rs         # 自然排序、后缀解析、文件名清洗、输出命名
│  │  ├─ src/plan.rs           # Plan/Step 通用模型、预览结果
│  │  ├─ src/config.rs         # toolbox_config.json 兼容读写
│  │  └─ src/error.rs          # FtError
│  ├─ ft-tasks/                # TaskManager / 事件 / 取消 / 进度 / 日志
│  ├─ ft-media/                # ffprobe 模型、压制、合并、音轨、容器探测
│  ├─ ft-image/                # WebP、图片压缩、TXT→图片
│  ├─ ft-archive/              # zip/rar/7z 加密检测、ReSoBackup
│  ├─ ft-hashdb/               # SQLite 扫描/检索/合并/比对
│  ├─ ft-platform-win/         # robocopy、回收站、OEM 代码页、剪贴板、提示音、外部拖放
│  └─ ft-app/                  # Slint 组件绑定 / 页面模型 / main
├─ ui/
│  ├─ app.slint                # 主窗口、导航、页面切换
│  ├─ theme.slint              # 设计令牌
│  ├─ models.slint             # RowData / ColumnSpec / LogLine / Status
│  ├─ components/              # 导航、输入、按钮、表格、日志、弹窗
│  └─ pages/                   # 22 页，一页一个 .slint
├─ resources/
│  ├─ bin/mozjpeg/             # v1 sidecar（cjpeg.exe / jpegtran.exe）
│  └─ fonts/                   # 可选：内置中文字体（TXT→图片兜底）
├─ tests/fixtures/             # 黄金样例（小文件、配置、库、分片）
└─ docs/parity.md              # 22 页验收矩阵（逐项打勾）
```

说明：初期可以把 `ft-media` / `ft-image` / `ft-archive` / `ft-hashdb` 先放在 `ft-core` 的模块里，等边界稳定再拆 crate。拆 crate 的目的是编译隔离与测试边界，不是形式主义。

### 4.2 分层规则

- `ft-core` 只依赖 `std` + 基础库（serde、thiserror、walkdir 等），**不依赖 Slint、tokio、任何 UI**。
- `ft-tasks` 依赖 tokio，负责调度；领域 crate 不直接读全局状态，通过参数拿到 `TaskCtx`（取消标记、进度回调、日志回调）。
- `ft-app` 是唯一接触 Slint 的 crate：创建组件、绑定模型、注册回调、把任务事件送回 UI 线程。
- `ui/` 不直接访问文件系统，也不做业务判断；所有“能不能做、怎么做”在 Rust 侧决定。
- 每个工具统一暴露两个入口：`plan(params) -> Result<Plan>`（纯函数，产出预览）与 `execute(plan, ctx) -> Result<Summary>`（执行）。

### 4.3 任务引擎

现有 `BgJob` 的语义（后台跑、主线程限量消费、代际号作废旧任务、可取消）在 Rust 里升级为统一 `TaskManager`：

```rust
pub struct TaskId(pub Uuid);

pub enum TaskEvent {
    Started { total: Option<u64> },
    Progress { done: u64, total: Option<u64>, current: Option<String> },
    Log { level: LogLevel, line: String },
    Items { rows: Vec<Row> },          // 批量，单条 ≤ 200 行
    Done { summary: Summary },
    Failed { error: FtError },
    Cancelled,
}

impl TaskManager {
    pub fn start(&self, kind: TaskKind, params: Value, sink: Arc<dyn TaskSink>) -> TaskId;
    pub fn cancel(&self, id: TaskId);
}
```

`TaskSink` 是 UI 无关的抽象（`on_event(TaskEvent)`）；`ft-app` 用一个 Slint adapter 实现它，在 `invoke_from_event_loop` 里更新模型/属性。

约束：

- 进度 10 Hz、日志 20 Hz（超出合并）、Items 每 16 ms 一批；避免把 Slint 事件循环打满。
- 每个任务一个 `CancellationToken`；所有长循环每 N 项检查一次。
- 子进程统一登记：FFmpeg / Robocopy 取消时先 `terminate`，超时再 `kill`；用 Windows Job Object 保证子进程树一起结束。
- 同一类任务限制并发：⑧ 压制 1 个批次、⑨ 合并 1 个、㉑ 每个数据库 1 个、㉒ 1 个；⑪ 音轨提取允许 1–8 个并行（页内配置）。
- 任务结束必须清理：临时文件、`.part`、未完成的输出、子进程句柄。

### 4.4 UI 绑定层（同进程，无 IPC）

Slint 与 Rust 在同一个进程，没有序列化边界；页面通过属性、回调和模型直接连接。

每个页面暴露一组最小接口：

| 类型 | 内容 |
| --- | --- |
| 属性 | 表单值、`running`、`progress`、`page-info`、`selected-count` |
| 回调 | `start-requested` / `preview-requested` / `stop-requested` / `row-toggled(key, checked)` / `page-changed(index)` / `sort-changed(column, ascending)` / `column-resized(index, width)` |
| 模型 | `rows: [RowData]`（当前页 ≤500）、`logs: [LogLine]` |

要点：

- 回调只做参数收集，校验与业务在 Rust；回调内不阻塞 UI，启动任务后立即返回。
- 表格**永远分页**：Rust 的 `query_page(offset, limit, filter, sort)` 只把当前页塞进 `VecModel`，总条数单独给属性。
- 选择按**稳定键**（`rel_path` / 文件 id）保存在 Rust，跨页保留；UI 行只显示勾选状态。
- “全选所有匹配”用一个模式标志 + Rust 按条件操作，不把 10 万个 id 传给 UI。
- 日志走节流模型；CSV 导出由 Rust 直接写文件，不经过 UI。
- 类型就是 `.slint` struct；Rust 侧用 `VecModel` / 自定义 `Model`，不需要 TypeScript 生成。

### 4.5 配置与状态

- 配置位置：可执行文件同目录的 `toolbox_config.json`（便携，不写 AppData）。
- 读取时保留未知键：每个分区用 `serde_json::Map` 存原始值，再用 typed view 取已知键，写回时只改对应键。这样新版本读写不会丢掉旧版本/未来版本的设置。
- 写入：临时文件 + `ReplaceFile`/`rename` 原子替换，进程内加锁；多任务同时保存不互相覆盖。
- 首次启动迁移旧的 4 个分散 json（与 Python 版逻辑一致）。
- 窗口几何：继续记录 `window.geometry` / `scale` / `zoomed` / `nav_width`，Rust 版按 Slint 逻辑像素写入；保证 Python 版还能读、还能恢复到合理位置。
- 表列宽：`tables` 分区按表格 key 存 `{列: 宽度}` 与 `key.scale`，与现有配置完全同构；Slint 的列宽拖拽回调负责写回。

### 4.6 错误与日志

```rust
pub struct FtError {
    pub code: ErrorCode,      // NotFound / PermissionDenied / Conflict / Io / Db / Ffmpeg / Cancelled ...
    pub message: String,      // 面向用户的中文
    pub detail: Option<String>,// 技术细节（日志/展开）
    pub path: Option<PathBuf>,
}
```

- 统一返回 `Result<T, FtError>`；UI 只负责展示，不拼接错误文案。
- 全局 panic hook 写 `文件工具箱_错误日志.txt`（与现版同名同位置）。
- `tracing` 分层：`toolbox.log`（运行日志）、`compressor.log`（⑬ 可选）、扫描根的 `scan_log.txt`（㉑，保持现状）。
- 批量操作的日志必须能定位到具体文件（路径 + 原因），与现有日志字段保持一致。

### 4.7 安全原语（全部工具共用）

放在 `ft-core::fsops`，禁止业务代码绕过：

| 原语 | 语义 |
| --- | --- |
| `unique_path(p)` | 已存在则 `_1`、`_2` …（与现版一致） |
| `move_no_overwrite(src, dst)` | 目标存在即失败；跨卷自动 copy + fsync + 删除源 |
| `rename_two_phase(plan)` | 先全部改临时名，再改正式名；正式名被占则还原并跳过 |
| `atomic_write(path, bytes)` | 同目录临时文件 + 原子替换 |
| `to_long_path(p)` | 需要时加 `\\?\` / `\\?\UNC\` 前缀；数据库/子进程接口自动剥离 |
| `ensure_not_within(child, parent)` | 防止把目标放进源目录导致递归复制 |
| `open_readonly(path)` | 只读打开，失败则按业务规则跳过并记录 |

CLI 层面约定：业务 crate 里不允许直接调用 `std::fs::rename` / `remove_file` / `copy`，统一走 `fsops`（CI 加一条 grep 检查即可）。

### 4.8 并发模型

- 运行时：tokio 多线程；CPU 密集（SHA256、JPEG 编码、文本排版）用 `rayon` 或 `spawn_blocking`，避免阻塞 reactor。
- 文件枚举：`walkdir` + 有界通道，边扫边处理（㉑ 的“流式写 seen 临时表”语义）。
- 数据库：每个库一个写连接（任务内），检索用只读连接池；`busy_timeout=15s`，WAL 与现版一致。
- 进程：`tokio::process::Command` + Job Object；stdout/stderr 用 `CREATE_NO_WINDOW`（Windows）。
- 取消：协作式检查 + 子进程终止；不做“强杀线程”。

### 4.9 外部文件拖放（Slint 的硬限制）

Slint 1.17–1.19 的 `DragArea` / `DropArea` 只支持应用内拖放；从资源管理器拖入文件/文件夹，仍依赖上游 winit 的跨应用拖放（尚未合并）。本项目 ①–⑲ 都依赖拖入，必须在 P0 解决：

1. 从 Slint 窗口取得 HWND（`Window::window_handle()` 或平台接口）。
2. `DragAcceptFiles(hwnd, TRUE)`，子类化 `WndProc` 拦截 `WM_DROPFILES`，并链回原窗口过程。
3. `DragQueryFileW` 取出路径，区分文件/文件夹，通过 `slint::invoke_from_event_loop` 送回当前页模型。
4. 若子类化不可行，退回 OLE `IDropTarget`（`windows` crate）或 `drag-rs`。
5. 若仍失败：所有页面保留“浏览 / 粘贴路径”，拖放区改为“点击选择文件”，功能不缺失但体验降级。
6. winit 跨应用拖放合并后，删除 Win32 桥接，改用 Slint `DropArea`。

验收：单文件、多文件、文件夹、混合拖入；拖到窗口任意位置都能落入当前页；取消拖放不改变状态；不崩溃、不抢焦点。

---

## 5. 依赖替换对照表

| Python | 用途 | Rust 方案 | 风险 / 备注 |
| --- | --- | --- | --- |
| `tkinter` / `customtkinter` | UI | Slint 1.19（`.slint` + Rust） | 原生渲染；表格需自研；外部拖放需桥接 |
| `tkinter.filedialog` | 文件/目录选择 | `rfd` | 原生 Windows 对话框 |
| `Pillow` 解码 | JPG/PNG/WebP/BMP/TIFF | `image` + `webp` | WebP 编码用 `webp` crate |
| `Pillow` JPEG 编码 | ⑫⑬ | `jpeg-encoder`（4:4:4）或 `mozjpeg` sidecar | 与 Pillow 输出不可能逐字节一致，按体积/质量验收 |
| `Pillow` 文字绘制 | ⑯ | `ab_glyph` + `ttf-parser` + `image` | 需支持 `.ttc` 字体集合 |
| `chardet` | 文本编码 | `chardetng` + `encoding_rs` | 检测结果可能与 chardet 不同，用“能正确解码”作为验收 |
| `pycryptodome` | AES-GCM | `aes-gcm` | 格式兼容测试 |
| `hashlib.scrypt` | KDF | `scrypt` | 参数固定 N=32768/r=8/p=1 |
| `pyzipper` / `rarfile` / `py7zr` | 加密包识别 | `zip` / `unrar` / `sevenz-rust2` + 头部解析 | rar 可先解析头部标志，避免 C 依赖 |
| `sqlite3` | 哈希库 | `rusqlite`（`bundled`） | 确保 NOCASE / WAL / URI 只读语义 |
| `ctypes` Win32 | 系统能力 | `windows` crate | 只开需要的 feature，减小编译 |
| `subprocess` | 外部程序 | `tokio::process` | 杀进程树用 Job Object |
| `threading` / `ThreadPoolExecutor` | 并发 | `tokio` + `rayon` | 有界并发 |
| `queue` + `after` 轮询 | 后台→UI | `VecModel` + `invoke_from_event_loop` + tokio mpsc | 节流、批量 |
| `json` | 配置/元数据 | `serde_json` | 保留未知键 |
| `shutil.move` | 跨卷移动 | `fsops::move_no_overwrite` | 复制+校验+删除 |
| `winsound` | 提示音 | `windows` `PlaySound` | 异步播放 |
| `csv` | ㉑ 导出 | `csv` | UTF-8 BOM 与现版一致 |
| `uuid` | 临时名/批次 | `uuid` | v4 |
| `tempfile` | 临时目录 | `tempfile` | 合并重整重试用 |
| `mozjpeg` 二进制 | ⑬ | v1 sidecar；v2 `mozjpeg` crate | FFI 需要 nasm，v1 不引入 |
| `ffmpeg` / `ffprobe` | ⑧⑨⑪ | 外部程序（同现状） | 不内置，按现有搜索顺序 |
| `MediaInfo.dll` | ⑧ | 取消，改 ffprobe | 需验证帧率模式/DV 字段 |

---

## 6. 22 个功能逐项映射

难度：S（0.5–1 人日）/ M（1–3）/ L（3–7）/ XL（7+）。
人日为“逻辑 + 该页 UI + 测试”的合计估算，含 10% 缓冲后见 §8.1。

### 6.1 文件整理 ①–⑦

| # | 功能 | 必须保真的行为 | Rust 实现要点 | 难度 | 人日 | 验收要点 |
| :--: | --- | --- | --- | :--: | --: | --- |
| ① | 文件分组 | 单层扫描；`*`/空=全部；按数量分组 `前缀_1…`；按修改时间归 `YYYY-MM`；排序=文件名/大小、升/降；同名跳过 | `fsops::list_dir` + `naming::parse_suffix` + 稳定排序 + `move_no_overwrite` | M | 3 | 100 文件分成 7 组、年月归档、四种排序结果与 Python 一致 |
| ② | 文件名添加路径 | 相对目录层级用 `-` 连接；非法字符清洗；>255 跳过并列出；两阶段 | `plan_rename` 纯函数 + `rename_two_phase` | M | 2 | 三层目录样本、长名样本、同名冲突样本 |
| ③ | 移动到根目录 | 递归/一层；同名跳过或 `_1`；可选清理空目录 | 遍历 + `unique_path` + `move_no_overwrite` | M | 2 | 递归/非递归、同名跳过/改名两种模式 |
| ④ | 删除空文件夹 | 循环到稳定；不删根；只删空目录 | 迭代 `read_dir` + `remove_dir` | S | 1 | 嵌套空目录、含文件目录、根目录 |
| ⑤ | 实况图分组 | JPEG 内找 `ftyp*`/`moov` 起点；>10KB 才算视频；实况/静态分目录；提取 `videos/<stem>.mp4` | 字节扫描（可后续升级 XMP/MotionPhoto 解析）；`unique_path` | M | 2 | 实况 JPG、普通 JPG、损坏/无视频 JPG |
| ⑥ | 序号重命名 | 拖入文件/文件夹；自然排序；`001.ext` / `001-原名`；仅文件夹选项；两阶段；预览 | 自定义自然排序（与 Python `natural_key` 对齐）+ 两阶段 | L | 4 | 9/10 排序、文件夹纯序号、目标被占还原 |
| ⑦ | 文件名删除 | 删除/添加/替换三模式；从前/从后；含后缀开关；预览 | 与 ⑥ 共享计划/执行器 | L | 4 | 三模式 × 含后缀 × 边界（空名/全删） |

### 6.2 媒体处理 ⑧–⑭

| # | 功能 | 必须保真的行为 | Rust 实现要点 | 难度 | 人日 | 验收要点 |
| :--: | --- | --- | --- | :--: | --: | --- |
| ⑧ | 视频常用压制 | AV1/H.265；NVENC→QSV→软编；三种模式；字幕硬烧（ASS 样式重算）；外挂字幕兜底；逐轨音频；进度/停止；success/error/oversize 归档 | `ft-media::probe`（ffprobe JSON）+ `encode::plan` + 命令构建器 + `tokio::process` | XL | 12 | 10 组参数矩阵命令快照；1080p/720p/GBK 字幕成品抽帧；失败归档 |
| ⑨ | 视频合并 | 自然排序；`concat` + `-c copy`；参数签名分组；逐组选择；章节；重整重试；空间预检；成品时长校验；源视频归档 `已合并` | `Signature` 结构 + 分组算法 + ffconcat + ffmetadata | XL | 12 | A-X/B-Y/C-X 分组；mp4/ts/webm/mkv 输出；章节数校验；坏时间戳重试 |
| ⑩ | 视频横竖屏 | 不调用 ffprobe；读 mp4/mkv/avi/asf/flv/ps/ts 容器 + H.264/HEVC SPS 得宽高；分横屏/竖屏 | 容器解析器移植（`mp4parse` + 自定义 EBML/AVI/FLV/PS/TS） | L | 4 | 每种容器 2 个样本、方形/异常截断边界 |
| ⑪ | 音轨提取 | `-c:a copy`；按编码选容器（AAC→m4a、MP3→mp3、FLAC→flac、Opus→opus、Vorbis→ogg、其余 mka）；`.part` 后改名；已有跳过；并行 1–8 | `probe_audio` + `ext` 映射 + `-f` 指定 muxer + 原子改名 | L | 4 | 六种编码、无音轨、多音轨、重复运行、断电残留 `.part` |
| ⑫ | WebP转JPG | 解码后存 JPEG（quality、4:4:4）；可删源；同名 `_1` | `webp` 解码 + `jpeg-encoder` 4:4:4 | S | 2 | 有损/无损 WebP、透明底、同名冲突 |
| ⑬ | 图片压缩 | mozjpeg cjpeg / jpegtran；libjpeg-turbo 备选；质量估算（DQT）；MPF 不算动图；只读/动图跳过；分类筛选；覆盖/重命名/指定目录 | v1 调 sidecar；`image` 读头判定格式；自写 DQT 解析；`rayon` 并行 | L | 8 | 3000 张导入 ≤3s；类别计数；覆盖不可逆提示 |
| ⑭ | 视频字幕清理 | 主名匹配（casefold）；语言后缀最多剥 3 层；`novideo/` / `nosrt/`；同名 `_1`；仅列出 | `naming::stem_match` + `move_no_overwrite` + 递归剪枝 | M | 3 | `abc.zh.srt`、跨目录同名、递归跳过 `novideo/` |

### 6.3 文本与文档 ⑮–⑱

| # | 功能 | 必须保真的行为 | Rust 实现要点 | 难度 | 人日 | 验收要点 |
| :--: | --- | --- | --- | :--: | --: | --- |
| ⑮ | 图片生成MD | 复制到 `appdata/Image`（6 位随机名）；新建/增量更新；`##` 分节；已有行不动；BOM/换行保留；无新增不改文件 | `pulldown-cmark` 只读解析 or 自写行解析 + 文本行操作 | L | 5 | 新建、增量插入、用户手写内容保留、CRLF/BOM |
| ⑯ | TXT转图片 | 编码自动识别；按字符数折行优先标点；950px 宽；行高=`中`字高+6；PNG；并发 | `chardetng` + `encoding_rs` + `ab_glyph` + `image` | L | 5 | 中文/GBK/UTF-8/BOM、空文件、长行、ttc 字体 |
| ⑰ | TXT合并 | 后缀筛选；递归；相对路径自然排序；来源标注；输出后缀；`_1/_2` | 与 ① 共享排序；流式写入 | M | 3 | 顺序可复现、来源头格式、输出名 |
| ⑱ | TXT重命名 | 取首个非空行；清洗非法字符；编码识别；同名 `_1` | `naming::sanitize` + 原子改名 | M | 3 | 空文件、超长首行、重名、非法字符 |

### 6.4 校验与备份 ⑲–㉒

| # | 功能 | 必须保真的行为 | Rust 实现要点 | 难度 | 人日 | 验收要点 |
| :--: | --- | --- | --- | :--: | --: | --- |
| ⑲ | 加密包分类 | zip 标志位；rar 空密码试读/头部标志；7z 头 AES 编解码器；判断不了单列 | 中央目录/头部解析 + 可选 `unrar`/`sevenz-rust2` | M | 4 | 加密/未加密/损坏/文件名加密 4 类样本 |
| ⑳ | ReSoBackup备份 | RS(2⁸)/0x11d；31 字节头；`.rsmeta` + 尾内嵌；scrypt；AES-GCM；分片发现/恢复 | `reed-solomon-erasure`（先验证矩阵兼容）+ `aes-gcm` + `scrypt` | L | 6 | Python 生成分片→Rust 恢复；Rust 生成→Python 恢复 |
| ㉑ | 硬盘哈希扫描 | 5 种模式；`seen` 临时表 + `LEFT JOIN`；10 万行表格上限；分页/跨页勾选/CSV；跨库检索/查重/双栏比对/合并/上级库；只读零写入；命名互斥体 | `rusqlite` + 同 schema/pragmas + `windows` CreateMutexW + 分页查询 | XL | 30 | 41.9 万文件快速建档 ≤10s；只读不产 `-wal/-shm`；差异写回只删记录 |
| ㉒ | Robocopy极速复制 | `/MT:n` `/Z` `/R:1` `/W:2`；不用 `/MIR`；OEM 代码页解码；返回码 0–7 正常 | `Command` + `encoding_rs` + `GetOEMCP` + Job Object | M | 3 | 多线程/续传/占用文件/中文输出/返回码 |

### 6.5 重点专项设计

#### 6.5.1 ⑧ 视频常用压制

- **探测**：统一 `ffprobe -v error -print_format json -show_streams -show_format -show_chapters`，映射为 `MediaInfo` 结构（宽高、显示宽高、旋转、像素格式、profile/level、帧率 r/avg/VFR、SAR、扫描、HDR 色彩、杜比视界 side_data、音轨编码列表、字幕轨、时长、字节数）。
- **MediaInfo 替代验证**：现版用 MediaInfo 的 `FrameRate_Mode`（VFR/CFR）与杜比视界信息。先用 ffprobe 的 `r_frame_rate` vs `avg_frame_rate` + 现有 `_detect_vfr_by_pts` 兜底；用 20 个真实样本对比 Python 判定结果，确认无缺口后才删除 MediaInfo 依赖。
- **编码器探测**：`ffmpeg -hide_banner -encoders` + 一次 1 秒空片试编，复刻“NVENC 优先 → QSV → 软编”的选择；AV1 不支持硬件时自动切 H.265 的逻辑保留。
- **命令构建**：把 `build_command` 的每个分支拆成纯函数，输出 `Vec<OsString>`；用 `insta` 对“模式 × 编码 × 字幕 × HDR/DV × 旋转 × VFR × 音频兼容”矩阵做快照测试，直接与 Python 版 `build_command` 的结果比对（路径归一化后）。
- **字幕**：保留现有 `strip_ass_override_tags` / `read_ass_playres` / `sub_style` 逻辑；ASS 字号按 PlayRes 反算、外挂字幕语言优先级、GBK 重试，全部按现有测试样本验收。
- **进度**：`-progress pipe:1` + 解析 `out_time_us` / `speed` / `fps`；停止时终止进程树；`success/error/oversize` 归档与“已归档条目从列表移除”逻辑保留。
- **并发**：批内按页配置并发（默认 1）；每批结束刷新列表；失败自动重试一次硬件直通回退（无 hwaccel 的稳定命令）。

#### 6.5.2 ⑨ 视频合并

- **签名结构**：容器家族、视频编码、宽高、像素格式、profile/level、帧率（r/avg/VFR）、SAR、扫描方式、旋转、HDR/DV、codec tag/extradata、音轨签名列表、字幕结构。任何硬条件不同即拆组。
- **分组算法**：先按签名聚类（同参数文件即使中间夹了不兼容文件也归同组），再按文件名自然顺序排列；保留“单文件组是否单独输出”的选择。
- **执行**：容器统一为 MKV 重整（`-c copy`）后 concat；`ffconcat` 文件转义规则与现版一致；章节用 `ffmetadata`，标题为源文件名；ts/webm 跳过并写日志。
- **重试与校验**：直接拼接失败 → 逐段重整为临时 MKV → 再拼；成品时长 < 源总时长（容差按现版）判失败。
- **空间预检**：源总大小 ×1.03 + 1 MB + 512 MB 安全余量；按输出盘汇总；临时目录也检查。
- **移动源视频**：仅移动该组实际参与且合并成功的源文件；默认各自 `已合并`，指定目录则汇总；不覆盖，`_1/_2`；递归扫描跳过 `已合并`。

#### 6.5.3 ⑩ 视频横竖屏

现版完全不依赖 ffprobe，直接解析容器头与 SPS，速度极快。Rust 侧两条路：

1. **优先移植现有解析器**（约 700 行 Python）：MP4 box 遍历、MKV EBML、AVI RIFF、ASF、FLV、PS、TS（PAT/PMT），以及 H.264/HEVC SPS 的宽高提取。位级解析用 `bitvec`/`nom` 或纯手写位读取器；每种容器配 2 个样本做黄金测试。
2. **备选**：`mp4parse`（Firefox 同款）+ `matroska` crate 覆盖 mp4/mkv，其余容器仍需自写；若引入 ffprobe 会违背“纯读头极速”的设计目标，不推荐。

验收：横屏、竖屏、方形、异常/截断文件（归“未知”并可选择移动）。容器旋转矩阵现版未处理，是否顺带支持列为可选增强。

#### 6.5.4 ⑪ 音轨提取

- 保留“先判断输出是否已存在同名音频，再跑 ffprobe”的顺序（几万文件时差别很大）。
- 编码→容器映射与 `-f` muxer 映射照搬；`~ae_xxxx.part` 用 `uuid` 生成，成功后 `fs::rename` 原子改名；同名竞争只有一个成功。
- 多音轨只取第一条，其余条数写日志；无音轨记“跳过·无音轨”。
- 并行 1–8，输出目录按相对路径保留层级；递归可关。
- 拖入文件夹 = 源文件夹；拖入文件 = 取其所在目录（与现版一致）。

#### 6.5.5 ⑬ 图片压缩

- **v1 继续调用 `cjpeg.exe` / `jpegtran.exe`**，参数与现版完全一致（`-quality N -optimize`，非 JPEG 先转 PPM 喂 cjpeg）。这样输出可与 Python 版逐字节对比（同一二进制、同一参数）。v2 再评估 `mozjpeg` crate。
- **质量估算**：移植 `estimate_jpeg_quality`：解析 SOF/DQT，按 IJG 表反推质量；按“质量值缓存表”避免重复计算；只对 `.jpg/.jpeg` 读头。
- **格式判定**：以文件头真实格式为准，避免 `.jpg` 实为 PNG 导致 jpegtran 崩溃；MPF 多画面按 JPEG 主画面处理。
- **分类与筛选**：压缩成功/变大/通过/动图/只读/失败/未处理；列表右键“打开所在文件夹”；覆盖原图明确提示不可逆。
- **导入性能**：目录展开、stat、读量化表全在后台；表格分批插入（每批 40 行）；3000 张 ≤3 秒。

#### 6.5.6 ⑳ ReSoBackup 分片

格式兼容是本项的第一目标，性能第二：

- **RS 矩阵**：GF(2⁸)、本原多项式 `0x11d`、Vandermonde + 顶部单位阵求逆（与 klauspost/reedsolomon 一致）。先接 `reed-solomon-erasure` 并用 Python 生成的分片做双向恢复测试；若矩阵布局不一致，按现有 `_rs_build_matrix` 自实现（约 200 行，含 GF 运算）。
- **分片头**（31 字节，大端）：

  | 偏移 | 长度 | 内容 |
  | --- | --- | --- |
  | 0–3 | 4 | `RSBK` |
  | 4 | 1 | 版本 = 1 |
  | 5–6 | 2 | total_shares |
  | 7–8 | 2 | threshold |
  | 9–10 | 2 | index（0 起） |
  | 11–26 | 16 | batch_id |
  | 27–30 | 4 | data_size |

- **元数据**：`.rsmeta` JSON 字段与现版一致（`version`=2、`batch_id` base64url、`salt`、`kdf{name,n,r,p,key_len}`、`shares`、`threshold`、`original_file_size`、`encrypted_payload_size`、`encrypted_file_name`、`prefix`、`original_file_name`、`encrypted`、`encrypt_file_name`）；分片尾部 `[JSON][SHA256 32B][len 4B]["RSMR"]`。
- **加密**：scrypt(N=32768,r=8,p=1,dklen=32) + AES-256-GCM（12 字节 nonce + 密文 + 16 字节 tag）；文件名加密走同样的 GCM，base64url 无填充。
- **恢复选择**：外部 `.rsmeta` 优先、批次匹配、分片不足时切内嵌元数据、旧分片无内嵌时按 shares/threshold 匹配；所有分支与现版一致。
- **流式处理**：现版整文件读入内存；Rust 版可先保持“整文件读入”（文件是备份对象，通常不大），后续再做大文件流式分片。

#### 6.5.7 ㉑ 硬盘哈希扫描

这是最大的一块，建议**先做数据层，再做 UI**：

- **数据库**：完全沿用现有 schema（`file_records` / `scan_history` + 两个索引），不开新列；WAL + `synchronous=NORMAL`；只读连接用 `mode=ro` URI，必要时 `immutable=1`；没有库时用内存库；`PRAGMA mmap_size` / `cache_size` / `temp_store=MEMORY` 照搬。
- **扫描**：枚举时直接算相对路径（根前缀 + 字符串切片，不调 `canonicalize`），`walkdir` 流式写入 `seen` 临时表（每 2000 条一批）；`LEFT JOIN` 落到 `todo` 临时表；按 2000 条分块读。
- **五种模式**：快速预检（只读、不哈希）、快速建档（写库、不哈希）、完整检查（只读、哈希）、完整建档（写库、哈希）、随机完整检查（只读、按体积伯努利抽样、不遍历目录）。判定规则、差异分类、缺失/删除语义全部照搬。
- **性能目标**：41.9 万文件快速建档 ≤10 秒、预检 ≤7 秒（Python 实测 16.6 / 11.0）；100 万行 `LEFT JOIN` ≤5 秒；表格翻页 ≤30 ms。
- **安全**：写档前“试写 + 回滚”（`PRAGMA user_version`）保留；扫描途中写失败立即停；目录读不到或中途停止不删记录；每个库一个命名互斥体（`CreateMutexW`）。
- **UI**：主列表（12 列、分页 500、跨页勾选、状态列变化文案、悬停全文、右键菜单、CSV 导出）；6 个表格弹窗（管理目录、扫描记录、校验结果、查重、镜像比对双栏、写入范围确认）。这些都在 P0 的 `DataTable` / `Pagination` / `Dialog` 组件上实现，避免每页重复造轮子。
- **跨库能力**：跨库检索、查重、镜像比对全部走只读连接；合库“下级并上级、哈希不被空值覆盖”的 SQL 规则照搬；禁用目录不参与合并与检索。

---

## 7. 数据兼容与迁移

### 7.1 `toolbox_config.json`

- 文件名、位置、分区名、键名保持不变；删除任一分区即恢复该功能默认。
- 未知键原样保留（防止 Rust 版写回时丢掉 Python 版/未来版本的设置）。
- 原子写入；多任务并发保存串行化。
- 旧版 4 个分散 json 首次启动自动并入（逻辑同 `config.py`）。
- 表列宽键名尽量沿用现有 `tables.<key>` 与 `<key>.scale`；若 Slint 表格列 id 变化，映射回旧列名，保证旧配置仍能恢复宽度。

### 7.2 `filehash.db`

- 建库 SQL 原样复制（列、类型、`COLLATE NOCASE`、唯一约束、索引）。
- `status` 仍为 `active` / `deleted`；写档模式“删除记录”语义不变。
- `rel_path` 仍为 `/` 分隔、相对扫描根、大小写不敏感比较。
- `user_version` 不主动修改；只在试写探测时 +1 再回滚。
- 库自身文件（`filehash.db`、`-wal`、`-shm`、`-journal`、`scan_log.txt`、`.merged`、`.broken-*`）继续排除在扫描之外。

### 7.3 RSBK 分片

见 §6.5.6。验收必须做**双向**：Python 备份 → Rust 恢复；Rust 备份 → Python 恢复；并比对分片字节（同一明文、同一盐/批次时，除随机 nonce 外应一致）。

### 7.4 输出命名与目录约定

| 场景 | 规则 |
| --- | --- |
| 压制成品 | `<原名>.crf<q>.mp4` / `<原名>.640p_crf<q>.mp4`；去掉已有的 crf 后缀再拼 |
| 合并成品 | `<首片段>_合并.<mp4/ts/webm/mkv>`；同名 `_1/_2` |
| 序号重命名 | 文件 `001.ext`；文件夹 `001`；前缀模式 `001-原名` |
| 冲突后缀 | `_1`、`_2` …（`get_unique_path` 语义） |
| 归档目录 | `success/`、`error/`、`oversize/`、`已合并/`、`novideo/`、`nosrt/` |
| 中间文件 | `~ae_xxxx.part`、`*.tmp`、`.__tb_tmp_*` |

### 7.5 双版本共存

- beta 期间 Rust 版与 Python 版共用同一份配置与数据库；**不要同时运行**（扫描库有互斥体保护，配置写入是原子替换，但仍建议一次只开一个）。
- Rust 版首次启动前自动备份配置为 `toolbox_config.json.bak`；数据库不自动备份（体积大），文档提示用户先备份。
- 回退：删除 Rust 版目录即可；配置与库保持兼容。

---

## 8. 实施计划

### 8.1 阶段与里程碑

| 阶段 | 范围 | 主要交付物 | 验收标准 | 人日 | 日历（单人） |
| --- | --- | --- | --- | --: | --: |
| P0 骨架 | workspace、Slint shell、设计系统、DataTable 基线、外部拖放桥接、TaskManager、Config、错误/日志、打包原型、CI | 能启动、能切页、能跑一个“假任务” | 22 页空壳可导航；表格 500 行可滚动；资源管理器拖入可用；配置读写兼容 | 16 | 3 周 |
| P1 文件整理 | ①–⑦ | 7 页 + 差分测试 | 7 页验收清单全过 | 18 | 4 周 |
| P2 文本与文档 | ⑮–⑱ | 4 页 + 编码/字体测试 | 中日韩文本、BOM/CRLF、增量 MD | 16 | 3 周 |
| P3 图片 | ⑫⑬ | 2 页 + mozjpeg sidecar + DQT | 3000 张性能、分类准确、覆盖提示 | 10 | 2 周 |
| P4 媒体 | ⑧⑨⑩⑪⑭ | 5 页 + ffprobe 模型 + 命令快照 | 参数矩阵、字幕/HDR、分组/章节、`.part` | 35 | 7 周 |
| P5 校验与备份 | ⑲⑳㉒ | 3 页 + RS 兼容测试 | 双向分片恢复、加密包 4 类、robocopy | 13 | 3 周 |
| P6 哈希扫描 | ㉑ | 数据层 + 主页面 + 6 个弹窗 | 41.9 万文件 ≤10s、只读零写入、合库规则 | 30 | 6 周 |
| P7 收尾 | 全量回归、打包、文档、切换 | 发布候选 | 22/22 验收、性能达标、回退演练 | 14 | 3 周 |

合计约 **152 人日**，含 10% 缓冲约 **167 人日**（按每周 5 人日顺序执行约 33–34 周，≈ 7.5–8 个月）。两人并行时：P0 后 P1–P3 与 P4/P6 分线，预计 **18–22 周**。

关键路径：P0 → P4（⑧⑨ 共享 probe/命令构建）→ P6（㉑）。㉑ 与其它页无强依赖，越早插入越好；如果只有一个人，建议在 P4 之后立刻做 P6，把 P5 的 ⑲⑳㉒ 作为调剂。

### 8.2 分批上线（推荐）

- **Beta 1（约 3.5 个月）**：P0–P3，13 个纯文件/文本/图片工具。风险低、可先用起来，验证新 UI 与任务引擎。
- **Beta 2（约 4.5 个月）**：P4–P7，9 个媒体/校验工具。先 ⑧⑨⑪，再 ⑳㉑㉒。
- 每个 Beta 都保留 Python 版下载入口；Beta 期间收集差异，修完再扩大范围。

### 8.3 每页 Definition of Done

- [ ] 功能清单逐项勾选（本页所有按钮、选项、默认值、记忆项）
- [ ] 与 Python 版差分测试通过（目录树/数据库/命令参数）
- [ ] 错误路径：只读、被占用、同名冲突、超长名、无权限、空目录
- [ ] 取消/停止后无残留：子进程、`.part`、`.tmp`、临时目录
- [ ] 主线程无 >100 ms 阻塞（导入/枚举/统计均在后台）
- [ ] 日志字段与文案评审通过
- [ ] 1000 文件 / 1000 图 / 10 视频样本冒烟
- [ ] 配置记忆项写入后重启仍生效

### 8.4 分支与发布策略

- `main`：Python 版发布线，迁移期间只做 bugfix。
- `feat/rust-migration`：Rust 集成分支（当前分支），方案文档与骨架都落在这里。
- 每阶段从集成分支拉 `feat/rust-p1-fs` 等子分支，PR 合并回集成分支。
- 切换日：给 Python 版打 tag `python-v2.11-final`；Rust 版通过验收后进入 `main`；Python 源码移到 `legacy/python/`（保留一个版本，方便回退与对照）。
- 不在迁移期间改 Python 的功能行为；发现 Python bug，先修 `main`，再同步到 Rust 测试样例。

---

## 9. 测试与验证

### 9.1 单元与属性测试

- `naming`：自然排序（9 < 10、大小写、中文、混合）、后缀解析、文件名清洗、输出名去重。
- `fsops`：`unique_path` 并发、两阶段重命名回滚、跨卷移动、长路径、只读。
- `config`：未知键保留、原子写、旧文件迁移、并发保存。
- 用 `proptest` 生成随机文件名/目录树，验证“绝不覆盖”不变量。

### 9.2 与 Python 的差分测试（核心手段）

Python 模块可以在无 GUI 环境下 import 并直接调用纯函数。做一个 `tests/parity/` 工具：

1. 用固定种子生成 fixture 目录（文件、图片、TXT、视频占位）。
2. 在副本 A 上跑 Python 函数；在副本 B 上跑 Rust 二进制/测试。
3. 输出 `tree.json`：相对路径、大小、SHA256、mtime、目录结构；日志做路径归一化后比对。
4. 差异为零即通过；允许的差异（如临时文件名随机串）在白名单里声明。

㉑ 的差分测试额外比对数据库：`SELECT rel_path, sha256, file_size, mtime, status FROM file_records ORDER BY rel_path` 的 CSV 快照。

### 9.3 媒体测试

- **命令快照**：`insta` 保存 `build_command` 输出；对“编码 × 模式 × 字幕 × HDR/DV × 旋转 × VFR × 音频兼容”矩阵，与 Python 版输出逐项比对。
- **ffprobe fixture**：把真实样本的 ffprobe JSON 存为 fixture，单测不依赖 ffmpeg。
- **集成测试**：`FT_FFMPEG_TESTS=1` 时才跑；用 ffmpeg 生成 3 秒 `testsrc` 小片段，验证合并时长、音轨提取、章节数。
- **成品抽帧**：字幕硬烧用固定样本，抽 3 帧目视验收（人工，不自动化）。

### 9.4 UI 测试

- 用 Slint 的 testing 后端（`slint` 的 `testing` feature）挂载页面组件，模拟点击/键盘，断言属性和回调参数。
- 截图回归：对 ①⑧⑬㉑ 四张基准页在 1280×840、1024×700、150% DPI 下截图，与设计稿比对（允许 2px 字体度量差异）。
- 手工冒烟清单按页维护在 `docs/parity.md`；每页至少覆盖空/加载/错误/运行/完成五态。

### 9.5 性能基准

| 场景 | Python 实测 | Rust 目标 |
| --- | --- | --- |
| 41.9 万文件快速建档 | 16.6 s | ≤ 10 s |
| 41.9 万文件快速预检 | 11.0 s | ≤ 7 s |
| 16.5 万文件（C:\Windows）快速建档 | 8.1 s | ≤ 5 s |
| 100 万行 LEFT JOIN | 4 s | ≤ 5 s（不劣化） |
| 3000 张图片导入+估质 | 2.6 s | ≤ 3 s |
| 表格翻页（40 万条） | ~70 ms | ≤ 30 ms |
| 冷启动（便携目录） | 0.9–3 s | ≤ 1.5 s |

用 `criterion` 做微基准（枚举、SHA256、页查询、JPEG 元数据解析）。

### 9.6 验收矩阵（`docs/parity.md`）

| # | 功能 | 差分测试 | 手工冒烟 | 性能 | 状态 |
| :--: | --- | :---: | :---: | :---: | --- |
| ①…㉒ | 每页一条，共 22 条 | ☐ | ☐ | ☐ | 待迁移 |

---

## 10. 打包与分发

- **构建**：`cargo build --release`；Slint 编译进 exe，无 WebView2、无 Node/TS 构建步骤。
- **便携目录**：exe + `resources/`（mozjpeg、可选字体）+ `toolbox_config.json`；拷走即用，配置/日志写在 exe 同级。
- **安装包**：用 `cargo-packager` / Inno Setup 打 per-user 安装包（无需管理员）；本期可不做 MSI。
- **FFmpeg**：不内置。搜索顺序与现版一致：配置记忆 → exe 同级 → `exe\bin\ffmpeg` → PATH；⑧⑨⑪ 页显示“未找到”与手动指定入口。
- **mozjpeg**：v1 把 `cjpeg.exe` / `jpegtran.exe` 放 `resources/bin/mozjpeg`；缺失时回退纯 Rust JPEG 编码（质量略低），行为与现版降级一致。
- **字体**：优先系统 `Microsoft YaHei`；⑯ 默认 `C:/Windows/Fonts/msyh.ttc`，允许用户自选；可内置 Noto Sans SC 作为兜底（约 10 MB，可选）。
- **体积目标**：便携目录 ≤25 MB（不含 FFmpeg）；单 exe ≤20 MB。对比现版单文件 37 MB。
- **许可**：Slint 为 GPLv3 / 免版税 / 商业三选一；个人/开源项目用 GPLv3，闭源分发用免版税许可，分发前按 Slint 条款确认署名要求。
- **不做**：自动更新、代码签名（本期）；预留更新接口。

---

## 11. 风险登记册

| # | 风险 | 概率 | 影响 | 缓解措施 | 触发信号 |
| :--: | --- | :--: | :--: | --- | --- |
| R1 | Slint 不支持外部文件拖放 | 高 | 高 | P0 做 Win32 `WM_DROPFILES` 桥接；失败则 OLE/`drag-rs`；再失败保留浏览/粘贴，体验降级 | P0 无法从资源管理器拖入 |
| R2 | ⑧⑨ FFmpeg 行为偏差（字幕/HDR/DV/VFR） | 高 | 高 | 命令快照矩阵 + 真实样本验收；MediaInfo 字段先验证再删 | 成品抽帧异常、播放器不识别 DV |
| R3 | ⑳ RSBK 格式不兼容 | 中 | 高 | Python↔Rust 双向恢复测试；矩阵不一致时自实现 | 恢复出乱码/长度不符 |
| R4 | ㉑ SQLite 行为/性能不达标 | 中 | 高 | 同 schema/pragmas；40 万条基准；`LEFT JOIN` 计划复核 | 扫描慢于 Python、只读产生 `-wal` |
| R5 | mozjpeg 构建/FFI 失败 | 中 | 中 | v1 用 sidecar，不引入 FFI；v2 再评估 | 打包机缺 nasm/CMake |
| R6 | 迁移范围蔓延（顺手重构） | 高 | 中 | 锁定“行为等价优先”；每页 DoD；新想法进 backlog | 单页工期超估 50% |
| R7 | Slint 表格需自研，功能/性能不达标 | 中 | 高 | P0 先做 `DataTable` 基线（500 行、列宽、跨页选择）；不达标回退 Tauri | 表格滚动卡顿、列宽/选择做不出 |
| R8 | 长路径/UNC/权限 | 中 | 中 | `fsops::to_long_path`；样本覆盖 `\\?\`、UNC、中文空格 | 深层目录失败 |
| R9 | 中文输入/字体/IME 在 Slint 下异常 | 中 | 中 | P0 验证 `TextInput` 中文输入；系统雅黑 + Noto 兜底；⑯ 字体可配 | 候选框错位、缺字 |
| R10 | 管理员权限下拖放失效 | 已知 | 低 | 文档提示；保留“添加文件/文件夹”按钮 | 用户反馈拖不进 |
| R11 | 杀软误报 | 中 | 低 | 安装包 + 后续签名；不用单文件自解压 | 下载即被拦截 |
| R12 | 大表内存/卡顿 | 中 | 中 | 当前页 500 行、10 万行上限、事件节流 | UI 内存 >300 MB |
| R13 | Slint 许可不合规 | 低 | 中 | 分发前确定 GPLv3 或免版税许可，满足署名要求 | 闭源分发未确认许可 |
| R14 | Slint 版本/API 变化 | 低 | 中 | 固定 1.19，升级按 release notes 逐项回归 | 升级后编译/渲染异常 |

---

## 12. 待确认决策

| 编号 | 决策点 | 推荐 | 影响 |
| :--: | --- | --- | --- |
| D1 | UI 框架：Slint / Tauri / egui | **Slint 1.19（已定）**；表格或拖放 P0 失败时回退 Tauri | 决定技术栈与工期 |
| D2 | Python 版保留多久 | 至少保留 1 个发布周期 + 源码进 `legacy/` | 回退能力 |
| D3 | 是否要求单 exe / 无 WebView2 | Slint 方案可单 exe、无 WebView2；推荐“便携目录 + 安装包” | 分发形态 |
| D4 | 打包形态 | NSIS 安装包 + 便携 zip | 分发方式 |
| D5 | mozjpeg：sidecar 还是 FFI | **v1 sidecar，v2 评估 FFI** | 构建复杂度 vs 启动开销 |
| D6 | MediaInfo：删除还是保留 | **先验证 ffprobe 覆盖，再删除** | ⑧ 的 DV/VFR 判定 |
| D7 | 是否本期做深色主题 | 不做（保持浅色 1:1） | UI 工期 |
| D8 | 是否本期做自动更新 | 不做，预留接口 | 发布运维 |
| D9 | 外部拖放桥接方式 | **先 `WM_DROPFILES`，失败再 OLE/`drag-rs`** | ①–⑲ 的核心入口 |

---

## 附录 A：配置分区与主要键

| 分区 | 主要键 | 使用方 |
| --- | --- | --- |
| `window` | `geometry`、`scale`、`zoomed`、`nav_width` | 主窗口 |
| `compress` | `save_mode`、`outdir`、`out_fmt`、`encoder`、`enable_compress`、`keep_exif`、`quality`、`multithread`、`force`、`enable_log`、`collect_failed`、`faildir` | ⑬ |
| `ffmpeg` | `ffmpeg`（手动路径） | ⑧⑨⑪ |
| `hashscan` | `roots`（已管理目录列表）、`sample_pct` | ㉑ |
| `speedcopy` | 源/目标、`threads`、`restart`、`retry`、`wait`、逐文件日志 | ㉒ |
| `audioextract` | 视频后缀、输出容器、并行数、递归 | ⑪ |
| `subtitleclean` | `source`、`video_exts`、`sub_exts`、`recursive`、`lang_suffix`、`move_nosrt`、`preview_only` | ⑭ |
| `notify` | `encode`、`hashscan` 完成提示音开关 | ⑧㉑ |
| `tables` | 每个表格的列宽 + `.scale` | 所有表格 |

## 附录 B：关键 crate 清单

| 领域 | crate |
| --- | --- |
| UI | `slint` 1.19、`slint-build`、`rfd`（原生文件对话框） |
| 异步/并发 | `tokio`（rt-multi-thread/process/sync/time）、`rayon`、`tokio-util`（CancellationToken） |
| 序列化 | `serde`、`serde_json` |
| 错误/日志 | `thiserror`、`tracing`、`tracing-subscriber`、`tracing-appender` |
| 文件 | `walkdir`、`tempfile`、`dunce`、`fs_extra`（可选） |
| 数据库 | `rusqlite`（features = bundled） |
| 哈希/加密 | `sha2`、`aes-gcm`、`scrypt`、`base64`、`uuid` |
| 纠删码 | `reed-solomon-erasure`（先做兼容验证） |
| 图片 | `image`、`webp`、`jpeg-encoder`、`ab_glyph`、`ttf-parser` |
| 文本编码 | `chardetng`、`encoding_rs` |
| 压缩包 | `zip`、`unrar`（可选）、`sevenz-rust2`（可选） |
| Windows | `windows`（Storage/Shell/Threading/Globalization/Media/Audio/UI） |
| 测试 | `insta`、`proptest`、`criterion`、`assert_cmd`、Slint testing backend |

## 附录 C：迁移检查清单（开工前）

- [ ] 确认 D1（Slint 1.19）与 D9（外部拖放桥接方案）
- [ ] 评审 `docs/slint-ui-design.md` 与四张预览图
- [ ] 冻结 Python 功能（只修 bug），建立 `python-v2.11-final` 基准
- [ ] 准备 20 个真实视频样本、1000 张图片、1000 个 TXT、一个 40 万文件的扫描根
- [ ] 采集 Python 版基线数据：各页输出目录树、命令参数、扫描耗时、内存
- [ ] 建立 `docs/parity.md` 22 页矩阵
- [ ] 搭好 CI：Windows runner 上 `cargo fmt` / `clippy` / `test` / `build`，加 Slint 截图回归
- [ ] 决定首批 Beta 范围（建议 P0–P3）
