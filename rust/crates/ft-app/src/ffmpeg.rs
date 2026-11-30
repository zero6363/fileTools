//! FFmpeg / ffprobe 的定位与调用（⑧⑨⑪ 共用）。
//!
//! 定位顺序与 Python 版一致：程序目录 → bin\ffmpeg → 程序目录\ffmpeg → PATH。
//! 所有子进程都带 CREATE_NO_WINDOW，避免弹出黑色控制台。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 程序可能存放 ffmpeg 的根目录。
pub fn app_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    roots
}

fn pair_in(dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    for name in ["ffmpeg.exe", "ffmpeg"] {
        let ffmpeg = dir.join(name);
        if ffmpeg.is_file() {
            let probe_name = if name.ends_with(".exe") {
                "ffprobe.exe"
            } else {
                "ffprobe"
            };
            let probe = dir.join(probe_name);
            return Some((ffmpeg, probe.is_file().then_some(probe)));
        }
    }
    None
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 返回 (ffmpeg, ffprobe)；ffprobe 可能为空路径。
pub fn locate() -> Option<(PathBuf, Option<PathBuf>)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for root in app_roots() {
        dirs.push(root.clone());
        dirs.push(root.join("bin").join("ffmpeg"));
        dirs.push(root.join("ffmpeg"));
    }
    for dir in dirs {
        if let Some((ffmpeg, probe)) = pair_in(&dir) {
            let probe = probe.or_else(|| which("ffprobe.exe")).or_else(|| which("ffprobe"));
            return Some((ffmpeg, probe));
        }
    }
    for name in ["ffmpeg.exe", "ffmpeg"] {
        if let Some(ffmpeg) = which(name) {
            let probe = ffmpeg
                .parent()
                .and_then(|dir| {
                    let name = if name.ends_with(".exe") {
                        "ffprobe.exe"
                    } else {
                        "ffprobe"
                    };
                    let candidate = dir.join(name);
                    candidate.is_file().then_some(candidate)
                })
                .or_else(|| which("ffprobe.exe"))
                .or_else(|| which("ffprobe"));
            return Some((ffmpeg, probe));
        }
    }
    None
}

/// 运行子进程并收集合并后的输出（stdout + stderr）。返回 (返回码, 文本)。
pub fn run(exe: &Path, args: &[String]) -> Result<(i32, String), String> {
    run_in(exe, args, None)
}

/// 同 `run`，可指定工作目录（字幕滤镜用相对文件名，避免 Windows 盘符转义）。
pub fn run_in(exe: &Path, args: &[String], cwd: Option<&Path>) -> Result<(i32, String), String> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|error| format!("无法启动 {}：{error}", exe.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    Ok((output.status.code().unwrap_or(-1), text.trim().to_string()))
}

/// ffprobe 的 `csv=p=0` 输出行（用于音轨探测）。
pub fn probe_audio_tracks(probe: &Path, path: &Path) -> Option<Vec<(String, String)>> {
    let args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "stream=codec_name,channels",
        "-of",
        "csv=p=0",
    ]
    .iter()
    .map(|item| item.to_string())
    .chain([path.to_string_lossy().to_string()])
    .collect();
    let (code, text) = run(probe, &args).ok()?;
    if code != 0 {
        return None;
    }
    let mut tracks = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let codec = parts.next().unwrap_or("").trim().to_lowercase();
        let channels = parts.next().unwrap_or("").trim().to_string();
        tracks.push((codec, channels));
    }
    Some(tracks)
}

/// 读取 `key=value` 形式的流信息（`-of default=noprint_wrappers=1`）。
pub fn probe_fields(probe: &Path, path: &Path, entries: &str, stream: Option<&str>) -> Option<String> {
    let mut args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
    ];
    if let Some(stream) = stream {
        args.push("-select_streams".into());
        args.push(stream.into());
    }
    args.push("-show_entries".into());
    args.push(entries.into());
    args.push("-of".into());
    args.push("default=noprint_wrappers=1".into());
    args.push(path.to_string_lossy().to_string());
    let (code, text) = run(probe, &args).ok()?;
    if code != 0 {
        return None;
    }
    Some(text)
}

/// 从 `key=value` 文本里取第一个匹配的键。
pub fn field_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_key_value_lines() {
        let text = "codec_name=h264\nwidth=1920\nheight=1080\n";
        assert_eq!(field_value(text, "codec_name").as_deref(), Some("h264"));
        assert_eq!(field_value(text, "width").as_deref(), Some("1920"));
        assert_eq!(field_value(text, "missing"), None);
    }
}
