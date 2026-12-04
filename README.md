# 文件工具箱 · Rust 桌面版

Windows 上的本地批量文件处理合集：把 **21 个常用工具**放进同一个窗口，左侧纵向菜单切换即可使用。当前主线用 **Rust + Slint** 重写，所有操作都在本机完成，不联网、不上传文件。

> **设计原则：只做整理，不做破坏。** 移动、重命名、覆盖类操作都带防覆盖策略：同名跳过或自动改名、两阶段重命名、先预览后执行；宁可跳过，也不误删、误覆盖。

当前版本：**r3.3.7** · [下载最新 Release](https://github.com/zero6363/fileTools/releases/latest)

## 功能一览

| 编号 | 工具 | 能做什么 |
| :--: | --- | --- |
| 01 | 文件分组 | 按数量（每组 N 个，可先按文件名 / 大小排序）或按年月把文件分到子文件夹 |
| 02 | 文件名添加路径 | 把目录层级写进文件名，例如 `根目录-子目录-原名` |
| 03 | 移动到根目录 | 把所有子目录里的文件提升到根目录，同名跳过或自动改名 |
| 04 | 删除空文件夹 | 循环清理嵌套的空目录，保留所选根目录 |
| 05 | 实况图分组 | 识别安卓实况图（JPEG 内嵌视频），分出实况图 / 静态图，可提取 mp4 |
| 06 | 文件名处理 | 序号重命名、添加、替换、删除四种模式，批量预览后执行 |
| 07 | 视频常用压制 | FFmpeg 批量压制：AV1 / H.265，硬件编码器自动选择，支持硬烧字幕、源文件归档 |
| 08 | 视频合并 | 参考 LosslessCut「连接文件」：自然排序、`-c copy` 不转码，按编码参数自动拆组，逐组选择合并 |
| 09 | 视频横竖屏识别 | 读视频头判断横屏 / 竖屏并分文件夹，不读完整文件，速度快 |
| 10 | 音轨提取 | 从视频里原样抽出音轨（`-c:a copy`），按编码自动选 m4a / mp3 / flac / mka |
| 11 | 视频字幕清理 | 双向清理字幕与视频的配对残留，支持 `abc.zh.srt` 语言后缀、反向处理、仅列出预览 |
| 12 | WebP 转 JPG | WebP 批量转 JPEG，可转完删除原文件 |
| 13 | 图片压缩 | mozjpeg Huffman 无损优化 / libjpeg-turbo 重压缩，按成功 / 变大 / 通过 / 动图分类 |
| 14 | 图片生成 MD | 复制图片并生成 Markdown 索引，支持增量更新 |
| 15 | TXT 转图片 | 把 TXT 批量渲染成 PNG，中文自动换行 |
| 16 | TXT 合并 | 按后缀把多个文件合并成一个，保留来源标注，自然排序 |
| 17 | TXT 重命名 | 用 TXT 第一行的文字作为文件名 |
| 18 | 加密包分类 | 扫描压缩包，把加密的挑出来移到指定文件夹 |
| 19 | ReSoBackup 备份 | Reed-Solomon 纠删码分片备份，任意 K 份即可恢复，可选 AES-256-GCM 加密 |
| 20 | 硬盘哈希扫描 | 冷数据建档 + 增量校验：五种模式、差异跨页多选写回、多目录管理、跨库检索、镜像比对 |
| 21 | Robocopy 极速复制 | 封装系统 Robocopy，多线程 `/MT`、断点续传 `/Z`，相同文件自动跳过 |

## 硬盘哈希扫描（20）

回答两个问题：**这块盘上的文件还是原来那个吗？哪些文件不见了？**

- **五种模式**：快速预检（只读、不算哈希）/ 快速建档 / 完整检查 / 完整建档 / 库内抽查。库内抽查不遍历目录，只从库里已算过哈希的记录按体积抽检，适合几 TB 冷数据盘快速复核。
- **差异写回**：新增 / 更新 / 缺失差异支持跨页多选，只写回勾选行；不算哈希的模式写回时清空旧哈希。
- **结果表**：每页 500 条，页码输入可跳转；「相对路径 / 大小 / 修改时间 / 上次校验」支持点击列头升序 / 降序，空值始终排在最后；列宽拖拽后写入用户配置，重启恢复。
- **跨库管理**：多目录统一管理、跨库检索、查重复文件、两目录左右双栏比对、子库合并 / 用上级库。
- **长时间扫描不假死**：结果表只生成当前页 500 行，路径解析、库统计放到后台线程；实测枚举 `D:\` 52 万文件时窗口保持可响应。
- **低速扫描**：默认开启，按约 50 MB/s 节流读取；取消状态在本次运行内保持，重启恢复默认开启。

## 下载与运行

- **系统**：Windows 10 / 11（64 位）。
- **单文件 exe**：从 [Releases](https://github.com/zero6363/fileTools/releases/latest) 下载 `FileToolbox-Rust.exe`，放到任意文件夹双击运行，无需安装。
- **图片压缩**：把 `bin/mozjpeg/` 放在 exe 同目录；缺失时会回退到内置编码器。
- **FFmpeg**：不内置。视频压制 / 合并 / 音轨提取需要系统 PATH 或程序目录旁的 `bin/ffmpeg/ffmpeg.exe`；没有 FFmpeg 不影响其它工具。
- **配置与日志**：统一写入 `%APPDATA%\FileToolbox-Rust\`，不写系统目录；删除该目录即可恢复默认。
- **便携性**：程序本身不联网；扫描库 `filehash.db` 建在扫描根目录，可随硬盘一起搬走。

## 从源码构建

需要 Rust stable（MSVC 工具链）和 Visual Studio Build Tools 2022：

```powershell
cd rust
cargo run -p ft-app                 # 启动 GUI
cargo test -p ft-app                # 运行单元测试
cargo build --release -p ft-app     # 构建 release
```

- 工具链由 `rust/rust-toolchain.toml` 固定为 `stable-x86_64-pc-windows-msvc`，CRT 静态链接，发布包不依赖 vcruntime。
- 没有 MSVC 时可改用 GNU 工具链，详见 [`rust/README.md`](rust/README.md)。
- 一键打包脚本：`rust\打包.bat`（release）、`rust\打包-debug.bat`（debug）；产物路径与冒烟流程以脚本输出为准。

## 技术栈

- **UI**：Slint 1.19，单窗口 + 左侧导航，页面按需构建。
- **业务**：Rust；SQLite（`rusqlite` bundled）保存哈希索引；FFmpeg 负责视频 / 音频处理。
- **平台**：Windows 10 / 11 x64，静态 CRT；无 WebView2、无 Node/TS 构建步骤。
- **测试**：`cargo test -p ft-app` 136 项通过；另有 Python ↔ Rust 差分脚本覆盖主要文件操作。

## 项目结构

```text
fileTools/
├─ rust/                 当前主线：Rust + Slint
│  ├─ crates/ft-app/     业务逻辑与入口
│  ├─ ui/                Slint 页面与组件
│  ├─ tests/             差分测试
│  └─ README.md          构建、打包、CLI 与模块说明
├─ toolbox/              早期 Python 版源码（行为对照用）
├─ docs/                 设计、迁移与 UI 交互文档
├─ bin/                  mozjpeg 等外部工具
└─ README.md
```

## 数据安全

- 分组 / 移动遇到同名文件：跳过或自动改名，绝不覆盖。
- 重命名使用两阶段改名（先临时名，再目标名），执行前必须预览。
- 视频合并只移动实际参与合并的源文件；未参与的文件和成品不动。
- Robocopy 不使用 `/MIR`，目标里多出来的文件原样保留。
- 哈希写回只写勾选行；合并数据库时不会用空哈希覆盖已有哈希。

## 常见问题

**Q：双击 exe 被 SmartScreen 拦截？** A：发布包没有代码签名，Windows 会提示“未知发布者”；确认来源后点「更多信息 → 仍要运行」。

**Q：视频工具提示找不到 FFmpeg？** A：把 `ffmpeg.exe`、`ffprobe.exe` 放进程序目录或 `bin\ffmpeg\`，也可以加入系统 PATH。

**Q：配置乱了怎么恢复默认？** A：关闭程序，删除 `%APPDATA%\FileToolbox-Rust\`；扫描库 `filehash.db` 在扫描根目录，需要单独删除。

**Q：Python 版还在吗？** A：`toolbox/` 和 `文件工具箱.py` 是早期 Python 版源码，保留用于行为对照和差分测试；当前发布主线是 `rust/`。

## 文档

- [Rust 构建、打包、CLI 与模块说明](rust/README.md)
- [哈希扫描 UI 交互规范](docs/ui/21-hashscan-ui-interactions.md)
- [Rust 迁移计划](docs/archive/rust-migration-plan.md)
- [更新记录](https://github.com/zero6363/fileTools/releases)
