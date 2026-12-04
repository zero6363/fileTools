# ft-app（Rust / Slint 版文件工具箱）

21 个工具页面全部实现（01–21，其中 06「文件名处理」内含序号重命名模式），界面用 Slint，业务逻辑在 `crates/ft-app/src`。当前版本 **r3.3.7**。

与 Python 版（`../toolbox`）行为对齐，靠两样东西兜底：单元测试 + 差分测试。

## 构建与运行

```powershell
cargo run -p ft-app -- --page=7      # --page 为 0 起的导航序号
```

日常改完代码要试跑，双击 `rust\测试启动.bat` 即可：它会先编译 debug 版再启动，不做打包；命令行参数会原样转给程序（如 `测试启动.bat --page=7`、`测试启动.bat --cli 1 --src D:\样本`）。脚本会在编译前检查 `ft-app.exe` 是否还在运行（Windows 会锁住 exe，导致覆盖失败）。

工具链由 `rust-toolchain.toml` 固定为 `stable-x86_64-pc-windows-msvc`：

- 本机已装 VS 生成工具 2022（`D:\ProgramData\VSBuildTools`），Rust 会自动找到 `link.exe`，不需要开「开发者命令提示符」。
- CRT 为静态链接，发布包只依赖系统 DLL（kernel32 / user32 / shell32 等），不需要附带 vcruntime。
- 没有 MSVC 的机器可显式改用 GNU：`cargo +stable-x86_64-pc-windows-gnu --target x86_64-pc-windows-gnu build --release`。

## 打包

```cmd
rust\打包.bat            :: 默认 MSVC
rust\打包.bat --gnu      :: 改出 MinGW 版
```

脚本内容全 ASCII（cmd 按 OEM 代码页解析 .bat，中文正文会被截断执行）。Release 包会组装可执行文件、`bin\mozjpeg`（13 图片压缩用），存在 `bin\ffmpeg` 时一并带上，并在最后自动启动一次做冒烟。

debug 包走另一条固定更新文件夹：

```cmd
rust\打包-debug.bat       :: 或直接运行 rust\build-debug.bat
```

约定：release 包与 debug 包使用各自独立的输出目录，互不覆盖；具体路径以脚本输出为准。

## 无界面 CLI（差分测试用）

```cmd
ft-app.exe --cli 16 --src D:\样本 --text .txt
ft-app.exe --cli 6  --src D:\样本 --select 0 --text 2 --number 2
```

- `--cli` 的页码是 **1 起**（与文档编号一致），内部工具表是 0 起。
- 输出 `LOG<TAB><级别><TAB><消息>` 与 `RESULT<TAB><OK|ERR><TAB><汇总>`，退出码 0 / 1 / 2。
- 参数：`--src --out --text --text2 --number --select --check1..--check4`。

## 测试

```powershell
cargo test -p ft-app                     # 136 项单测
python rust\tests\diff\run_diff.py       # Python ↔ Rust 差分测试
```

差分脚本对同一份样本跑两遍（Python 真实函数 vs Rust CLI），比对整棵目录树（相对路径 + 内容哈希 + 空目录），覆盖主要文件操作、ReSoBackup 双向备份恢复和哈希库互操作。视频压制 / 合并依赖真实转码与分组勾选，目前以手工冒烟为主，见 `docs/parity.md`。

## 结构

| 模块 | 对应页面 |
| --- | --- |
| `grouping.rs` / `flatten.rs` / `empty_dirs.rs` / `rename.rs` | 01 文件分组 / 02 文件名添加路径 / 03 移动到根目录 / 04 删除空文件夹 |
| `tools.rs`（`page_live`） | 05 实况图分组 |
| `fsops.rs` + `rename_tools.rs` | 06 文件名处理（两阶段改名、预览） |
| `encode.rs` / `video_merge.rs` | 07 视频常用压制 / 08 视频合并 |
| `orientation.rs` / `audio_extract.rs` / `ffmpeg.rs` | 09 视频横竖屏识别 / 10 音轨提取（含 ffmpeg 定位） |
| `subtitle_clean.rs` | 11 视频字幕清理 |
| `tools.rs`（`page_webp`） | 12 WebP 转 JPG |
| `image_compress.rs` | 13 图片压缩（mozjpeg） |
| `docs.rs` | 14 图片生成 MD / 15 TXT 转图片 / 16 TXT 合并 / 17 TXT 重命名 |
| `archives.rs` | 18 加密包分类 |
| `rsbackup.rs` | 19 ReSoBackup 备份（与 Go/Python 逐字节兼容） |
| `hashscan.rs` | 20 硬盘哈希扫描（SQLite，同库结构） |
| `robocopy.rs` | 21 Robocopy 极速复制 |

## 已知限制

1. 06 文件名处理支持「添加文件 / 添加文件夹」和拖入列表；与 Python 的差别仅在列表项管理细节。
2. 07 视频压制支持硬烧字幕（内嵌文字轨 / 同名外挂）与杜比视界元数据写回；不做逐帧 HDR 元数据转换。
3. 08 视频合并支持逐组 / 逐片段勾选、书签（章节，默认关闭）、合并后移动源视频到自定义目录；ts / webm 成品不写章节，逐帧 HDR 元数据不转换。
4. 19 ReSoBackup 只有备份 / 恢复；20 硬盘哈希扫描支持合并库（向上 / 子目录）与 CSV 导出。
5. 10 音轨提取的 ffmpeg 按「程序目录 → bin\ffmpeg → PATH」查找，没有手动指定入口。
