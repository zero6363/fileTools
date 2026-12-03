# ft-app（Rust / Slint 版文件工具箱）

22 页工具全部实现，界面用 Slint，业务逻辑在 `crates/ft-app/src`。
与 Python 版（`../toolbox`）行为对齐，靠两样东西兜底：单元测试 + 差分测试。

## 构建与运行

```powershell
cargo run -p ft-app -- --page=8      # --page 为 0 起的导航序号
```

日常改完代码要试跑，双击 `rust\测试启动.bat` 即可：它会先编译 debug 版再启动，不做打包；
命令行参数会原样转给程序（如 `测试启动.bat --page=8`、`测试启动.bat --cli 1 --src D:\样本`）。
脚本会在编译前检查 `ft-app.exe` 是否还在运行（Windows 会锁住 exe，导致覆盖失败）。

工具链由 `rust-toolchain.toml` 固定为 `stable-x86_64-pc-windows-msvc`：

- 本机已装 VS 生成工具 2022（`D:\ProgramData\VSBuildTools`），Rust 会自动找到 `link.exe`，不需要开「开发者命令提示符」。
- CRT 为静态链接，发布包只依赖系统 DLL（kernel32 / user32 / shell32 等），不需要附带 vcruntime。
- 没有 MSVC 的机器可显式改用 GNU：`cargo +stable-x86_64-pc-windows-gnu --target x86_64-pc-windows-gnu build --release`。

## 打包

```cmd
rust\打包.bat            :: 默认 MSVC
rust\打包.bat --gnu      :: 改出 MinGW 版
```

脚本内容全 ASCII（cmd 按 OEM 代码页解析 .bat，中文正文会被截断执行）。产物：

- `dist\FileToolbox-Rust\FileToolbox-Rust.exe`（release 更新文件夹）
- `dist\FileToolbox-Rust\bin\mozjpeg\`（cjpeg / jpegtran，⑬ 图片压缩用）
- `dist\FileToolbox-Rust.zip`
- 最后自动启动一次做冒烟，打印 PID

debug 包走另一条固定更新文件夹：

```cmd
rust\打包-debug.bat       :: 或直接运行 rust\build-debug.bat
```

产物：

- `dist\FileToolbox-Rust-debug\FileToolbox-Rust.exe`
- `dist\FileToolbox-Rust-debug\bin\mozjpeg\`、`bin\ffmpeg\`（存在则一并更新）

约定：release 包只更新 `dist\FileToolbox-Rust`，debug 包只更新 `dist\FileToolbox-Rust-debug`；两个目录不要互相覆盖。

## 无界面 CLI（差分测试用）

```cmd
ft-app.exe --cli 17 --src D:\样本 --text .txt
ft-app.exe --cli 7  --src D:\样本 --select 0 --text 2 --number 2
```

- `--cli` 的页码是 **1 起**（与文档编号一致），内部工具表是 0 起。
- 输出 `LOG<TAB><级别><TAB><消息>` 与 `RESULT<TAB><OK|ERR><TAB><汇总>`，退出码 0 / 1 / 2。
- 参数：`--src --out --text --text2 --number --select --check1..--check4`。

## 测试

```powershell
cargo test --release -p ft-app          # 120 项单测
python rust\tests\diff\run_diff.py      # 29 项 Python ↔ Rust 差分
```

差分脚本对同一份样本跑两遍（Python 真实函数 vs Rust CLI），比对整棵目录树
（相对路径 + 内容哈希 + 空目录），覆盖 ①②③④⑤⑥⑦⑩⑪⑫⑬⑭⑮⑯⑰⑱⑲㉒，以及 ⑳ 双向备份恢复、㉑ 哈希库互操作。
⑧ 压制、⑨ 合并目前只有手工冒烟——它们依赖真实转码与分组勾选，见 `docs/parity.md`。

## 结构

| 模块 | 对应页面 |
| --- | --- |
| `grouping.rs` / `flatten.rs` / `empty_dirs.rs` / `rename.rs` | ①②③④ |
| `tools.rs`（`page_live`） | ⑤ |
| `fsops.rs` + `rename_tools.rs` | ⑥⑦（两阶段改名） |
| `encode.rs` / `video_merge.rs` | ⑧⑨ |
| `orientation.rs` / `audio_extract.rs` / `ffmpeg.rs` | ⑩⑪（含 ffmpeg 定位） |
| `tools.rs`（`page_webp`） | ⑫ |
| `image_compress.rs` | ⑬（mozjpeg） |
| `subtitle_clean.rs` | ⑭ |
| `docs.rs` | ⑮⑯ |
| `tools.rs`（`page_txt_merge` / `page_txt_rename`） | ⑰⑱ |
| `archives.rs` | ⑲ |
| `rsbackup.rs` | ⑳（与 Go/Python 逐字节兼容） |
| `hashscan.rs` | ㉑（SQLite，同库结构） |
| `robocopy.rs` | ㉒ |

## 已知限制

1. ⑥⑦ 支持「添加文件 / 添加文件夹」和拖入列表；与 Python 的差别仅在列表项管理细节。
2. ⑧ 已支持硬烧字幕（内嵌文字轨 / 同名外挂）与杜比视界元数据写回；只做 HDR10 之外的普通色彩，不做逐帧 HDR 元数据转换。
3. ⑨ 已补逐组 / 逐片段勾选表（扫描分组 → 点「选」列 → 开始合并）；「跳过 5 分钟以上视频」（默认开）与「单文件组也单独输出」（默认关）按 Python 行为联动。仍缺：章节书签、移动目标自定义目录、失败后重整重试、成品时长与磁盘空间预检。
4. ⑳ 只有备份/恢复（与 Python 一致）；㉑ 支持合并库（向上/子目录）与 CSV 导出。
5. ⑪ 的 ffmpeg 按「程序目录 → bin\ffmpeg → PATH」查找，没有手动指定入口。
