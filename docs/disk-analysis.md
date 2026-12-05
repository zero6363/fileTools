# 硬盘分析（22）

## 目标

回答两个问题：

- 指定时间 / 大小范围内新增或修改了哪些文件？
- 哪些文件已经超过 N 天没有修改？
- 哪个文件夹的文件数量增长最多，哪个文件夹的体积增长最多？

搜索范围支持 Everything 高级语法；创建时间、修改时间、文件大小是可独立勾选的范围条件，「未修改超过 N 天」是独立的时间下限条件。

## 数据通道

采用 **本机 Everything + Everything SDK 3 + Network Index**：

```text
文件工具箱（Rust）
  └─ Everything3_x64.dll（嵌入 exe，运行时释放）
       └─ 本机 Everything 1.5（命名管道 Everything IPC）
            ├─ 本机 NTFS 索引
            └─ Network Index：\\192.168.1.5 的 Everything Server
```

选择这条通道的原因：

- 一次查询同时覆盖本机和 NAS；MFT / USN 只能读本机卷，SMB 不暴露 NAS 的变更日志。
- SDK 能拿到 `size`、`date_created`、`date_modified`；HTTP Server 1.0.5.6 的 JSON 只有修改时间，没有创建时间。
- 查询和过滤都在 Everything 进程内完成，5,000 条一页，几万条通常在一秒内。

ETP（`127.0.0.1:2121`）和 HTTP（`127.0.0.1:801`）仍可作为独立数据源，但当前页面只接 SDK。

## 搜索范围与管理

主界面的「搜索范围」是一个可输入的下拉框：

- 可以填本机路径、UNC 路径，例如 `\\192.168.1.5\BaiduNetdiskDownload`；
- 也可以直接填 Everything 语法，例如 `"\\192.168.1.5\BaiduNetdiskDownload\" ext:arw`；
- 每次开始分析，非空范围自动写入管理列表，最近使用的排在最前；
- 「管理」窗口可添加当前范围、浏览添加、移除、清空、双击设为当前范围；
- 管理文件：`%APPDATA%\FileToolbox-Rust\change_roots.txt`，一行一个范围，最多保留 100 条。

纯路径会按「包含子目录」开关自动转换：

| 包含子目录 | 生成片段 | 含义 |
| --- | --- | --- |
| 勾选 | `"D:\Photos\"` | 路径前缀，包含所有子目录 |
| 不勾选（默认） | `parent:"D:\Photos"` | 只查直接位于该目录下的文件 |

注意：高级语法原样使用；「包含子目录」只对纯路径生效，高级表达式里的 `parent:` / `ancestor:` 由用户自己控制。

## Everything 高级搜索语法

页面可用的核心语法：

| 语法 | 含义 | 示例 |
| --- | --- | --- |
| `dc:` / `date-created:` | 创建时间，支持分钟 | `dc:2026-12-05T09:37..2026-12-05T23:59` |
| `dm:` / `date-modified:` | 修改时间，支持分钟与开区间 | `dm:<2026-11-05T10:22`、`dm:today` |
| `da:` | 访问时间 | `da:7days` |
| `rc:` | 最近变更时间 | 需要启用 `index_recent_changes`，当前未启用 |
| `size:` | 文件大小 | `size:>=10mb`、`size:1mb..50mb`、`size:<1mb` |
| `size-on-disk:` | 磁盘占用 | `size-on-disk:>=1gb` |
| `file:` | 只要文件 | `file:` |
| `folder:` | 只要文件夹 | `folder:` |
| `ext:` | 扩展名，分号分隔 | `ext:jpg;png;arw` |
| `path:` | 路径包含 | `path:2026.9.27` |
| `parent:` | 直接父目录 | `parent:"D:\Photos"` |
| `ancestor:` | 任意上级目录 | `ancestor:"\\NAS\share"` |
| `depth:` / `parent-count:` | 目录深度 | `depth:2` |
| `"..."` | 引号内按纯文本 | `"momo_Anp中村十字黑与白"` |
| 空格 | AND | `dc:today file: size:>=10mb` |
| `\|` | OR | `ext:jpg\|png` |
| `!` | NOT | `!ext:tmp` |
| `< >` | 分组 | `<ext:jpg\|png> size:>=10mb` |
| `case:` / `nocase:` | 区分 / 不区分大小写 | `case:README` |
| `regex:` | 正则 | `regex:^IMG_\d+` |
| `whole:` / `wfn:` | 全名匹配 | `wfn:report.pdf` |
| `prefix:` / `suffix:` | 前缀 / 后缀 | `prefix:IMG_` |
| `sort:` | 排序 | `sort:size`、`sort:date-modified` |
| `count:` | 限制结果数 | `count:1000` |

日期常量：`today`、`yesterday`、`7days`、`mtd`、`ytd`。

注意事项：

- 不带尾随 `\` 的路径是前缀匹配，`D:\Media` 可能匹配到 `D:\Media2`；要限定“这个文件夹及其子目录”，写成 `"D:\Media\"`。
- 只查当前目录用 `parent:"D:\Media"`，不要写成路径前缀。
- 网络索引的 `type` / `attributes` 不可用，不能靠属性判断文件夹；必须显式加 `file:` 或 `folder:`。
- 路径含空格时用双引号包住整个路径。

官方文档：

- <https://www.voidtools.com/support/everything/searching/>
- <https://www.voidtools.com/support/everything/search_functions/>
- <https://www.voidtools.com/support/everything/search_syntax/>
- <https://www.voidtools.com/support/everything/search_modifiers/>

## 页面如何拼查询

页面条件：

- 搜索范围：路径或 Everything 语法，可留空（全部索引）
- 创建时间：勾选后填开始、结束日期时间，生成 `dc:YYYY-MM-DDThh:mm..YYYY-MM-DDThh:mm`
- 修改时间：勾选后填开始、结束日期时间，生成 `dm:YYYY-MM-DDThh:mm..YYYY-MM-DDThh:mm`
- 未修改超过：勾选后填天数 N，按点击「开始分析」时的本机时间计算 `stale_before`，生成 `dm:<YYYY-MM-DDThh:mm`
- 文件大小：勾选后填最小 / 最大 MB；只填一边时生成 `size:>=Nmb` 或 `size:<=Nmb`
- 包含子目录：默认勾选，纯路径生成 `"路径\"`；取消勾选后生成 `parent:"路径"`
- 结果排序：查询前设置 `SetSearchSort(size, descending)`，先按体积从大到小排，再按上限截取

页面上「未修改超过」与创建/修改时间范围互斥：勾选未修改筛选会关闭另外两类时间条件，重新勾选任一日期范围会关闭未修改筛选，避免默认的“今天创建”条件与“30 天未修改”叠加成不可能满足的查询。
- `file:` 固定加上，目录不计入文件数和体积

示例：

```text
// 只查当前目录，创建时间 2026-12-05 09:37 ~ 23:59
parent:"\\192.168.1.5\BaiduNetdiskDownload" dc:2026-12-05T09:37..2026-12-05T23:59 file:

// 递归查询，创建时间 + 大小 50~100 MB
"\\192.168.1.5\BaiduNetdiskDownload\" dc:2026-12-05T09:37..2026-12-05T23:59 size:50mb..100mb file:

// 搜索范围直接写高级语法
"\\192.168.1.5\BaiduNetdiskDownload\" ext:arw dc:2026-12-05T09:37..2026-12-05T23:59 file:

// 递归查询，超过 30 天未修改
"\\192.168.1.5\BaiduNetdiskDownload\" dm:<2026-11-05T10:22 file:
```

关键点：

1. 纯路径先去掉末尾 `\`，再按子目录开关补 `\` 或套 `parent:`。
2. 高级语法不自动改写，直接作为查询前缀；页面仍会追加勾选的时间 / 大小条件和 `file:`。
3. 日期时间按本机时区格式化为 `YYYY-MM-DDThh:mm`，分钟直接进入 Everything 查询，不做本地二次筛选。
4. 「未修改超过」的截止时间以点击「开始分析」时的本机时钟为准；查询文本一旦生成，不随窗口停留时间自动变化。
5. `size:`、`dc:`、`dm:` 都在 Everything 进程内过滤，不走本地二次筛选。
6. 分页用 `SetSearchViewportOffset` + `COUNT`，每页 5,000 条；第一页不设置 offset。
7. 结果按完整路径去重。分页期间索引可能继续变化，报告总数取 `max(首屏总数, 实际唯一文件数)`。

## 统计口径

- **文件数**：去重后的文件条数；目录不计。
- **总大小**：逐条累加 `size`。网络索引的 `GetResultListTotalSize` 返回 N/A，不能直接用。
- **一级文件夹**：相对搜索根目录的第一层文件夹；根下直接文件归入 `(根目录)`。纯路径和带引号路径前缀的高级表达式都会先提取路径再相对分组。
- **所在文件夹**：按文件实际所在的父文件夹分组；搜索范围内显示相对目录，范围外保留完整父目录。
- **数量最多 / 体积最多**：分别按文件数、字节数排序，两者可能不是同一个文件夹。
- **文件夹增长排行**：默认按所在文件夹汇总，按体积降序；体积占比使用横向进度条展示，并标注百分比。页面只展示前 50 个文件夹，完整分组仍保留在报告与 CSV 中。
- **页面不再显示归档文件、时间分布、文件明细和类型构成**；需要逐文件数据时使用「导出 CSV」。
- **默认状态**：创建时间勾选为今天 00:00–23:59，包含子目录默认勾选，未修改筛选关闭，文件夹排行默认按所在文件夹；取消勾选时纯路径生成 `parent:`。

## 验证样例

查询：

```text
"\\192.168.1.5\BaiduNetdiskDownload\" dc:2026-10-30..2026-11-04 file:
```

结果：

- 57 个文件，2,605,364,641 字节（2.43 GiB），约 9–15 ms。
- 数量最多：`2026.9.27｜RAW以及xmp调色文件`，36 个 / 1.09 GiB（仅 CLI 输出）。
- 体积最多：`2026.6.14居家人像`，21 个 / 1.34 GiB（仅 CLI 输出）。
- 类型：ARW 38 个 / 2.42 GiB；XMP 17 个 / 4.0 MiB；DOCX 2 个 / 1.5 MiB。

`parent:` 验证：

```text
parent:"\\192.168.1.5\BaiduNetdiskDownload" dc:2026-10-30..2026-11-04 file:
```

直接位于共享根下的文件为 0 个，说明没有递归；勾选「包含子目录」后恢复 57 个。

大小范围 `size:50mb..100mb` 得到 38 个 ARW / 2.42 GiB，说明范围过滤在 Everything 查询阶段生效。

页面选择 `2026-12-05 09:37` 至 `23:59` 时，UI 实际生成：

```text
dc:2026-12-05T09:37..2026-12-05T23:59 file:
```

启用「未修改超过 30 天」时会自动关闭创建/修改时间，实际生成：

```text
dm:<2026-11-05T10:22 file:
```

分钟级时间与未修改截止点都进入查询文本；截止点中的 `10:22` 是点击「开始分析」时的本机时间。

本机 `D:\code\fileTools` 关闭创建时间条件后：33,844 个文件 / 42.04 GB；页面文件夹排行只展示前 50。

## 排序、删除与索引

- **文件夹排行按体积降序**，不是按文件数。一个文件夹可能文件更多但总体积更小，因此会排在体积更大的文件夹之后。
- 每次「开始分析」都会重新查询 Everything 当前索引，生成一份结果快照；页面不会自动增量更新。
- 分析前删除文件：下一次分析不再计入该文件，相关文件夹体积和文件数会下降。
- 分析后删除文件：当前页面和已导出的 CSV 仍是旧快照，需要重新分析才会更新。
- 删除到回收站后，原路径下不再有这个文件，因此默认不计入；只有把回收站本身纳入搜索范围才会算到。
- NAS 网络索引可能有短暂刷新延迟，刚删除的文件偶尔还会在极短时间内出现在下一次查询中；等索引刷新后重新分析即可。

## 代码位置

- 数据层与 SDK FFI：`rust/crates/ft-app/src/changes.rs`
- 页面：`rust/ui/pages/change-page.slint`
- 日期时间选择器：`rust/ui/components/date-time-picker.slint`（项目内自定义中文弹窗，320×392px，周一开头，日期与时间一体化；不使用 `std-widgets` 的 `DatePickerPopup` / `TimePickerPopup`）
- 范围管理弹窗：`rust/ui/components/change-root-dialog.slint`
- 行模型：`rust/ui/models.slint`
- 页面路由与属性：`rust/ui/app.slint`（page 22）
- 回调与导出：`rust/crates/ft-app/src/main.rs`
- SDK DLL：`bin/Everything-SDK/dll/Everything3_x64.dll`，编译时 `include_bytes!` 嵌入，运行时释放到 `%TEMP%\file-toolbox\everything-sdk-*`

命令行验证：

```powershell
cd rust
cargo run -p ft-app -- --changes-probe `
  --scope '\\192.168.1.5\BaiduNetdiskDownload' `
  --created-start 2026-10-30 --created-end 2026-11-04 `
  --subdirs --min-mb 50 --max-mb 100 `
  --csv .\changes.csv
```

`--changes-probe` 还支持 `--modified-start` / `--modified-end`、`--stale-days`、`--max-mb`、`--limit`；不传 `--subdirs` 时纯路径使用 `parent:`。日期时间接受 `YYYY-MM-DD HH:mm`、`YYYY-MM-DDTHH:mm` 或纯日期：

```powershell
cargo run -p ft-app -- --changes-probe `
  --scope 'D:\code\fileTools' `
  --stale-days 30 `
  --csv .\changes.csv
```

## 限制

- 需要本机 Everything 1.5 常驻，并在「工具 → 选项 → 索引 → 网络」中连上 NAS 的 Everything Server。
- NAS 端需要开启 Everything Server / ETP，并允许本机访问。
- 需要勾选 `Index date created`，否则 `dc:` 查不到创建时间。
- 网络索引离线时，SDK 只能看到合并索引，页面无法像 ETP 那样单独判断“NAS 离线”；查询结果为空时需检查 Everything 的网络索引状态。
- `GetResultFullPathNameW` 在加了属性请求后返回空，路径要用 `GetResultPropertyTextW(..., property_id=1)` 读取。
- 结果先按体积降序，再取前 100,000 条；只有真正达到上限时才标记截断，分页去重造成的少量数量差不算截断。超过后页面显示「已扫描 100,000 / 共 N」和「扩到 30 万」按钮，仍超限时按钮变为「扫描全部」，CSV 只含当前已扫描部分。
- `SetSearchSort(size, descending)` 在 SDK 搜索阶段排序；不是只对当前 10 万条本地排序。
- HTTP Server 1.0.5.6 不支持返回创建时间，不能替代 SDK 做 `dc` 分析。
