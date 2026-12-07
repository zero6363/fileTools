//! FFmpeg / ffprobe 的定位与调用（⑧⑨⑪ 共用）。
//!
//! 定位顺序与 Python 版一致：程序目录 → bin\ffmpeg → 程序目录\ffmpeg → PATH。
//! 所有子进程都带 CREATE_NO_WINDOW，避免弹出黑色控制台。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::io::{BufReader, Read, Write};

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

/// 同 `run`，但 stdout 按二进制返回（cjpeg/jpegtran 直接输出 JPEG 到 stdout）。
/// stderr 单独作为文本返回，便于失败时读错误；成功时 stdout 不经过 UTF-8 转换。
pub fn run_bytes(exe: &Path, args: &[String]) -> Result<(i32, Vec<u8>, String), String> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|error| format!("无法启动 {}：{error}", exe.display()))?;
    let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Ok((
        output.status.code().unwrap_or(-1),
        output.stdout,
        text,
    ))
}

/// 同 `run_bytes`，但把 `input` 从 stdin 送给子进程；stdout 仍按二进制返回。
/// cjpeg 不指定输入文件时就从 stdin 读 PPM，这样 PNG 转 JPG 不需要把 PPM 落到磁盘。
pub fn run_bytes_with_input(
    exe: &Path,
    args: &[String],
    input: Vec<u8>,
) -> Result<(i32, Vec<u8>, String), String> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 {}：{error}", exe.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("无法写入 {} 的标准输入", exe.display()))?;
    // 必须和 wait_with_output 并发写：否则 cjpeg 的输出缓冲区填满后会互相等待。
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 {} 失败：{error}", exe.display()))?;
    let _ = writer.join();
    let text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Ok((
        output.status.code().unwrap_or(-1),
        output.stdout,
        text,
    ))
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

/// 同 `run`，但可被停止信号打断：收到停止后杀掉子进程并返回 (-2, "已停止")。
pub fn run_with_stop(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(i32, String), String> {
    use std::sync::atomic::Ordering;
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
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 {}：{error}", exe.display()))?;
    let mut killed = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            killed = true;
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(120)),
            Err(_) => break,
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("等待 {} 退出失败：{error}", exe.display()))?;
    if killed {
        return Ok((-2, "已停止".into()));
    }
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

/// 运行 ffmpeg 并解析 `-progress <临时文件>`，回调 (百分比, 倍率)。
/// 不用 `pipe:1`：ffmpeg 的管道是块缓冲，长任务要等缓冲区满才吐进度。
pub fn run_with_progress(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    run_with_progress_impl(exe, args, cwd, duration, None, on_progress)
}

/// 同 `run_with_progress`，并支持停止信号；被停止时返回 (-2, "已停止")。
pub fn run_with_progress_stop(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    stop: &std::sync::atomic::AtomicBool,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    run_with_progress_impl(exe, args, cwd, duration, Some(stop), on_progress)
}

fn run_with_progress_impl(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    stop: Option<&std::sync::atomic::AtomicBool>,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    let progress = std::env::temp_dir().join(format!(
        "ftfp_{}_{}.txt",
        std::process::id(),
        stamp
    ));
    let _ = std::fs::remove_file(&progress);
    let mut full_args: Vec<String> = vec![
        "-progress".into(),
        progress.to_string_lossy().to_string(),
        "-nostats".into(),
    ];
    full_args.extend(args.iter().cloned());
    let mut command = Command::new(exe);
    command
        .args(&full_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 {}：{error}", exe.display()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "无法读取 ffmpeg 错误输出".to_string())?;
    let stderr_handle = std::thread::spawn(move || {
        let mut text = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut text);
        text
    });
    let mut last_percent: Option<u8> = None;
    let mut last_speed = String::new();
    let mut killed = false;
    loop {
        if stop
            .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
        {
            let _ = child.kill();
            killed = true;
            break;
        }
        if let Ok(text) = std::fs::read_to_string(&progress) {
            let percent = progress_percent(&text, duration);
            let speed = progress_speed(&text);
            if percent != last_percent || speed != last_speed {
                last_percent = percent;
                last_speed = speed.clone();
                on_progress(percent, speed);
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(150)),
            Err(_) => break,
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("等待 ffmpeg 退出失败：{error}"))?;
    let text = stderr_handle.join().unwrap_or_default();
    let _ = std::fs::remove_file(&progress);
    if killed {
        return Ok((-2, "已停止".into()));
    }
    if status.success() {
        on_progress(Some(100), last_speed);
    }
    Ok((status.code().unwrap_or(-1), text.trim().to_string()))
}

/// 在独立控制台窗口里运行 ffmpeg（用户勾选「显示 ffmpeg 窗口」时）。
/// 窗口关闭前会 pause，失败时保留现场；错误文本仍通过 FFREPORT 带回界面。
pub fn run_console(exe: &Path, args: &[String], cwd: Option<&Path>) -> Result<(i32, String), String> {
    run_console_with_progress(exe, args, cwd, 0.0, &mut |_, _| {})
}

/// 控制台模式的 FFREPORT 文件名：只保留文件名，不能带盘符或目录。
/// FFREPORT 的选项用冒号分隔，绝对路径里的 `C:` 会被截成 `file=C`。
fn console_report_name(stamp: u64) -> String {
    format!("ftff_{}_{}.log", std::process::id(), stamp)
}

/// 控制台窗口模式：用 `-progress <临时文件>` 轮询进度，窗口里仍显示 ffmpeg 统计。
pub fn run_console_with_progress(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    run_console_with_progress_impl(exe, args, cwd, duration, None, on_progress)
}

/// 同 `run_console_with_progress`，并支持停止信号：停止时连同控制台子进程树一起结束。
pub fn run_console_with_progress_stop(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    stop: &std::sync::atomic::AtomicBool,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    run_console_with_progress_impl(exe, args, cwd, duration, Some(stop), on_progress)
}

#[cfg(windows)]
fn run_console_with_progress_impl(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    stop: Option<&std::sync::atomic::AtomicBool>,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos() as u64)
        .unwrap_or(0);
    // 和 Python 版一致：FFREPORT 只写相对文件名，并把它落在本次任务的工作目录里。
    // 绝对路径里的 `C:` 会被 FFmpeg 的 FFREPORT 选项解析成 `file=C`，在应用目录
    // 留下一个名为 `C` 的报告文件；相对文件名从根上避开盘符冒号。
    let working_dir = cwd
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let report_name = console_report_name(stamp);
    let report = working_dir.join(&report_name);
    let progress = std::env::temp_dir().join(format!(
        "ftfp_{}_{}.txt",
        std::process::id(),
        stamp
    ));
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&progress);
    let mut full_args: Vec<String> = vec![
        "-progress".into(),
        progress.to_string_lossy().to_string(),
    ];
    full_args.extend(args.iter().cloned());
    let mut line = quote_arg(&exe.to_string_lossy());
    for arg in &full_args {
        line.push(' ');
        line.push_str(&quote_arg(arg));
    }
    // 失败时 pause 让用户看清报错，并把失败码传回。
    let command_line = format!("{line} || (pause & exit /b 1)");
    let mut command = Command::new("cmd.exe");
    command
        .arg("/C")
        .arg(command_line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("FFREPORT", format!("file={report_name}:level=32"))
        .creation_flags(CREATE_NEW_CONSOLE);
    // 即使调用方没指定工作目录，也要让相对报告名落在临时目录，不能落在应用目录。
    command.current_dir(&working_dir);
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 ffmpeg 窗口：{error}"))?;
    let mut last_percent: Option<u8> = None;
    let mut last_speed = String::new();
    let mut killed = false;
    loop {
        if stop
            .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
        {
            kill_tree(&mut child);
            killed = true;
            break;
        }
        if let Ok(text) = std::fs::read_to_string(&progress) {
            let percent = progress_percent(&text, duration);
            let speed = progress_speed(&text);
            if percent != last_percent || speed != last_speed {
                last_percent = percent;
                last_speed = speed.clone();
                on_progress(percent, speed);
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
            Err(_) => break,
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("等待 ffmpeg 窗口退出失败：{error}"))?;
    if killed {
        let _ = std::fs::remove_file(&report);
        let _ = std::fs::remove_file(&progress);
        return Ok((-2, "已停止".into()));
    }
    if status.success() {
        on_progress(Some(100), last_speed);
    }
    let text = std::fs::read(&report)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&progress);
    let text = if text.is_empty() {
        "ffmpeg 窗口已结束，未留下错误文本".to_string()
    } else {
        text
    };
    Ok((status.code().unwrap_or(-1), text))
}

#[cfg(not(windows))]
fn run_console_with_progress_impl(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    duration: f64,
    stop: Option<&std::sync::atomic::AtomicBool>,
    on_progress: &mut dyn FnMut(Option<u8>, String),
) -> Result<(i32, String), String> {
    run_with_progress_impl(exe, args, cwd, duration, stop, on_progress)
}

/// 结束 cmd.exe 及其拉起的 ffmpeg。直接 kill cmd 会把 ffmpeg 留在后台继续写文件，
/// 所以 Windows 上用 taskkill /T 连子进程一起结束。
#[cfg(windows)]
fn kill_tree(child: &mut std::process::Child) {
    use std::os::windows::process::CommandExt;
    let pid = child.id().to_string();
    let killed = Command::new("taskkill")
        .args(["/PID", pid.as_str(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !killed {
        let _ = child.kill();
    }
}

fn progress_percent(text: &str, duration: f64) -> Option<u8> {
    if duration <= 0.0 {
        return None;
    }
    for line in text.lines().rev() {
        if let Some(value) = line.strip_prefix("out_time_us=") {
            if let Ok(us) = value.trim().parse::<f64>() {
                return Some(((us / 1_000_000.0 / duration) * 100.0).clamp(0.0, 99.0) as u8);
            }
        }
    }
    None
}

fn progress_speed(text: &str) -> String {
    for line in text.lines().rev() {
        if let Some(value) = line.strip_prefix("speed=") {
            let value = value.trim();
            if value != "N/A" && !value.is_empty() {
                return value.to_string();
            }
        }
    }
    String::new()
}

fn quote_arg(value: &str) -> String {
    if value.contains(' ') || value.contains('\t') {
        format!("\"{value}\"")
    } else {
        value.to_string()
    }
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

/// 一次 ffprobe 全量 JSON（streams + format）。
///
/// 视频信息（宽高、旋转、时长、pix_fmt、色彩、DOVI、音轨、字幕）全在这一个结果里。
/// 单次调用约 80–110ms，几乎全是进程启动成本；按字段拆成多次调用会成倍变慢。
pub fn probe_json(probe: &Path, path: &Path) -> Option<serde_json::Value> {
    let args: Vec<String> = [
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_streams",
        "-show_format",
    ]
    .iter()
    .map(|item| item.to_string())
    .chain([path.to_string_lossy().to_string()])
    .collect();
    let (code, text) = run(probe, &args).ok()?;
    if code != 0 {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// 流旋转角：优先 side_data（新 ffprobe），退回 tags.rotate；归一到 (-180, 180]。
pub fn stream_rotation(stream: &serde_json::Value) -> i64 {
    let raw = stream
        .get("side_data_list")
        .and_then(|item| item.as_array())
        .and_then(|list| {
            list.iter()
                .find_map(|side| side.get("rotation").and_then(|value| value.as_f64()))
        })
        .or_else(|| {
            stream
                .get("tags")
                .and_then(|tags| tags.get("rotate"))
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<f64>().ok())
        });
    let Some(value) = raw else { return 0 };
    let mut angle = value.round() as i64 % 360;
    if angle > 180 {
        angle -= 360;
    } else if angle < -180 {
        angle += 360;
    }
    angle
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

    #[test]
    fn parses_ffmpeg_progress_file() {
        let text = "frame=100\nout_time_us=5000000\nspeed=2.5x\nprogress=continue\n";
        assert_eq!(progress_percent(text, 10.0), Some(50));
        assert_eq!(progress_speed(text), "2.5x");
        assert_eq!(progress_percent(text, 0.0), None);
    }

    #[test]
    fn ffreport_name_is_relative_and_has_no_drive_colon() {
        let name = console_report_name(123);
        assert!(Path::new(&name).is_relative());
        assert!(!name.contains(':'));
        assert!(!name.contains('\\'));
        assert!(!name.contains('/'));
    }

    #[test]
    fn stop_signal_kills_running_ffmpeg() {
        let Some((ffmpeg, _)) = locate() else { return; };
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let flag = &stop;
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let args: Vec<String> = [
                "-hide_banner",
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1080:rate=30:duration=30",
                "-c:v",
                "libx265",
                "-preset",
                "medium",
                "-f",
                "null",
                "-",
            ]
            .iter()
            .map(|item| item.to_string())
            .collect();
            let (code, text) =
                run_with_progress_stop(&ffmpeg, &args, None, 30.0, &stop, &mut |_, _| {}).unwrap();
            assert_eq!(code, -2, "ffmpeg should be stopped, got {code}: {text}");
        });
    }
}
