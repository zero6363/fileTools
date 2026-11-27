# ft-app（Rust / Slint 骨架）

按 `docs/ui-spec.md` 的 v1.2 蓝紫规范搭建，当前完成主窗口、22 项导航、① 文件分组页和其余 21 页占位。

## 运行

```powershell
cargo run --manifest-path rust/Cargo.toml
```

首次构建会拉取 Slint 1.19 依赖。Windows 需要 MSVC 工具链与 VS 2022 Build Tools 的 `link.exe`。

如果项目盘空间紧张，可把构建目录放到系统盘：

```powershell
$env:CARGO_TARGET_DIR = "$env:USERPROFILE\.cargo\targets\filetools"
cargo run --manifest-path rust/Cargo.toml
```

## 当前范围

- `rust/ui/theme.slint`：颜色、字号、尺寸令牌，唯一视觉来源。
- `rust/ui/components/`：按钮、输入、下拉、分段、步进、路径行、拖放区、日志、页脚、预览表。
- `rust/ui/pages/grouping.slint`：① 文件分组的完整静态页，按钮尚未接任务引擎。
- `rust/ui/pages/placeholder.slint`：其余 21 页的占位模板。

## 尚未接入

- 页面与 Rust 的模型/回调：目前只有导航切换。
- `rfd` 文件选择、剪贴板粘贴、Win32 外部拖放。
- 配置读写、任务引擎、表格分页、确认弹窗。
- 22 页的 B/C/D 类模板与实际工具逻辑。

## FFmpeg 状态

侧栏底部按当前页显示：

- ⑧ 视频常用压制、⑨ 视频合并、⑪ 音轨提取：检测到 `ffmpeg.exe` + `ffprobe.exe` 时显示“FFmpeg 就绪”，否则显示橙点“需要 FFmpeg”。
- 其余页面：灰点“本页无需 FFmpeg”。
- 查找位置为 exe 同目录、`bin\ffmpeg\`、`PATH`。

⑩ 视频横竖屏识别只读容器头，⑭ 视频字幕清理只做文件移动，均不依赖 FFmpeg。

## 便携包

```powershell
cargo build --release
```

把 `target\release\ft-app.exe` 改名为 `文件工具箱.exe`，与 `VCRUNTIME140.dll`、`使用说明.txt`、`bin\ffmpeg\` 一起放入 `output\文件工具箱_便携版\`，再压缩为 `output\文件工具箱_便携版.zip`。发布包不包含 FFmpeg；需要视频功能的用户自行把 `ffmpeg.exe`、`ffprobe.exe` 放入程序目录或 `bin\ffmpeg\`。

后续每接一页，先在 `docs/parity.md` 登记，再补 `pages/*.slint` 与 Rust 侧模型。
