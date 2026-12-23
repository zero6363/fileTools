use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};
use ab_glyph::{Font, ScaleFont};

use crate::archives;
use crate::fsops;
use crate::rename_tools::{self, SeqMode, TrimMode, TrimOptions};
use crate::audio_extract;
use crate::docs;
use crate::encode;
use crate::ffmpeg;
use crate::hashscan;
use crate::image_compress;
use crate::orientation;
use crate::robocopy;
use crate::rsbackup;
use crate::subtitle_clean;
use crate::video_merge;

pub struct Params<'a> {
    pub page: usize,
    pub source: &'a Path,
    pub output: Option<&'a Path>,
    pub text: &'a str,
    pub number: i64,
    pub check1: bool,
    pub check2: bool,
    pub check3: bool,
    /// 第四个复选框（⑨ 的「跳过 5 分钟以上视频」）
    pub check4: bool,
    /// 第五个复选框（⑨ 的「单文件组也单独输出」）
    pub check5: bool,
    /// 下拉框当前项（⑦ 的处理方式、⑧ 的模式等）
    pub select: i64,
    /// 第二个文本参数（⑦ 的「替换为」、⑰ 的输出后缀）
    pub text2: &'a str,
    /// ⑧ 界面待处理列表显式给出的视频文件（空 = 按 source 扫描）
    pub files: &'a [PathBuf],
}

pub type Logger<'a> = &'a (dyn Fn(String, i32) + Sync);

pub type ProgressHook = Box<dyn Fn(usize, usize) + Send + Sync + 'static>;
static PROGRESS_HOOK: OnceLock<Mutex<Option<ProgressHook>>> = OnceLock::new();

fn progress_hook() -> &'static Mutex<Option<ProgressHook>> {
    PROGRESS_HOOK.get_or_init(|| Mutex::new(None))
}

pub fn set_progress_hook(hook: Option<ProgressHook>) {
    *progress_hook().lock().unwrap() = hook;
}

pub fn report_progress(done: usize, total: usize) {
    if let Some(hook) = progress_hook().lock().unwrap().as_ref() {
        hook(done, total);
    }
}

const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "avi", "flv", "wmv", "m4v", "ts", "webm"];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff"];

fn info(log: Logger, message: impl Into<String>) {
    log(message.into(), 0);
}

fn warn(log: Logger, message: impl Into<String>) {
    log(message.into(), 2);
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("无法创建目录 {}：{e}", path.display()))
}

fn walk_files(root: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| format!("无法读取目录 {}：{e}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                if recursive {
                    stack.push(path);
                }
            } else if meta.is_file() {
                result.push(path);
            }
        }
    }
    result.sort_by(|a, b| a.to_string_lossy().to_lowercase().cmp(&b.to_string_lossy().to_lowercase()));
    Ok(result)
}

fn unique_path(path: &Path) -> PathBuf {
    if !fsops::path_exists(&path) {
        return path.to_path_buf();
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 1..10_000 {
        let name = if ext.is_empty() {
            format!("{stem}_{i}")
        } else {
            format!("{stem}_{i}.{ext}")
        };
        let candidate = path.with_file_name(name);
        if !fsops::path_exists(&candidate) {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn copy_one(src: &Path, dest: &Path, overwrite: bool) -> Result<u64, String> {
    if fsops::path_exists(&dest) && !overwrite {
        return Ok(0);
    }
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    fs::copy(src, dest).map_err(|e| format!("复制失败 {}：{e}", src.display()))
}

fn move_one(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    if fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    fs::copy(src, dest).map_err(|e| format!("复制失败 {}：{e}", src.display()))?;
    fs::remove_file(src).map_err(|e| format!("删除源文件失败 {}：{e}", src.display()))
}

fn ffmpeg_exe() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    for p in [
        exe_dir.join("ffmpeg.exe"),
        exe_dir.join("bin").join("ffmpeg").join("ffmpeg.exe"),
        exe_dir.join("ffmpeg"),
        exe_dir.join("bin").join("ffmpeg").join("ffmpeg"),
    ] {
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("ffmpeg")
}

fn ffprobe_exe() -> PathBuf {
    let mut p = ffmpeg_exe();
    if p.file_name().and_then(|s| s.to_str()) == Some("ffmpeg.exe") {
        p.set_file_name("ffprobe.exe");
    } else if p.file_name().and_then(|s| s.to_str()) == Some("ffmpeg") {
        p.set_file_name("ffprobe");
    }
    p
}

fn command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn run_ffmpeg(args: &[String], log: Logger) -> Result<(), String> {
    info(log, format!("FFmpeg：{}", args.join(" ")));
    let output = command(&ffmpeg_exe())
        .args(args)
        .output()
        .map_err(|e| format!("无法启动 FFmpeg：{e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: String = stderr.chars().rev().take(400).collect::<String>().chars().rev().collect();
    Err(format!("FFmpeg 失败（{}）：{}", output.status, tail.trim()))
}

fn probe_size(path: &Path) -> Result<(u32, u32), String> {
    let output = command(&ffprobe_exe())
        .args([
            "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
            "-of", "csv=p=0", &path.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("无法启动 ffprobe：{e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.trim().split(',');
    let w = parts.next().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
    let h = parts.next().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
    if w == 0 || h == 0 {
        return Err("无法读取分辨率".into());
    }
    Ok((w, h))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("读取失败 {}：{e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    use std::io::Read;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn parse_i64(text: &str, default: i64) -> i64 {
    text.trim().parse::<i64>().unwrap_or(default)
}

fn clean_name(text: &str) -> String {
    let mut name: String = text
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\r' | '\n' | '\t' => '_',
            _ => c,
        })
        .collect();
    name = name.trim().trim_matches('.').to_string();
    if name.is_empty() { "untitled".into() } else { name.chars().take(80).collect() }
}

fn page_live(p: &Params, log: Logger) -> Result<String, String> {
    let live = p.source.join("LivePhotos");
    let videos = live.join("videos");
    let statics = p.source.join("StaticPhotos");
    if p.check1 { ensure_dir(&statics)?; }
    if p.check2 { ensure_dir(&live)?; }
    // 提取视频与移动实况图是两个独立开关：只勾提取时也要能把 mp4 写进 videos。
    if p.check3 { ensure_dir(&videos)?; }

    let markers: &[&[u8]] = &[b"ftypmp41", b"ftypmp42", b"ftypqt  ", b"ftypisom", b"ftypavc1", b"ftyphevc", b"ftyphevx", b"ftypiso2", b"moov"];
    let mut total = 0usize;
    let mut live_count = 0usize;
    let mut static_count = 0usize;
    let mut errors = 0usize;

    for file in walk_files(p.source, false)? {
        if !matches!(ext_lower(&file).as_str(), "jpg" | "jpeg" | "heic" | "heif" | "png") {
            continue;
        }
        total += 1;
        let mut video_data: Option<Vec<u8>> = None;
        if matches!(ext_lower(&file).as_str(), "jpg" | "jpeg") {
            match fs::read(&file) {
                Ok(data) => {
                    let mut earliest: Option<usize> = None;
                    for marker in markers {
                        if let Some(idx) = data.windows(marker.len()).position(|w| w == *marker) {
                            let start = idx.saturating_sub(4);
                            earliest = Some(earliest.map_or(start, |old| old.min(start)));
                        }
                    }
                    if let Some(start) = earliest {
                        let data = data[start..].to_vec();
                        if data.len() > 10_240 {
                            video_data = Some(data);
                        }
                    }
                }
                Err(e) => {
                    warn(log, format!("读取失败 {}：{e}", file.display()));
                    errors += 1;
                }
            }
        }
        if video_data.is_some() {
            live_count += 1;
            info(log, format!("[实况] {}", file.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()));
            if p.check2 {
                let dest = unique_path(&live.join(file.file_name().unwrap_or_default()));
                if let Err(e) = move_one(&file, &dest) {
                    warn(log, format!("移动图片失败：{e}"));
                    errors += 1;
                }
            }
            if p.check3 {
                if let Some(data) = video_data {
                    let name = format!("{}.mp4", file.file_stem().and_then(|s| s.to_str()).unwrap_or("video"));
                    let dest = unique_path(&videos.join(name));
                    match fs::write(&dest, data) {
                        Ok(_) => info(log, format!("  -> 视频已提取：{}", dest.display())),
                        Err(e) => { warn(log, format!("  -> 提取视频失败：{e}")); errors += 1; }
                    }
                }
            }
        } else {
            static_count += 1;
            info(log, format!("[静态] {}", file.file_name().map(|s| s.to_string_lossy()).unwrap_or_default()));
            if p.check1 {
                let dest = unique_path(&statics.join(file.file_name().unwrap_or_default()));
                if let Err(e) = move_one(&file, &dest) {
                    warn(log, format!("移动图片失败：{e}"));
                    errors += 1;
                }
            }
        }
    }
    if total == 0 { return Err("未找到支持的图片文件。".into()); }
    Ok(format!("完成：{total} 张，实况 {live_count}，静态 {static_count}，错误 {errors}"))
}

fn page_seq(p: &Params, log: Logger) -> Result<String, String> {
    let mode = if p.check1 { SeqMode::Prefix } else { SeqMode::All };
    let width = if p.number <= 0 { 3 } else { p.number.clamp(1, 10) as usize };
    let start = parse_i64(p.text, 1);
    let plan = rename_tools::plan_seq(p.source, p.check3, p.check2, mode, width, start)?;
    info(
        log,
        format!(
            "共 {} 个待重命名项（{}，补零宽度 {}，起始 {}）...",
            plan.changes.len(),
            if p.check2 { "仅文件夹" } else if p.check3 { "递归文件" } else { "当前层文件" },
            width,
            start.max(1)
        ),
    );
    if plan.changes.is_empty() {
        for (path, reason) in &plan.skipped {
            info(log, format!("跳过：{}（{}）", path.display(), reason));
        }
        return Ok("没有需要重命名的项。".into());
    }
    let result = fsops::apply_two_phase(&plan.changes, &mut |message| info(log, message));
    for (path, reason) in &plan.skipped {
        info(log, format!("跳过：{}（{}）", path.display(), reason));
    }
    Ok(format!(
        "完成：重命名 {} 个，失败 {} 个，跳过 {} 个",
        result.success,
        result.failed,
        result.skipped + plan.skipped.len()
    ))
}

fn page_trim(p: &Params, log: Logger) -> Result<String, String> {
    let mode = match p.select {
        1 => TrimMode::Add,
        2 => TrimMode::Replace,
        _ => TrimMode::Delete,
    };
    let options = TrimOptions {
        start: parse_i64(p.text, 1),
        count: p.number.max(0) as usize,
        from_end: p.check1,
        include_ext: p.check2,
        add_at_end: p.check1,
        text: p.text.to_string(),
        replacement: p.text2.to_string(),
    };
    let plan = rename_tools::plan_trim(p.source, false, p.check3, mode, &options)?;
    let mode_name = match mode {
        TrimMode::Delete => "删除字符",
        TrimMode::Add => "添加文字",
        TrimMode::Replace => "替换文字",
    };
    info(
        log,
        format!(
            "处理方式：{}，待处理 {} 个，跳过 {} 个",
            mode_name,
            plan.changes.len(),
            plan.skipped.len()
        ),
    );
    if plan.changes.is_empty() {
        for (path, reason) in &plan.skipped {
            info(log, format!("跳过：{}（{}）", path.display(), reason));
        }
        return Ok("没有需要改名的文件。".into());
    }
    let result = fsops::apply_two_phase(&plan.changes, &mut |message| info(log, message));
    Ok(format!(
        "完成：改名 {} 个，失败 {} 个，跳过 {} 个",
        result.success,
        result.failed,
        result.skipped + plan.skipped.len()
    ))
}

fn strip_subtitle(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut depth_angle = 0usize;
        let mut depth_brace = 0usize;
        let mut cleaned = String::new();
        for ch in line.chars() {
            match ch {
                '<' => depth_angle += 1,
                '>' => depth_angle = depth_angle.saturating_sub(1),
                '{' => depth_brace += 1,
                '}' => depth_brace = depth_brace.saturating_sub(1),
                _ if depth_angle == 0 && depth_brace == 0 => cleaned.push(ch),
                _ => {}
            }
        }
        let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            if !out.ends_with("\n\n") { out.push('\n'); }
        } else {
            out.push_str(cleaned.trim());
            out.push('\n');
        }
    }
    out.trim().to_string() + "\n"
}

fn page_subtitle_clean(p: &Params, log: Logger) -> Result<String, String> {
    let options = subtitle_clean::Options {
        video_exts: p.text.to_string(),
        sub_exts: p.text2.to_string(),
        recursive: p.check2,
        lang_suffix: p.check4,
        reverse: p.check1,
        preview: p.check3,
    };
    let mut emit = |message: String| info(log, message);
    let summary = subtitle_clean::run(p.source, &options, &mut emit)?;
    Ok(format!(
        "完成：视频 {} 个，字幕 {} 个；移动字幕 {} 个，移动视频 {} 个",
        summary.videos, summary.subtitles, summary.moved_subs, summary.moved_videos
    ))
}

fn webp_to_gif(source: &Path, dest: &Path) -> Result<(), String> {
    let (ffmpeg_path, _) = ffmpeg::locate().ok_or_else(|| {
        "动图 WebP 需要 ffmpeg 转 GIF；请把 ffmpeg.exe 放进程序目录（或 bin\\ffmpeg 子目录）。"
            .to_string()
    })?;
    let status = Command::new(ffmpeg_path)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(source)
        .arg("-loop")
        .arg("0")
        .arg(dest)
        .status()
        .map_err(|error| format!("无法启动 ffmpeg：{error}"))?;
    if status.success() && fsops::path_exists(dest) {
        Ok(())
    } else {
        Err(format!("ffmpeg 返回失败：{}", status.code().unwrap_or(-1)))
    }
}

fn page_webp(p: &Params, log: Logger) -> Result<String, String> {
    // 输出目录留空 = 输出到图片所在目录。
    let out = p.output.filter(|path| !path.as_os_str().is_empty()).unwrap_or(p.source);
    ensure_dir(out)?;
    let quality = if p.number <= 0 { 100 } else { p.number.clamp(1, 100) as u8 };
    let files = fsops::list_files(p.source, false)?;
    let mut done = 0usize;
    let mut gifs = 0usize;
    let mut skipped = 0usize;
    let mut errors = 0usize;
    let mut deleted = 0usize;
    for file in files {
        if ext_lower(&file) != "webp" {
            continue;
        }
        let Some(name) = file.file_name().map(|value| value.to_string_lossy().to_string()) else {
            continue;
        };
        let animated = image_compress::is_animated(&file);
        let dest = fsops::unique_path(
            &out.join(&name)
                .with_extension(if animated { "gif" } else { "jpg" }),
        );
        if animated {
            match webp_to_gif(&file, &dest) {
                Ok(()) => {
                    done += 1;
                    gifs += 1;
                    info(log, format!("动图转 GIF：{}", dest.display()));
                    if p.check1 && dest != file {
                        match fs::remove_file(&file) {
                            Ok(()) => deleted += 1,
                            Err(error) => {
                                warn(log, format!("删除原文件失败 {}：{error}", file.display()))
                            }
                        }
                    }
                }
                Err(error) => {
                    errors += 1;
                    warn(log, format!("{}：{error}", file.display()));
                }
            }
            continue;
        }
        match image::open(&file) {
            Ok(img) => {
                let rgb = img.to_rgb8();
                let mut writer = match fs::File::create(&dest) {
                    Ok(file) => file,
                    Err(error) => {
                        errors += 1;
                        warn(log, format!("{}：{error}", dest.display()));
                        continue;
                    }
                };
                use image::codecs::jpeg::JpegEncoder;
                let encoder = JpegEncoder::new_with_quality(&mut writer, quality);
                match rgb.write_with_encoder(encoder) {
                    Ok(()) => {
                        done += 1;
                        info(log, format!("完成：{}", dest.display()));
                        if p.check1 && dest != file {
                            match fs::remove_file(&file) {
                                Ok(()) => deleted += 1,
                                Err(error) => warn(log, format!("删除原文件失败 {}：{error}", file.display())),
                            }
                        }
                    }
                    Err(error) => {
                        errors += 1;
                        warn(log, format!("{}：{error}", dest.display()));
                    }
                }
            }
            Err(error) => {
                if fsops::path_exists(&file) {
                    errors += 1;
                    warn(log, format!("{}：{error}", file.display()));
                } else {
                    skipped += 1;
                }
            }
        }
    }
    Ok(format!(
        "完成：转换 {done} 个（其中动图转 GIF {gifs} 个），删除原文件 {deleted} 个，跳过 {skipped} 个，失败 {errors} 个"
    ))
}

fn find_font(custom: &str) -> Option<PathBuf> {
    if !custom.trim().is_empty() {
        let p = PathBuf::from(custom.trim());
        if p.is_file() { return Some(p); }
    }
    for name in ["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc", "arial.ttf"] {
        let p = Path::new("C:\\Windows\\Fonts").join(name);
        if p.is_file() { return Some(p); }
    }
    for p in ["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"] {
        let p = Path::new(p);
        if p.is_file() { return Some(p.to_path_buf()); }
    }
    None
}

fn wrap_text(font: &ab_glyph::FontArc, scale: ab_glyph::PxScale, text: &str, max_width: f32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut width = 0.0f32;
    for ch in text.chars() {
        let glyph = font.glyph_id(ch);
        let advance = font.as_scaled(scale).h_advance(glyph);
        if width + advance > max_width && !current.is_empty() {
            lines.push(current);
            current = String::new();
            width = 0.0;
        }
        current.push(ch);
        width += advance;
    }
    if !current.is_empty() { lines.push(current); }
    lines
}

fn load_font(custom: &str) -> Option<ab_glyph::FontArc> {
    let mut candidates = Vec::new();
    if !custom.trim().is_empty() {
        candidates.push(PathBuf::from(custom.trim()));
    }
    for name in ["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc", "arial.ttf"] {
        candidates.push(Path::new("C:\\Windows\\Fonts").join(name));
    }
    candidates.push(PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"));
    for path in candidates {
        if !path.is_file() { continue; }
        if let Ok(data) = fs::read(&path) {
            if let Ok(font) = ab_glyph::FontArc::try_from_vec(data) {
                return Some(font);
            }
        }
    }
    None
}

fn page_txt_merge(p: &Params, log: Logger) -> Result<String, String> {
    let target_suffix = if p.text.trim().is_empty() { ".txt" } else { p.text.trim() };
    let mut out_suffix = p.text2.trim().to_string();
    if out_suffix.is_empty() {
        out_suffix = target_suffix.to_string();
    } else if !out_suffix.starts_with('.') {
        out_suffix.insert(0, '.');
    }
    let files: Vec<PathBuf> = fsops::list_files(p.source, p.check1)?
        .into_iter()
        .filter(|file| {
            file.file_name()
                .map(|name| name.to_string_lossy().ends_with(target_suffix))
                .unwrap_or(false)
        })
        .collect();
    if files.is_empty() {
        return Err(format!("未找到任何 {target_suffix} 文件。"));
    }
    let separator = format!("\n{}\n", "=".repeat(50));
    let mut text = String::new();
    let mut count = 0usize;
    let mut errors = 0usize;
    for (index, file) in files.iter().enumerate() {
        match read_text_auto(file) {
            Ok(content) => {
                if index > 0 {
                    text.push_str(&separator);
                }
                text.push_str(&format!(
                    "===== 文件：{} 路径：{} =====\n{content}",
                    file.file_name().unwrap_or_default().to_string_lossy(),
                    file.display()
                ));
                count += 1;
            }
            Err(error) => {
                errors += 1;
                warn(log, format!("读取失败：{error}"));
            }
        }
    }
    let first_name = files[0]
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "合并".to_string());
    let base = if let Some(stem) = first_name.strip_suffix(target_suffix) {
        stem.to_string()
    } else {
        first_name
            .rsplit_once('.')
            .map(|(stem, _)| stem.to_string())
            .unwrap_or_else(|| first_name.clone())
    };
    let base = base.trim().to_string();
    let base = if base.is_empty() { "合并".to_string() } else { base };
    let dest = fsops::unique_path(&p.source.join(format!("{base}_合并结果{out_suffix}")));
    // Python 版用文本模式写出，Windows 下 \n 会被转成 \r\n；这里显式对齐，
    // 否则两边合并结果的字节数会差出「行数」那么多。
    let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    fs::write(&dest, text).map_err(|error| format!("写入失败：{error}"))?;
    info(
        log,
        format!(
            "合并 {count} 个文件（按相对路径自然排序）-> {}",
            dest.display()
        ),
    );
    Ok(format!(
        "完成：合并 {count} 个文件，失败 {errors} 个 -> {}",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// 自动识别编码读取文本：先按 UTF-8 严格解，失败再按 GBK 解（覆盖中文 GBK/GB18030）。
fn read_text_auto(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| format!("读取失败 {}：{error}", path.display()))?;
    if let Ok(text) = String::from_utf8(bytes.clone()) {
        return Ok(text.trim_start_matches('\u{feff}').to_string());
    }
    let (text, _, _) = encoding_rs::GBK.decode(&bytes);
    Ok(text.trim_start_matches('\u{feff}').to_string())
}

/// ⑱ 的清洗规则：去掉 NUL 与 Windows 非法字符（不是替换），trim 后截 200 字。
fn clean_filename(text: &str) -> String {
    let mut name: String = text
        .chars()
        .filter(|ch| *ch != '\0')
        .filter(|ch| !matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect();
    name = name.trim().to_string();
    let name: String = name.chars().take(200).collect();
    if name.is_empty() { "未命名".into() } else { name }
}

/// 后缀列表：`zip rar .7z` → ["zip","rar","7z"]（全角分隔符也认）。
fn parse_ext_list(text: &str, default: &[&str]) -> Vec<String> {
    let normalized = text.replace(['，', '、', '；', ',', ';'], " ");
    let mut result: Vec<String> = normalized
        .split_whitespace()
        .map(|item| item.trim_start_matches('*').trim_start_matches('.').to_ascii_lowercase())
        .filter(|item| !item.is_empty())
        .collect();
    if result.is_empty() {
        result = default.iter().map(|item| item.to_string()).collect();
    }
    result
}


fn parse_or(text: &str, default: i64) -> i64 {
    text.trim().parse::<i64>().unwrap_or(default)
}

fn page_encode(p: &Params, log: Logger) -> Result<String, String> {
    let options = encode::Options {
        source: p.source.to_path_buf(),
        output: p.output.unwrap_or(Path::new("")).to_path_buf(),
        mode: encode::Mode::from_index(p.select),
        codec_index: if p.check1 { 1 } else { 0 },
        quality: p.number,
        preset: "medium".to_string(),
        concurrency: 4,
        keep_dv: false,
        move_success: p.check2,
        move_error: false,
        move_grown: false,
        recursive: p.check3,
        burn_subtitles: p.check4,
        show_console: false,
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = if p.files.is_empty() {
        encode::run(options, &mut emit)?
    } else {
        encode::run_explicit(options, p.files, &mut emit)?
    };
    Ok(format!(
        "完成：成功 {} 个，失败 {} 个，变大 {} 个，跳过 {} 个",
        summary.ok, summary.failed, summary.grown, summary.skipped
    ))
}

fn page_merge(p: &Params, log: Logger) -> Result<String, String> {
    let options = video_merge::Options {
        source: p.source.to_path_buf(),
        output: p.output.unwrap_or(Path::new("")).to_path_buf(),
        recursive: p.check1,
        move_sources: p.check2,
        dry_run: p.check3,
        skip_long: p.check4,
        single_default: p.check5,
        // 与桌面端默认一致：超过 1G 自动分段
        split_over_gb: true,
        // 页码 9 的 --select 1 = 添加书签（章节）
        bookmarks: p.select == 1,
        move_dir: None,
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = video_merge::run(options, &mut emit)?;
    let mut text = format!(
        "完成：{} 组，生成 {} 个文件（单文件 {}），失败 {} 个",
        summary.groups, summary.outputs, summary.singles, summary.failed
    );
    if summary.split_groups > 0 {
        text.push_str(&format!(" · 超 1G 分段 {} 组", summary.split_groups));
    }
    Ok(text)
}

fn page_orientation(p: &Params, log: Logger) -> Result<String, String> {
    let exts = if p.text.trim().is_empty() {
        "mp4 mkv mov avi ts flv wmv webm m4v"
    } else {
        p.text
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = orientation::run(p.source, exts, p.check1, &mut emit)?;
    Ok(format!(
        "完成：横屏 {} 个，竖屏 {} 个，未识别 {} 个，失败 {} 个",
        summary.horizontal, summary.vertical, summary.unknown, summary.failed
    ))
}

fn page_audio(p: &Params, log: Logger) -> Result<String, String> {
    // 输出目录留空 = 输出到每个视频所在目录。
    let has_dest = p.output.is_some_and(|path| !path.as_os_str().is_empty());
    let output = p.output.filter(|path| !path.as_os_str().is_empty()).unwrap_or(p.source);
    let options = audio_extract::Options {
        source: p.source.to_path_buf(),
        dest: output.to_path_buf(),
        exts: p.text.to_string(),
        container: if p.select == 1 { "mka".into() } else { "auto".into() },
        recursive: p.check1,
        keep_structure: p.check2,
        per_video_dir: !has_dest,
        threads: p.number.clamp(1, 16) as usize,
        skip_existing: p.check3,
        move_to_tts: p.check4,
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let report = |done: usize, total: usize| report_progress(done, total);
    let summary = audio_extract::run(options, &mut emit, &report)?;
    let mut text = format!(
        "完成：提取 {} 个，跳过 {} 个，无音轨 {} 个，失败 {} 个",
        summary.ok, summary.skip, summary.noaudio, summary.fail
    );
    if summary.moved > 0 || summary.move_ignored > 0 {
        text.push_str(&format!(
            "；移动到tts {} 个，占用/同名忽略 {} 个",
            summary.moved, summary.move_ignored
        ));
    }
    Ok(text)
}

fn page_image_compress(p: &Params, log: Logger) -> Result<String, String> {
    let options = image_compress::Options {
        source: p.source.to_path_buf(),
        save_mode: p.select,
        outdir: p.output.unwrap_or(Path::new("")).to_path_buf(),
        to_jpeg: p.check1,
        quality: if p.number <= 0 { 100 } else { p.number.clamp(1, 100) as u8 },
        force: p.check3,
        recursive: p.check2,
        enable_compress: true,
        keep_exif: false,
        encoder: 0,
        collect_failed: false,
        faildir: PathBuf::from("dist"),
        enable_log: false,
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = if p.files.is_empty() {
        image_compress::run(options, &mut emit)?
    } else {
        image_compress::run_files(&options, p.files.to_vec(), &mut emit)?
    };
    Ok(format!(
        "完成：压缩 {} 个（省 {}），变大 {} 个，通过 {} 个，动图 {} 个，只读 {} 个，失败 {} 个",
        summary.ok,
        human_bytes(summary.saved_bytes.max(0) as u64),
        summary.bigger,
        summary.passed,
        summary.animated,
        summary.readonly,
        summary.failed
    ))
}

fn human_bytes(bytes: u64) -> String {
    let value = bytes as f64;
    if value < 1024.0 {
        format!("{bytes} B")
    } else if value < 1_048_576.0 {
        format!("{:.1} KB", value / 1024.0)
    } else if value < 1_073_741_824.0 {
        format!("{:.1} MB", value / 1_048_576.0)
    } else {
        format!("{:.2} GB", value / 1_073_741_824.0)
    }
}

fn page_image_md(p: &Params, log: Logger) -> Result<String, String> {
    let options = docs::MdOptions {
        source: p.source.to_path_buf(),
        folder: if p.text.trim().is_empty() {
            "记录".to_string()
        } else {
            p.text.to_string()
        },
        recursive: p.check1,
        add_folder_name: p.check2,
        add_file_name: p.check3,
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = docs::generate_md(options, &mut emit)?;
    Ok(format!(
        "完成：整理 {} 张图片（复制 {} 张）-> {}",
        summary.images, summary.copied, summary.md_path
    ))
}

fn page_txt2img(p: &Params, log: Logger) -> Result<String, String> {
    // 输出留空时直接写回 TXT 所在目录（每张图与对应 TXT 同级）。
    let output = p.output.unwrap_or(p.source);
    let font = if p.text.trim().is_empty() {
        PathBuf::from("C:/Windows/Fonts/simhei.ttf")
    } else {
        PathBuf::from(p.text.trim())
    };
    let options = docs::Txt2ImgOptions {
        source: p.source.to_path_buf(),
        output: output.to_path_buf(),
        font_path: font,
        font_size: if p.number <= 0 { 16.0 } else { p.number as f32 },
        max_chars: if p.text2.trim().is_empty() {
            50
        } else {
            parse_or(p.text2, 50).clamp(1, 500) as usize
        },
    };
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    let summary = docs::txt_to_images(options, &mut emit)?;
    Ok(format!(
        "完成：成功 {} 个，失败 {} 个，空文件 {} 个",
        summary.ok, summary.failed, summary.skipped
    ))
}

fn page_rsbackup(p: &Params, log: Logger) -> Result<String, String> {
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    if p.select == 1 {
        let dest = p.output.map(|value| value.to_path_buf());
        let restored = rsbackup::run_restore(
            p.source,
            p.text2,
            dest.as_deref().unwrap_or(Path::new("")),
            &mut emit,
        )?;
        return Ok(format!("恢复完成：{}", restored.display()));
    }
    if !p.source.is_file() {
        return Err("请选择一个要备份的文件。".into());
    }
    let options = rsbackup::BackupOptions {
        input: p.source.to_path_buf(),
        output: p.output.unwrap_or(Path::new("")).to_path_buf(),
        shares: if p.number <= 0 { 8 } else { p.number.clamp(3, 128) as usize },
        threshold: parse_or(p.text, 5).clamp(1, 128) as usize,
        password: p.text2.to_string(),
        encrypt: p.check1,
        encrypt_filename: p.check2,
    };
    let result = rsbackup::run_backup(&options, &mut emit)?;
    Ok(format!(
        "备份完成：{} 片，元数据 {}",
        result.shards, result.meta_path
    ))
}

fn page_hashscan(p: &Params, log: Logger) -> Result<String, String> {
    let mut emit = |message: String, level: u8| log(message, i32::from(level));
    // 5 = 合并库，6 = 导出 CSV
    if p.select == 5 {
        let plan = hashscan::plan_merge(p.source, true)?;
        let summary = hashscan::merge_dbs(&plan, &mut emit)?;
        return Ok(format!(
            "合并完成：目标库 {}｜新增 {}｜更新 {}｜跳过 {}｜删除来源库 {} 个",
            plan.target_db.display(),
            summary.inserted,
            summary.updated,
            summary.skipped,
            summary.removed
        ));
    }
    if p.select == 6 {
        let db = p.source.join("filehash.db");
        let out = match p.output {
            Some(path)
                if path
                    .extension()
                    .map(|value| value.eq_ignore_ascii_case("csv"))
                    .unwrap_or(false) =>
            {
                path.to_path_buf()
            }
            _ => p.source.join(format!(
                "hash_{}.csv",
                chrono::Local::now().format("%Y%m%d_%H%M%S")
            )),
        };
        let count = hashscan::export_csv(&db, Some(p.source), &out)?;
        return Ok(format!("已导出 {count} 行 → {}", out.display()));
    }
    let options = hashscan::Options {
        source: p.source.to_path_buf(),
        db: p.output.unwrap_or(Path::new("")).to_path_buf(),
        mode: hashscan::Mode::from_index(p.select),
        recursive: p.check1,
        sample_percent: if p.number <= 0 { 20 } else { p.number.clamp(1, 100) as usize },
        slow: true,
    };
    let summary = hashscan::run(options, &mut emit)?;
    Ok(format!(
        "完成：文件 {} 个｜新增 {}｜变更 {}｜缺失 {}｜补哈希 {}｜一致 {}｜失败 {}",
        summary.files,
        summary.new,
        summary.changed,
        summary.missing,
        summary.filled,
        summary.same,
        summary.errors
    ))
}

fn page_txt_rename(p: &Params, log: Logger) -> Result<String, String> {
    let files = fsops::list_files(p.source, false)?;
    let mut done = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    for file in files {
        if ext_lower(&file) != "txt" {
            continue;
        }
        let text = match read_text_auto(&file) {
            Ok(text) => text,
            Err(error) => {
                failed += 1;
                warn(log, format!("{}：{error}", file.display()));
                continue;
            }
        };
        let first = text.lines().next().unwrap_or("").trim_end_matches('\r');
        if first.trim().is_empty() {
            skipped += 1;
            info(
                log,
                format!(
                    "【跳过】{} 首行为空",
                    file.file_name().unwrap_or_default().to_string_lossy()
                ),
            );
            continue;
        }
        let name = format!("{}.txt", clean_filename(first));
        if file.file_name().map(|value| value.to_string_lossy() == name).unwrap_or(false) {
            skipped += 1;
            continue;
        }
        let dest = fsops::unique_path(&file.with_file_name(&name));
        match fs::rename(&file, &dest) {
            Ok(()) => {
                done += 1;
                info(
                    log,
                    format!(
                        "{} -> {}",
                        file.file_name().unwrap_or_default().to_string_lossy(),
                        dest.file_name().unwrap_or_default().to_string_lossy()
                    ),
                );
            }
            Err(error) => {
                failed += 1;
                warn(log, format!("{}：{error}", file.display()));
            }
        }
    }
    Ok(format!(
        "完成：重命名 {done} 个，跳过 {skipped} 个，失败 {failed} 个"
    ))
}

fn page_zip(p: &Params, log: Logger) -> Result<String, String> {
    let suffixes = parse_ext_list(p.text2, &["zip", "rar", "7z"]);
    let folder = if p.text.trim().is_empty() { "加密" } else { p.text.trim() };
    let mut emit = |message: String| info(log, message);
    let summary = archives::sort_archives(p.source, &suffixes, folder, p.check1, &mut emit)?;
    Ok(format!(
        "完成：加密 {} 个（已移入 [{}]），未加密 {} 个，无法判断 {} 个，失败 {} 个",
        summary.moved, folder, summary.plain, summary.unknown, summary.failed
    ))
}

fn page_robocopy(p: &Params, log: Logger) -> Result<String, String> {
    let out = p.output.ok_or("请选择目标目录。")?;
    let options = robocopy::Options {
        threads: p.number.clamp(1, 128) as u32,
        restart: p.check1,
        retry: 1,
        wait: 2,
        show_files: p.check2,
    };
    let mut emit = |message: String, level: i32| log(message, level);
    let code = robocopy::run(p.source, out, &options, &mut emit)?;
    if code >= 8 {
        return Err(format!("Robocopy 返回码 {code}：存在复制失败，详见日志。"));
    }
    Ok(format!("完成：Robocopy 返回码 {code}（0–7 均属正常）"))
}

pub fn run(p: Params, log: Logger) -> Result<String, String> {
    if !fsops::path_exists(&p.source) {
        return Err(format!("路径不存在：{}", p.source.display()));
    }
    match p.page {
        4 => page_live(&p, log),
        5 => page_seq(&p, log),
        6 => page_trim(&p, log),
        7 => page_encode(&p, log),
        8 => page_merge(&p, log),
        9 => page_orientation(&p, log),
        10 => page_audio(&p, log),
        11 => page_subtitle_clean(&p, log),
        12 => page_webp(&p, log),
        13 => page_image_compress(&p, log),
        14 => page_image_md(&p, log),
        15 => page_txt2img(&p, log),
        16 => page_txt_merge(&p, log),
        17 => page_txt_rename(&p, log),
        18 => page_zip(&p, log),
        19 => page_rsbackup(&p, log),
        20 => page_hashscan(&p, log),
        21 => page_robocopy(&p, log),
        page => Err(format!(
            "第 {page} 页尚未迁移完成（Rust 版暂不提供该功能，请继续使用 Python 版）。"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(name: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ft_tools_{name}_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn quiet() -> impl Fn(String, i32) + Sync {
        |_, _| {}
    }

    #[test]
    fn live_extracts_embedded_video() {
        let dir = temp_dir("live");
        let mut data = b"jpeg-header".to_vec();
        data.extend_from_slice(&[0, 0, 0, 0]);
        data.extend_from_slice(b"ftypmp42");
        data.extend_from_slice(&vec![0u8; 11_000]);
        fs::write(dir.join("IMG_001.jpg"), data).unwrap();
        fs::write(dir.join("plain.png"), [0u8; 4]).unwrap();
        let log = quiet();
        let result = run(Params {
            page: 4,
            source: &dir,
            output: None,
            text: "",
            number: 0,
            check1: true,
            check2: true,
            check3: true,
            select: 0,
            text2: "",
            check4: false,
            check5: false,
            files: &[],
        }, &log).unwrap();
        assert!(result.contains("实况 1"));
        assert!(dir.join("LivePhotos").join("videos").join("IMG_001.mp4").is_file());
        assert!(dir.join("StaticPhotos").join("plain.png").is_file());
    }

    #[test]
    fn seq_renames_with_width() {
        let dir = temp_dir("seq");
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("b.jpg"), "b").unwrap();
        let log = quiet();
        run(Params {
            page: 5,
            source: &dir,
            output: None,
            text: "1",
            number: 3,
            check1: false,
            check2: false,
            check3: false,
            select: 0,
            text2: "",
            check4: false,
            check5: false,
            files: &[],
        }, &log).unwrap();
        let names: Vec<String> = fs::read_dir(&dir).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().to_string()).collect();
        assert!(names.contains(&"001.txt".to_string()));
        assert!(names.contains(&"002.jpg".to_string()));
    }

    #[test]
    fn trim_removes_name_slice() {
        let dir = temp_dir("trim");
        fs::write(dir.join("abcdef.txt"), "x").unwrap();
        let log = quiet();
        run(Params {
            page: 6,
            source: &dir,
            output: None,
            text: "2",
            number: 1,
            check1: false,
            check2: false,
            check3: false,
            select: 0,
            text2: "",
            check4: false,
            check5: false,
            files: &[],
        }, &log).unwrap();
        assert!(dir.join("acdef.txt").is_file());
        assert!(!dir.join("abcdef.txt").exists());
    }

    #[test]
    fn subtitle_strips_tags_and_blank_runs() {
        let text = "1\n00:00:01,000 --> 00:00:02,000\n<font color=red>你好</font>\n\n\n{\\an8}世界\n";
        let cleaned = strip_subtitle(text);
        assert!(cleaned.contains("你好"));
        assert!(cleaned.contains("世界"));
        assert!(!cleaned.contains("<font"));
        assert!(!cleaned.contains("\\an8"));
        assert!(!cleaned.contains("\n\n\n"));
    }



    #[test]
    fn txt_merge_uses_python_naming_and_header() {
        let dir = temp_dir("merge");
        fs::write(dir.join("a.txt"), "AAA").unwrap();
        fs::write(dir.join("b.txt"), "BBB").unwrap();
        let log = quiet();
        run(
            Params {
                page: 16,
                source: &dir,
                output: None,
                text: ".txt",
                number: 0,
                check1: false,
                check2: false,
                check3: false,
                select: 0,
                text2: "",
                check4: false,
            check5: false,
            files: &[],
            },
            &log,
        )
        .unwrap();
        let merged = dir.join("a_合并结果.txt");
        assert!(merged.is_file());
        let text = fs::read_to_string(merged).unwrap().replace("\r\n", "\n");
        assert!(text.starts_with("===== 文件：a.txt 路径："));
        assert!(text.contains("\n==================================================\n"));
        assert!(text.contains("===== 文件：b.txt"));
    }

    #[test]
    fn txt_rename_uses_first_line_and_strips_illegal_chars() {
        let dir = temp_dir("txtrename");
        fs::write(dir.join("x.txt"), "  hello:world?  \nbody").unwrap();
        let log = quiet();
        run(
            Params {
                page: 17,
                source: &dir,
                output: None,
                text: "",
                number: 0,
                check1: false,
                check2: false,
                check3: false,
                select: 0,
                text2: "",
                check4: false,
            check5: false,
            files: &[],
            },
            &log,
        )
        .unwrap();
        assert!(dir.join("helloworld.txt").is_file());
    }

    #[test]
    fn trim_supports_add_and_replace_modes() {
        let dir = temp_dir("trimmode");
        fs::write(dir.join("a.txt"), "x").unwrap();
        let log = quiet();
        run(
            Params {
                page: 6,
                source: &dir,
                output: None,
                text: "X",
                number: 0,
                check1: false,
                check2: false,
                check3: false,
                select: 1,
                text2: "",
                check4: false,
            check5: false,
            files: &[],
            },
            &log,
        )
        .unwrap();
        assert!(dir.join("Xa.txt").is_file());
        run(
            Params {
                page: 6,
                source: &dir,
                output: None,
                text: "a",
                number: 0,
                check1: false,
                check2: false,
                check3: false,
                select: 2,
                text2: "b",
                check4: false,
            check5: false,
            files: &[],
            },
            &log,
        )
        .unwrap();
        assert!(dir.join("Xb.txt").is_file());
    }

}
