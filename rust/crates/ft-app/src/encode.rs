//! ⑧ 视频常用压制：调用 ffmpeg 重编码 / 极速转封装。
//!
//! 模式（与 Python 版一致）：
//! - `remux` 极速转封装：`-c copy` 换 mp4，不重编码；
//! - `640`   最长边压到 640，质量用该编码器的默认值；
//! - `hd`    保持原分辨率，固定 CRF 18；
//! - `custom` 用界面填的质量。
//!
//! 编码格式：H.265 / AV1；编码器按 NVENC → QSV → 软件 的顺序自动挑。
//! 成功后源文件归档到 `success/`，失败归档 `error/`，成品比源大则两者都进 `oversize/`。
//!
//! 说明：Rust 版暂不做字幕硬烧与杜比视界元数据写回（Python 版有），
//! 其余参数与命名保持一致。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ffmpeg;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Remux,
    P640,
    Hd,
    Custom,
}

impl Mode {
    pub fn from_index(index: i64) -> Self {
        match index {
            0 => Mode::Remux,
            1 => Mode::P640,
            2 => Mode::Hd,
            _ => Mode::Custom,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Mode::Remux => "remux",
            Mode::P640 => "640",
            Mode::Hd => "hd",
            Mode::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub source: PathBuf,
    /// 输出目录；空 = 源目录
    pub output: PathBuf,
    pub mode: Mode,
    /// 0 = H.265，1 = AV1
    pub codec_index: i64,
    /// 自定义质量（CRF/CQ）
    pub quality: i64,
    /// 完成后把源文件归档到 success/（默认 true）
    pub archive_source: bool,
    pub recursive: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub ok: usize,
    pub failed: usize,
    pub skipped: usize,
    pub grown: usize,
}

#[derive(Debug, Clone, Default)]
struct MediaInfo {
    width: u32,
    height: u32,
    rotation: i64,
    audio_codecs: Vec<String>,
}

fn even(value: f64) -> u32 {
    let rounded = value.round() as i64;
    (rounded - rounded % 2).max(2) as u32
}

/// 最长边限制到 edge（不放大）；返回 None 表示不需要缩放。
fn target_size(width: u32, height: u32, edge: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || width.max(height) <= edge {
        return None;
    }
    let edge = if edge % 2 == 0 { edge } else { edge - 1 };
    if width >= height {
        Some((edge, even(height as f64 * edge as f64 / width as f64)))
    } else {
        Some((even(width as f64 * edge as f64 / height as f64), edge))
    }
}

fn rotation_filter(rotation: i64) -> Option<&'static str> {
    match rotation {
        90 | -270 => Some("transpose=clock"),
        180 | -180 => Some("hflip,vflip"),
        270 | -90 => Some("transpose=cclock"),
        _ => None,
    }
}

fn detect_encoders(ffmpeg_path: &Path) -> HashMap<&'static str, String> {
    let mut result = HashMap::new();
    let Ok((_, text)) = ffmpeg::run(ffmpeg_path, &["-hide_banner".into(), "-encoders".into()])
    else {
        return result;
    };
    // `ffmpeg -encoders` 的行：` V....D libx265  libx265 H.265 ...`
    // 第一列是标志位，第二列才是编码器名。
    let has = |name: &str| {
        text.lines().any(|line| {
            let mut parts = line.split_whitespace();
            let flags = parts.next().unwrap_or("");
            if !flags.starts_with('V') {
                return false;
            }
            parts.next().map(|value| value == name).unwrap_or(false)
        })
    };
    for candidate in ["av1_nvenc", "av1_qsv", "libsvtav1", "libaom-av1", "librav1e"] {
        if has(candidate) {
            result.insert("av1", candidate.to_string());
            break;
        }
    }
    for candidate in ["hevc_nvenc", "hevc_qsv", "libx265"] {
        if has(candidate) {
            result.insert("hevc", candidate.to_string());
            break;
        }
    }
    result
}

fn probe_media(probe: &Path, path: &Path) -> MediaInfo {
    let mut info = MediaInfo::default();
    if let Some(text) = ffmpeg::probe_fields(probe, path, "stream=width,height:stream_tags=rotate", Some("v:0")) {
        if let Some(value) = ffmpeg::field_value(&text, "width") {
            info.width = value.parse().unwrap_or(0);
        }
        if let Some(value) = ffmpeg::field_value(&text, "height") {
            info.height = value.parse().unwrap_or(0);
        }
        if let Some(value) = ffmpeg::field_value(&text, "rotate") {
            info.rotation = value.parse::<f64>().unwrap_or(0.0).round() as i64;
        }
    }
    if info.rotation == 0 {
        // 新版本 ffprobe 把旋转放在 side_data 里
        if let Some(text) = ffmpeg::probe_fields(
            probe,
            path,
            "stream_side_data=rotation",
            Some("v:0"),
        ) {
            if let Some(value) = ffmpeg::field_value(&text, "rotation") {
                info.rotation = value.parse::<f64>().unwrap_or(0.0).round() as i64;
            }
        }
    }
    info.audio_codecs = ffmpeg::probe_audio_tracks(probe, path)
        .unwrap_or_default()
        .into_iter()
        .map(|(codec, _)| codec)
        .collect();
    info
}

fn default_quality(encoder: &str, codec: &str) -> i64 {
    match (encoder, codec) {
        ("hevc_nvenc", _) => 36,
        ("hevc_qsv", _) => 34,
        ("av1_nvenc", _) => 29,
        ("av1_qsv", _) => 24,
        ("libx265", _) => 24,
        ("libsvtav1", _) | ("libaom-av1", _) | ("librav1e", _) => 28,
        _ => 26,
    }
}

fn preset_for(encoder: &str) -> &'static str {
    match encoder {
        "hevc_nvenc" | "av1_nvenc" => "p5",
        "hevc_qsv" | "av1_qsv" => "medium",
        "libx265" => "medium",
        "libsvtav1" => "6",
        "libaom-av1" => "6",
        "librav1e" => "6",
        _ => "medium",
    }
}

fn video_args(encoder: &str, quality: i64) -> Vec<String> {
    let quality = quality.clamp(0, 63);
    match encoder {
        "hevc_nvenc" | "av1_nvenc" => vec![
            "-c:v".into(),
            encoder.into(),
            "-preset".into(),
            "p5".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            quality.to_string(),
            "-b:v".into(),
            "0".into(),
        ],
        "hevc_qsv" | "av1_qsv" => vec![
            "-c:v".into(),
            encoder.into(),
            "-global_quality".into(),
            quality.to_string(),
            "-preset".into(),
            "medium".into(),
        ],
        "libx265" => vec![
            "-c:v".into(),
            "libx265".into(),
            "-crf".into(),
            quality.to_string(),
            "-preset".into(),
            preset_for("libx265").into(),
        ],
        "libsvtav1" => vec![
            "-c:v".into(),
            "libsvtav1".into(),
            "-crf".into(),
            quality.to_string(),
            "-preset".into(),
            preset_for("libsvtav1").into(),
        ],
        "libaom-av1" => vec![
            "-c:v".into(),
            "libaom-av1".into(),
            "-crf".into(),
            quality.to_string(),
            "-b:v".into(),
            "0".into(),
            "-cpu-used".into(),
            preset_for("libaom-av1").into(),
        ],
        "librav1e" => vec![
            "-c:v".into(),
            "librav1e".into(),
            "-qp".into(),
            quality.to_string(),
            "-speed".into(),
            preset_for("librav1e").into(),
        ],
        other => vec!["-c:v".into(), other.into()],
    }
}

const MP4_AUDIO_OK: &[&str] = &["aac", "mp3", "ac3", "eac3", "alac", "mp2"];

/// 去掉成品名里叠加的 `.crf24` / `.640p_crf24` 后缀。
fn strip_quality_suffix(stem: &str) -> String {
    let mut text = stem.to_string();
    loop {
        let lower = text.to_lowercase();
        let Some(dot) = lower.rfind('.') else {
            break;
        };
        let tail = &lower[dot + 1..];
        let cleaned = tail
            .strip_prefix("640p_crf")
            .or_else(|| tail.strip_prefix("crf"));
        let Some(rest) = cleaned else {
            break;
        };
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        let leftover = &rest[digits.len()..];
        if leftover.is_empty() || (leftover.starts_with('_') && leftover[1..].chars().all(|ch| ch.is_ascii_digit())) {
            text.truncate(dot);
        } else {
            break;
        }
    }
    if text.is_empty() {
        stem.to_string()
    } else {
        text
    }
}

pub fn output_name(source: &Path, quality: i64, mode: Mode) -> String {
    let stem = source
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    let stem = strip_quality_suffix(&stem);
    match mode {
        Mode::Remux => format!("{stem}.mp4"),
        Mode::P640 => format!("{stem}.640p_crf{quality}.mp4"),
        _ => format!("{stem}.crf{quality}.mp4"),
    }
}

fn move_into(source: &Path, folder: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(folder).map_err(|error| format!("创建归档目录失败：{error}"))?;
    let name = source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut target = folder.join(&name);
    if target.exists() {
        let stem = source
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = source
            .extension()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        for index in 1..10_000 {
            let candidate = if ext.is_empty() {
                folder.join(format!("{stem}_{index}"))
            } else {
                folder.join(format!("{stem}_{index}.{ext}"))
            };
            if !candidate.exists() {
                target = candidate;
                break;
            }
        }
    }
    match fs::rename(source, &target) {
        Ok(()) => Ok(target),
        Err(_) => {
            fs::copy(source, &target).map_err(|error| format!("归档复制失败：{error}"))?;
            fs::remove_file(source).map_err(|error| format!("归档后删除源文件失败：{error}"))?;
            Ok(target)
        }
    }
}

fn build_command(
    ffmpeg_path: &Path,
    options: &Options,
    info: &MediaInfo,
    encoder: Option<&str>,
    quality: i64,
    dest: &Path,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        options.source.to_string_lossy().to_string(),
    ];
    if options.mode == Mode::Remux {
        args.extend(["-map", "0", "-c", "copy", "-movflags", "+faststart", "-f", "mp4"]
            .iter()
            .map(|item| item.to_string()));
        args.push(dest.to_string_lossy().to_string());
        return args;
    }
    let encoder = encoder.unwrap_or("libx265");
    args.extend(["-map", "0:v:0"].iter().map(|item| item.to_string()));
    if !info.audio_codecs.is_empty() {
        args.extend(["-map", "0:a?"].iter().map(|item| item.to_string()));
    }
    let mut filters: Vec<String> = Vec::new();
    if let Some(filter) = rotation_filter(info.rotation) {
        filters.push(filter.to_string());
    }
    if options.mode == Mode::P640 {
        if let Some((width, height)) = target_size(info.width, info.height, 640) {
            filters.push(format!("scale={width}:{height}"));
        }
    }
    if !filters.is_empty() {
        args.push("-vf".into());
        args.push(filters.join(","));
    }
    args.extend(video_args(encoder, quality));
    if info.audio_codecs.is_empty() {
        args.push("-an".into());
    } else {
        for (index, codec) in info.audio_codecs.iter().enumerate() {
            if MP4_AUDIO_OK.contains(&codec.as_str()) {
                args.push(format!("-c:a:{index}"));
                args.push("copy".into());
            } else {
                args.push(format!("-c:a:{index}"));
                args.push("aac".into());
                args.push(format!("-b:a:{index}"));
                args.push("192k".into());
            }
        }
    }
    // VFR 源保留时间戳；CFR 源也无副作用。
    args.extend(
        ["-fps_mode", "passthrough", "-enc_time_base", "1/90000"]
            .iter()
            .map(|item| item.to_string()),
    );
    if encoder.contains("hevc") || encoder == "libx265" {
        args.extend(["-tag:v", "hvc1"].iter().map(|item| item.to_string()));
    }
    args.extend(["-movflags", "+faststart", "-f", "mp4"].iter().map(|item| item.to_string()));
    args.push(dest.to_string_lossy().to_string());
    let _ = ffmpeg_path;
    args
}

fn collect_videos(source: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(format!("路径不存在：{}", source.display()));
    }
    let mut result = Vec::new();
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                // 跳过自己的归档目录，避免反复压 success/error/oversize
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if recursive && !matches!(name.as_str(), "success" | "error" | "oversize") {
                    stack.push(path);
                }
            } else if metadata.is_file() {
                let ext = path
                    .extension()
                    .map(|value| value.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if matches!(
                    ext.as_str(),
                    "mp4" | "mkv" | "mov" | "avi" | "ts" | "flv" | "wmv" | "webm" | "m4v" | "mpg"
                        | "mpeg" | "m2ts" | "mts"
                ) {
                    result.push(path);
                }
            }
        }
    }
    result.sort_by(|a, b| crate::fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    Ok(result)
}

pub fn run(options: Options, log: &mut impl FnMut(String, u8)) -> Result<Summary, String> {
    let files = collect_videos(&options.source, options.recursive)?;
    if files.is_empty() {
        log("未找到可压制的视频文件。".into(), 0);
        return Ok(Summary::default());
    }
    let (ffmpeg_path, probe) =
        ffmpeg::locate().ok_or("未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录。")?;
    let probe = probe.ok_or("未找到 ffprobe，无法读取视频参数。")?;
    let encoders = detect_encoders(&ffmpeg_path);
    let codec_key = if options.codec_index == 1 { "av1" } else { "hevc" };
    let encoder = if options.mode == Mode::Remux {
        None
    } else {
        Some(
            encoders
                .get(codec_key)
                .cloned()
                .ok_or_else(|| format!("ffmpeg 里没有可用的 {} 编码器。", codec_key.to_uppercase()))?,
        )
    };
    let encoder_name = encoder.clone();
    let quality = match options.mode {
        Mode::Hd => 18,
        Mode::Custom => options.quality.clamp(0, 63),
        _ => default_quality(encoder_name.as_deref().unwrap_or(""), codec_key),
    };
    let out_dir = if options.output.as_os_str().is_empty() {
        if options.source.is_file() {
            options.source.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            options.source.clone()
        }
    } else {
        options.output.clone()
    };
    fs::create_dir_all(&out_dir).map_err(|error| format!("创建输出目录失败：{error}"))?;

    log(
        format!(
            "模式：{}，编码：{}，编码器：{}，质量：{}，输出：{}",
            match options.mode {
                Mode::Remux => "极速转封装",
                Mode::P640 => "640p",
                Mode::Hd => "高清（CRF 18）",
                Mode::Custom => "自定义",
            },
            codec_key.to_uppercase(),
            encoder_name.as_deref().unwrap_or("不重编码"),
            if options.mode == Mode::Remux {
                "-".to_string()
            } else {
                quality.to_string()
            },
            out_dir.display()
        ),
        0,
    );
    if options.mode != Mode::Remux {
        log("提示：Rust 版暂不做字幕硬烧与杜比视界元数据写回。".into(), 2);
    }

    let mut summary = Summary::default();
    for source in files {
        let label = source
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let dest = out_dir.join(output_name(&source, quality, options.mode));
        if dest.exists() {
            summary.skipped += 1;
            log(format!("跳过·成品已存在　{label}"), 0);
            continue;
        }
        let info = probe_media(&probe, &source);
        if options.mode != Mode::Remux && (info.width == 0 || info.height == 0) {
            summary.failed += 1;
            log(format!("✘ 读不出视频尺寸，跳过　{label}"), 2);
            continue;
        }
        let args = build_command(
            &ffmpeg_path,
            &Options {
                source: source.clone(),
                ..options.clone()
            },
            &info,
            encoder_name.as_deref(),
            quality,
            &dest,
        );
        log(
            format!("开始：{label} → {}", dest.file_name().unwrap_or_default().to_string_lossy()),
            0,
        );
        let (code, text) = match ffmpeg::run(&ffmpeg_path, &args) {
            Ok(result) => result,
            Err(error) => {
                summary.failed += 1;
                log(format!("✘ {label}：{error}"), 2);
                continue;
            }
        };
        if code != 0 || !dest.is_file() {
            let _ = fs::remove_file(&dest);
            summary.failed += 1;
            let detail = text.lines().last().unwrap_or("未知错误").to_string();
            log(format!("✘ {label}：{detail}"), 2);
            if options.archive_source {
                if let Ok(path) = move_into(&source, &out_dir.join("error")) {
                    log(
                        format!("  源文件已移到 {}", path.file_name().unwrap_or_default().to_string_lossy()),
                        0,
                    );
                }
            }
            continue;
        }
        let before = fs::metadata(&source).map(|meta| meta.len()).unwrap_or(0);
        let after = fs::metadata(&dest).map(|meta| meta.len()).unwrap_or(0);
        if after > before && before > 0 {
            summary.grown += 1;
            let oversize = out_dir.join("oversize");
            let _ = move_into(&dest, &oversize);
            if options.archive_source {
                let _ = move_into(&source, &oversize);
            }
            log(
                format!(
                    "变大：{label}（{} → {}），已移入 oversize/",
                    human_size(before),
                    human_size(after)
                ),
                2,
            );
            continue;
        }
        summary.ok += 1;
        let ratio = if before > 0 {
            (1.0 - after as f64 / before as f64) * 100.0
        } else {
            0.0
        };
        log(
            format!(
                "✔ {label} → {}（{} → {}，省 {ratio:.1}%）",
                dest.file_name().unwrap_or_default().to_string_lossy(),
                human_size(before),
                human_size(after)
            ),
            0,
        );
        if options.archive_source {
            if let Ok(path) = move_into(&source, &out_dir.join("success")) {
                log(
                    format!(
                        "  源文件已移到 {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    0,
                );
            }
        }
    }
    Ok(summary)
}

fn human_size(bytes: u64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_long_edge_without_upscaling() {
        assert_eq!(target_size(1920, 1080, 640), Some((640, 360)));
        assert_eq!(target_size(1080, 1920, 640), Some((360, 640)));
        assert_eq!(target_size(640, 480, 640), None);
    }

    #[test]
    fn output_names_match_python() {
        let path = PathBuf::from("D:/x/movie.mkv");
        assert_eq!(output_name(&path, 24, Mode::Custom), "movie.crf24.mp4");
        assert_eq!(output_name(&path, 24, Mode::P640), "movie.640p_crf24.mp4");
        assert_eq!(output_name(&path, 0, Mode::Remux), "movie.mp4");
    }

    #[test]
    fn strips_stacked_quality_suffix() {
        assert_eq!(strip_quality_suffix("movie.crf24"), "movie");
        assert_eq!(strip_quality_suffix("movie.640p_crf24"), "movie");
        assert_eq!(strip_quality_suffix("movie.crf24_1"), "movie");
        assert_eq!(strip_quality_suffix("movie.2024"), "movie.2024");
    }

    #[test]
    fn maps_rotation_filters() {
        assert_eq!(rotation_filter(90), Some("transpose=clock"));
        assert_eq!(rotation_filter(180), Some("hflip,vflip"));
        assert_eq!(rotation_filter(270), Some("transpose=cclock"));
        assert_eq!(rotation_filter(0), None);
    }

    #[test]
    fn builds_remux_command_with_copy() {
        let options = Options {
            source: PathBuf::from("D:/x/a.mkv"),
            output: PathBuf::new(),
            mode: Mode::Remux,
            codec_index: 0,
            quality: 0,
            archive_source: false,
            recursive: false,
        };
        let args = build_command(Path::new("ffmpeg.exe"), &options, &MediaInfo::default(), None, 0, Path::new("D:/x/a.mp4"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "copy"));
        assert!(!args.contains(&"-c:v".to_string()));
    }
    #[test]
    fn remuxes_with_real_ffmpeg() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-encode-real-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        let sample = dir.join("clip.mkv");
        let args: Vec<String> = [
            "-hide_banner", "-y", "-loglevel", "error",
            "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
            "-f", "lavfi", "-i", "sine=frequency=440",
            "-t", "0.5", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
        ]
        .iter()
        .map(|item| item.to_string())
        .chain([sample.to_string_lossy().to_string()])
        .collect();
        if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let out = dir.join("out");
        let mut lines = Vec::new();
        let summary = run(
            Options {
                source: dir.clone(),
                output: out.clone(),
                mode: Mode::Remux,
                codec_index: 0,
                quality: 0,
                archive_source: false,
                recursive: false,
            },
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        // 换容器后体积可能略大（小样本尤其明显）：与 Python 版一致，
        // 体积变大时源文件与成品都会移进 oversize/。
        assert_eq!(summary.ok + summary.grown, 1, "lines: {lines:?}");
        assert!(
            out.join("clip.mp4").is_file() || out.join("oversize").join("clip.mp4").is_file(),
            "lines: {lines:?}"
        );
        let _ = fs::remove_dir_all(dir);
    }

}
