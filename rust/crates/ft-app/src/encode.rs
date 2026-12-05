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

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;

use crate::ffmpeg;
use crate::fsops;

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

    /// ⑧ 新界面顺序：640p / 高清 / 自定义 / 极速转封装。
    pub fn from_ui(index: i64) -> Self {
        match index {
            0 => Mode::P640,
            1 => Mode::Hd,
            2 => Mode::Custom,
            _ => Mode::Remux,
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
    /// 自定义 preset（按编码器取 p1…/veryfast…/数字）
    pub preset: String,
    /// 并发任务数（1–16）
    pub concurrency: usize,
    /// 保留杜比视界 RPU（强制 libx265，较慢）
    pub keep_dv: bool,
    /// 完成后把成功源文件移到 success/
    pub move_success: bool,
    /// 完成后把失败源文件移到 error/
    pub move_error: bool,
    /// 成品比源大时把源与成品移到 oversize/
    pub move_grown: bool,
    pub recursive: bool,
    /// 硬烧字幕（内嵌文字轨优先，没有再用同名外挂字幕）
    pub burn_subtitles: bool,
    /// 显示 ffmpeg 控制台窗口
    pub show_console: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub ok: usize,
    pub failed: usize,
    pub skipped: usize,
    pub grown: usize,
    /// 用户点「停止」时尚未开始或中途被杀掉的文件数
    pub stopped: usize,
}

/// ⑧ 单个文件的进度事件（总进度由调用方按文件平均）。
#[derive(Debug, Clone)]
pub struct ProgressUpdate {
    pub path: PathBuf,
    pub percent: u8,
    pub status: String,
    pub overall: u8,
    pub done: usize,
    pub total: usize,
}

enum WorkerEvent {
    Log(String, u8),
    Progress {
        path: PathBuf,
        percent: u8,
        speed: String,
    },
    Final {
        path: PathBuf,
        status: String,
        percent: u8,
    },
}

/// ⑧ 压制需要的全部参数（一次 ffprobe JSON 得到）。
#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    width: u32,
    height: u32,
    duration: f64,
    rotation: i64,
    audio_codecs: Vec<String>,
    subs: Vec<SubTrack>,
    /// 杜比视界（DOVI configuration record）
    dovi: bool,
    /// 位深（8 / 10 …）与色度（420 / 422 / 444）
    bit_depth: u32,
    chroma: u32,
    /// HDR / 色彩标签（杜比视界源通常为 bt2020 + smpte2084）
    hdr: bool,
    color_primaries: String,
    color_trc: String,
    color_space: String,
}

/// ⑧ 列表里展示的视频信息（一次 ffprobe JSON 读取）。
#[derive(Debug, Clone, Default)]
pub struct VideoMeta {
    pub duration: f64,
    pub duration_text: String,
    pub resolution: String,
    pub fps_text: String,
    pub codec_text: String,
    pub subtitle_text: String,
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

/// 真跑 0.2 秒黑帧：列出编码器 != 真的能用（没显卡 / 驱动旧都会失败）。
fn encoder_works(ffmpeg_path: &Path, encoder: &str) -> bool {
    let args: Vec<String> = [
        "-hide_banner",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=black:s=256x256:d=0.2",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ]
    .iter()
    .map(|value| value.to_string())
    .collect();
    matches!(ffmpeg::run(ffmpeg_path, &args), Ok((0, _)))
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
        if has(candidate) && encoder_works(ffmpeg_path, candidate) {
            result.insert("av1", candidate.to_string());
            break;
        }
    }
    for candidate in ["hevc_nvenc", "hevc_qsv", "libx265"] {
        if has(candidate) && encoder_works(ffmpeg_path, candidate) {
            result.insert("hevc", candidate.to_string());
            break;
        }
    }
    result
}

/// ⑧ 界面需要的编码器信息（启动时后台探测一次）。
#[derive(Debug, Clone, Default)]
pub struct EncoderSet {
    pub av1: Option<String>,
    pub hevc: Option<String>,
    /// libx265 是否支持 -dolbyvision（旧版 x265 不支持）
    pub libx265_dolby: bool,
}

impl EncoderSet {
    pub fn for_codec(&self, codec_index: i64) -> Option<String> {
        if codec_index == 1 {
            self.av1.clone()
        } else {
            self.hevc.clone()
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "编码器：AV1 → {}；H.265（HEVC）→ {}",
            encoder_label(self.av1.as_deref()),
            encoder_label(self.hevc.as_deref())
        )
    }
}

pub fn detect_for_ui(ffmpeg_path: &Path) -> EncoderSet {
    let found = detect_encoders(ffmpeg_path);
    let libx265_dolby = supports_libx265_dolby(ffmpeg_path);
    EncoderSet {
        av1: found.get("av1").cloned(),
        hevc: found.get("hevc").cloned(),
        libx265_dolby,
    }
}

fn supports_libx265_dolby(ffmpeg_path: &Path) -> bool {
    let args: Vec<String> = ["-hide_banner", "-h", "encoder=libx265"]
        .iter()
        .map(|value| value.to_string())
        .collect();
    matches!(ffmpeg::run(ffmpeg_path, &args), Ok((_, text)) if text.contains("-dolbyvision"))
}

pub fn encoder_label(encoder: Option<&str>) -> String {
    let Some(encoder) = encoder else {
        return "无".to_string();
    };
    if encoder.ends_with("_nvenc") {
        format!("NVENC（{encoder}）")
    } else if encoder.ends_with("_qsv") {
        format!("QSV（{encoder}）")
    } else {
        format!("软件（{encoder}）")
    }
}

pub fn is_hardware(encoder: &str) -> bool {
    encoder.ends_with("_nvenc") || encoder.ends_with("_qsv")
}

/// 按编码器给 preset 下拉选项；与 Python 版一致。
pub fn preset_values(encoder: Option<&str>) -> Vec<String> {
    let Some(encoder) = encoder else {
        return vec!["无".to_string()];
    };
    let values: Vec<String> = if encoder.ends_with("_nvenc") {
        (1..=7).map(|index| format!("p{index}")).collect()
    } else if encoder.ends_with("_qsv") {
        ["veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow"]
            .iter()
            .map(|value| value.to_string())
            .collect()
    } else if encoder == "libsvtav1" {
        (0..14).map(|index| index.to_string()).collect()
    } else if encoder == "libaom-av1" {
        (0..9).map(|index| index.to_string()).collect()
    } else if encoder == "librav1e" {
        (0..11).step_by(2).map(|index| index.to_string()).collect()
    } else {
        ["ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow"]
            .iter()
            .map(|value| value.to_string())
            .collect()
    };
    values
}

pub fn default_preset(encoder: Option<&str>, codec_index: i64) -> String {
    let Some(encoder) = encoder else {
        return "无".to_string();
    };
    if encoder.ends_with("_nvenc") {
        if codec_index == 1 { "p1".to_string() } else { "p4".to_string() }
    } else if encoder.ends_with("_qsv") {
        "medium".to_string()
    } else if encoder == "libsvtav1" {
        "8".to_string()
    } else if encoder == "libaom-av1" {
        "6".to_string()
    } else if encoder == "librav1e" {
        "8".to_string()
    } else {
        "medium".to_string()
    }
}


const TEXT_SUB_CODECS: &[&str] = &[
    "subrip", "srt", "ass", "ssa", "mov_text", "webvtt", "text", "microdvd", "subviewer",
    "subviewer1", "jacosub", "sami", "realtext", "stl", "vplayer", "pjs", "mpl2", "eia_608",
    "eia_708", "dvb_teletext",
];
const EXT_SUB_EXTS: &[&str] = &["ass", "ssa", "srt", "vtt"];
const ASS_DEFAULT_PLAYRES: (u32, u32) = (384, 288);

#[derive(Debug, Clone, Default)]
struct SubTrack {
    index: i64,
    codec: String,
    lang: String,
    title: String,
    forced: bool,
    default: bool,
}

#[derive(Debug, Clone)]
struct Subtitle {
    /// 工作目录内的相对文件名（滤镜里直接写它，避免盘符转义）
    name: String,
    playres: Option<(u32, u32)>,
    label: String,
}

fn json_track_bool(stream: &serde_json::Value, group: &str, key: &str) -> bool {
    stream
        .get(group)
        .and_then(|value| value.get(key))
        .and_then(|value| value.as_i64())
        .map(|value| value != 0)
        .unwrap_or(false)
}

fn json_track_text(stream: &serde_json::Value, group: &str, key: &str) -> String {
    stream
        .get(group)
        .and_then(|value| value.get(key))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string()
}

/// yuv420p10le -> (420, 10)；nv12 -> (420, 8)
fn parse_pix_fmt(text: &str) -> (u32, u32) {
    let mut chroma = 420;
    for candidate in [444u32, 422, 420, 411, 410] {
        if text.contains(&candidate.to_string()) {
            chroma = candidate;
            break;
        }
    }
    // 只看位深后缀：nv12 里的 "12" 是色度采样名，不是位深
    let depth = if text.contains("p010")
        || text.contains("p210")
        || text.ends_with("10le")
        || text.ends_with("10be")
    {
        10
    } else if text.contains("p012")
        || text.contains("p212")
        || text.ends_with("12le")
        || text.ends_with("12be")
    {
        12
    } else {
        8
    };
    (chroma, depth)
}

fn is_zh_track(track: &SubTrack) -> bool {
    const KEYS: &[&str] = &["zh", "chi", "zho", "cn", "chs", "cht", "sc", "tc"];
    if KEYS.contains(&track.lang.as_str()) || track.lang.starts_with("zh") {
        return true;
    }
    let title = track.title.to_lowercase();
    ["中文", "简体", "繁体", "中字", "chs", "cht"]
        .iter()
        .any(|key| title.contains(key))
}

/// 优先中文完整轨 -> 默认轨 -> 中文 forced -> 第一条非 forced -> 第一条文字轨。
fn pick_subtitle(subs: &[SubTrack]) -> Option<&SubTrack> {
    let text_subs: Vec<&SubTrack> = subs
        .iter()
        .filter(|track| TEXT_SUB_CODECS.contains(&track.codec.as_str()))
        .collect();
    if text_subs.is_empty() {
        return None;
    }
    if let Some(track) = text_subs
        .iter()
        .find(|track| is_zh_track(track) && !track.forced)
    {
        return Some(track);
    }
    if let Some(track) = text_subs.iter().find(|track| track.default && !track.forced) {
        return Some(track);
    }
    if let Some(track) = text_subs.iter().find(|track| is_zh_track(track)) {
        return Some(track);
    }
    if let Some(track) = text_subs.iter().find(|track| !track.forced) {
        return Some(track);
    }
    text_subs.first().copied()
}

fn sub_lang_score(suffix: &str) -> bool {
    let lower = suffix.to_lowercase();
    [
        "zh", "chi", "zho", "cn", "chs", "cht", "sc", "tc", "chinese", "中文", "简体", "繁体",
        "中字",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

/// 视频同目录的同名外挂字幕：中文语言后缀 > 完全同名 > 其他语言后缀。
fn find_external_subtitle(src: &Path) -> Option<PathBuf> {
    let folder = src.parent()?;
    let stem = src
        .file_stem()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut best: Option<(u8, String, PathBuf)> = None;
    for entry in fs::read_dir(folder).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .map(|value| value.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !EXT_SUB_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let base = path
            .file_stem()
            .map(|value| value.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let score = if base == stem {
            3
        } else if let Some(suffix) = base.strip_prefix(&format!("{stem}.")) {
            if suffix.is_empty() || suffix.split('.').count() > 2 || suffix.contains(' ') {
                continue;
            }
            if sub_lang_score(suffix) {
                4
            } else {
                2
            }
        } else {
            continue;
        };
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let better = match &best {
            None => true,
            Some((current, current_name, _)) => {
                score > *current
                    || (score == *current
                        && crate::fsops::natural_cmp(&name, current_name).is_lt())
            }
        };
        if better {
            best = Some((score, name, path));
        }
    }
    best.map(|(_, _, path)| path)
}

fn strip_braces(text: &str) -> String {
    let mut cleaned = String::new();
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    cleaned
}

fn ass_has_dialogue(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let fields: Vec<&str> = rest.splitn(10, ',').collect();
        let Some(raw) = fields.get(9) else { continue };
        if !strip_braces(raw).trim().is_empty() {
            return true;
        }
    }
    false
}

/// 删掉 Dialogue 里的 {...} 覆盖标签；{\p1} 矢量绘图事件整条丢弃。
fn strip_ass_override_tags(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let mut out: Vec<String> = Vec::new();
    let mut in_events = false;
    let mut changed = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_events = trimmed.to_lowercase().starts_with("[events]");
            out.push(line.to_string());
            continue;
        }
        if in_events && trimmed.to_lowercase().starts_with("dialogue:") {
            let mut parts: Vec<String> = line.splitn(10, ',').map(|item| item.to_string()).collect();
            if parts.len() != 10 {
                out.push(line.to_string());
                continue;
            }
            let raw = parts[9].clone();
            if ["\\p0", "\\p1", "\\p2", "\\p3", "\\p4"]
                .iter()
                .any(|tag| raw.contains(tag))
            {
                changed = true;
                continue;
            }
            let cleaned = strip_braces(&raw);
            if cleaned != raw {
                changed = true;
            }
            parts[9] = cleaned;
            out.push(parts.join(","));
            continue;
        }
        out.push(line.to_string());
    }
    if !changed {
        return false;
    }
    let mut text = out.join("\n");
    if !text.ends_with('\n') {
        text.push('\n');
    }
    fs::write(path, text).is_ok()
}

/// 读 ASS/SSA 的 PlayResX / PlayResY；读不到用 libass 默认 384x288。
fn read_ass_playres(path: &Path) -> (u32, u32) {
    let (mut prx, mut pry) = ASS_DEFAULT_PLAYRES;
    let Ok(text) = fs::read_to_string(path) else {
        return (prx, pry);
    };
    for line in text.lines().take(80) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if (lower.starts_with("playresx") || lower.starts_with("playresy")) && trimmed.contains(':')
        {
            let value = trimmed
                .split_once(':')
                .map(|(_, rest)| rest.trim().parse::<u32>().unwrap_or(0))
                .unwrap_or(0);
            if (16..=8192).contains(&value) {
                if lower.starts_with("playresx") {
                    prx = value;
                } else {
                    pry = value;
                }
            }
        } else if trimmed.starts_with('[') && !lower.contains("script info") {
            break;
        }
    }
    (prx, pry)
}

fn sub_style(width: u32, height: u32, playres: Option<(u32, u32)>) -> String {
    let width = width.max(1);
    let height = height.max(1);
    let (prx, pry) = playres.unwrap_or(ASS_DEFAULT_PLAYRES);
    let kx = (prx as f64 / width as f64).max(0.05);
    let ky = (pry as f64 / height as f64).max(0.05);
    let size_px = ((width as f64 * 20.0 / 640.0).round() as i64).clamp(14, 40);
    let mlr_px = ((width as f64 * 0.025).round() as i64).clamp(8, 48);
    let mv_px = ((height as f64 * 0.04).round() as i64).clamp(12, 72);
    let outline_px = ((size_px as f64 / 9.0).round() as i64).clamp(1, 3);
    let shadow_px = ((size_px as f64 / 18.0).round() as i64).clamp(1, 2);
    format!(
        "FontName=Microsoft YaHei,FontSize={},PrimaryColour=&H00FFFFFF,SecondaryColour=&H00FFFFFF,OutlineColour=&H00000000,BackColour=&H80000000,Bold=0,Italic=0,Underline=0,StrikeOut=0,BorderStyle=1,Outline={},Shadow={},Alignment=2,MarginL={},MarginR={},MarginV={},WrapStyle=0",
        ((size_px as f64 * ky).round() as i64).max(6),
        ((outline_px as f64 * ky).round() as i64).max(1),
        ((shadow_px as f64 * ky).round() as i64).max(1),
        ((mlr_px as f64 * kx).round() as i64).max(2),
        ((mlr_px as f64 * kx).round() as i64).max(2),
        ((mv_px as f64 * ky).round() as i64).max(2)
    )
}

fn extract_embedded(ffmpeg_path: &Path, src: &Path, index: i64, work: &Path) -> Option<PathBuf> {
    let out = work.join("sub.ass");
    let _ = fs::remove_file(&out);
    let args: Vec<String> = ["-y", "-v", "error"]
        .iter()
        .map(|value| value.to_string())
        .chain(["-i".to_string(), src.to_string_lossy().to_string()])
        .chain(["-map".to_string(), format!("0:{index}")])
        .chain(["-c:s".to_string(), "ass".to_string(), "sub.ass".to_string()])
        .collect();
    let (code, _) = ffmpeg::run_in(ffmpeg_path, &args, Some(work)).ok()?;
    if code != 0 || fs::metadata(&out).map(|meta| meta.len()).unwrap_or(0) == 0 {
        return None;
    }
    strip_ass_override_tags(&out);
    if ass_has_dialogue(&out) {
        Some(out)
    } else {
        None
    }
}

fn extract_external(ffmpeg_path: &Path, sub_path: &Path, work: &Path) -> Option<PathBuf> {
    let out = work.join("sub.ass");
    let ext = sub_path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut attempts: Vec<Vec<&str>> = vec![Vec::new()];
    if matches!(ext.as_str(), "srt" | "vtt") {
        attempts.push(vec!["-sub_charenc", "GB18030"]);
    }
    for extra in attempts {
        let _ = fs::remove_file(&out);
        let mut args: Vec<String> = ["-y", "-v", "error"]
            .iter()
            .map(|value| value.to_string())
            .collect();
        args.extend(extra.iter().map(|value| value.to_string()));
        args.push("-i".to_string());
        args.push(sub_path.to_string_lossy().to_string());
        args.extend(
            ["-c:s", "ass", "sub.ass"]
                .iter()
                .map(|value| value.to_string()),
        );
        let Ok((code, _)) = ffmpeg::run_in(ffmpeg_path, &args, Some(work)) else {
            continue;
        };
        if code == 0 && fs::metadata(&out).map(|meta| meta.len()).unwrap_or(0) > 0 {
            strip_ass_override_tags(&out);
            if ass_has_dialogue(&out) {
                return Some(out);
            }
        }
    }
    None
}

/// 准备硬烧字幕：内嵌文字轨优先，没有再用同名外挂字幕。
fn prepare_subtitle(
    ffmpeg_path: &Path,
    src: &Path,
    info: &MediaInfo,
    work: &Path,
) -> Option<Subtitle> {
    if let Some(track) = pick_subtitle(&info.subs) {
        if let Some(path) = extract_embedded(ffmpeg_path, src, track.index, work) {
            let playres = read_ass_playres(&path);
            let label = if track.lang.is_empty() {
                format!("内嵌轨 #{}", track.index)
            } else {
                format!("内嵌轨 #{}（{}）", track.index, track.lang)
            };
            return Some(Subtitle {
                name: "sub.ass".into(),
                playres: Some(playres),
                label,
            });
        }
    }
    let path = find_external_subtitle(src)?;
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let ass = extract_external(ffmpeg_path, &path, work)?;
    let playres = read_ass_playres(&ass);
    Some(Subtitle {
        name: "sub.ass".into(),
        playres: Some(playres),
        label: format!("外挂字幕 {name}"),
    })
}

fn dv_vbv_kbps(width: u32, height: u32) -> i64 {
    let rate = width as f64 * height as f64 * 30.0 * 0.30 / 1000.0;
    (rate.round() as i64).clamp(3000, 200000)
}

fn streams_of(value: &serde_json::Value) -> &[serde_json::Value] {
    value
        .get("streams")
        .and_then(|item| item.as_array())
        .map(|list| list.as_slice())
        .unwrap_or(&[])
}

fn stream_kind(stream: &serde_json::Value) -> &str {
    stream
        .get("codec_type")
        .and_then(|item| item.as_str())
        .unwrap_or("")
}

fn video_stream(value: &serde_json::Value) -> Option<&serde_json::Value> {
    streams_of(value)
        .iter()
        .find(|stream| stream_kind(stream) == "video")
}

fn has_dovi(stream: &serde_json::Value) -> bool {
    stream
        .get("side_data_list")
        .and_then(|item| item.as_array())
        .map(|list| {
            list.iter().any(|side| {
                side.get("side_data_type")
                    .and_then(|value| value.as_str())
                    .map(|text| text.to_uppercase().contains("DOVI"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// 时长：容器 duration 优先，缺失时退回视频流自己的 duration。
fn parse_duration(value: &serde_json::Value, video: Option<&serde_json::Value>) -> f64 {
    value
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(|item| item.as_str())
        .and_then(|item| item.parse::<f64>().ok())
        .or_else(|| {
            video
                .and_then(|stream| stream.get("duration"))
                .and_then(|item| item.as_str())
                .and_then(|item| item.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

fn parse_audio_codecs(value: &serde_json::Value) -> Vec<String> {
    streams_of(value)
        .iter()
        .filter(|stream| stream_kind(stream) == "audio")
        .filter_map(|stream| {
            stream
                .get("codec_name")
                .and_then(|item| item.as_str())
                .map(|codec| codec.to_lowercase())
        })
        .collect()
}

fn parse_subtitles(value: &serde_json::Value) -> Vec<SubTrack> {
    streams_of(value)
        .iter()
        .filter(|stream| stream_kind(stream) == "subtitle")
        .map(|stream| SubTrack {
            index: stream
                .get("index")
                .and_then(|item| item.as_i64())
                .unwrap_or(0),
            codec: stream
                .get("codec_name")
                .and_then(|item| item.as_str())
                .unwrap_or("")
                .to_lowercase(),
            lang: json_track_text(stream, "tags", "language").to_lowercase(),
            title: json_track_text(stream, "tags", "title"),
            forced: json_track_bool(stream, "disposition", "forced"),
            default: json_track_bool(stream, "disposition", "default"),
        })
        .collect()
}

fn parse_media_info(value: &serde_json::Value) -> MediaInfo {
    let mut info = MediaInfo::default();
    let video = video_stream(value);
    if let Some(video) = video {
        info.width = video.get("width").and_then(|item| item.as_u64()).unwrap_or(0) as u32;
        info.height = video
            .get("height")
            .and_then(|item| item.as_u64())
            .unwrap_or(0) as u32;
        info.rotation = ffmpeg::stream_rotation(video);
        info.dovi = has_dovi(video);
        if let Some(pix_fmt) = video.get("pix_fmt").and_then(|item| item.as_str()) {
            let (chroma, depth) = parse_pix_fmt(pix_fmt);
            info.chroma = chroma;
            info.bit_depth = depth;
        }
        info.color_primaries = video
            .get("color_primaries")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string();
        info.color_trc = video
            .get("color_transfer")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string();
        info.color_space = video
            .get("color_space")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string();
        info.hdr = info.color_primaries == "bt2020"
            || matches!(info.color_trc.as_str(), "smpte2084" | "arib-std-b67");
    }
    info.duration = parse_duration(value, video);
    info.audio_codecs = parse_audio_codecs(value);
    info.subs = parse_subtitles(value);
    info
}

fn probe_media(probe: &Path, path: &Path) -> MediaInfo {
    ffmpeg::probe_json(probe, path)
        .map(|value| parse_media_info(&value))
        .unwrap_or_default()
}

fn duration_label(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn fps_label(value: f64) -> String {
    if value <= 0.0 {
        return "—".to_string();
    }
    if (value - value.round()).abs() < 0.05 {
        format!("{:.0}", value)
    } else {
        format!("{:.2}", value)
    }
}

fn parse_fps(value: Option<&serde_json::Value>) -> f64 {
    let Some(text) = value.and_then(|item| item.as_str()) else {
        return 0.0;
    };
    let mut parts = text.split('/');
    let numerator = parts.next().and_then(|item| item.parse::<f64>().ok()).unwrap_or(0.0);
    let denominator = parts.next().and_then(|item| item.parse::<f64>().ok()).unwrap_or(1.0);
    if denominator <= 0.0 {
        0.0
    } else {
        numerator / denominator
    }
}

/// 从同一次 JSON 里取列表要显示的字段。
fn parse_video_meta(value: &serde_json::Value, path: &Path) -> Option<VideoMeta> {
    let video = video_stream(value)?;
    let duration = parse_duration(value, Some(video));
    let width = video
        .get("width")
        .and_then(|item| item.as_u64())
        .unwrap_or(0);
    let height = video
        .get("height")
        .and_then(|item| item.as_u64())
        .unwrap_or(0);
    let codec = video
        .get("codec_name")
        .and_then(|item| item.as_str())
        .unwrap_or("")
        .to_string();
    let pix_fmt = video
        .get("pix_fmt")
        .and_then(|item| item.as_str())
        .unwrap_or("");
    let (chroma, depth) = parse_pix_fmt(pix_fmt);
    let codec_text = if codec.is_empty() {
        "—".to_string()
    } else if depth > 0 && chroma > 0 {
        format!("{codec} {depth}bit {chroma}")
    } else {
        codec
    };
    let fps = {
        let avg = parse_fps(video.get("avg_frame_rate"));
        if avg > 0.0 {
            avg
        } else {
            parse_fps(video.get("r_frame_rate"))
        }
    };
    let subs: Vec<&serde_json::Value> = streams_of(value)
        .iter()
        .filter(|stream| {
            let codec = stream
                .get("codec_name")
                .and_then(|item| item.as_str())
                .unwrap_or("");
            stream_kind(stream) == "subtitle" && TEXT_SUB_CODECS.contains(&codec)
        })
        .collect();
    let subtitle_text = if !subs.is_empty() {
        let langs = subs
            .iter()
            .take(2)
            .map(|stream| {
                stream
                    .get("tags")
                    .and_then(|tags| tags.get("language"))
                    .and_then(|item| item.as_str())
                    .unwrap_or("?")
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("{}条 {langs}", subs.len())
    } else if let Some(ext) = find_external_subtitle(path) {
        format!(
            "外挂 {}",
            ext.extension()
                .map(|value| value.to_string_lossy().to_uppercase())
                .unwrap_or_default()
        )
    } else {
        "无".to_string()
    };
    Some(VideoMeta {
        duration,
        duration_text: duration_label(duration),
        resolution: if width == 0 || height == 0 {
            "—".to_string()
        } else {
            format!("{width}x{height}")
        },
        fps_text: fps_label(fps),
        codec_text,
        subtitle_text,
    })
}

/// 列表探测结果：显示字段 + 压制参数，来自同一次 ffprobe。
#[derive(Debug, Clone)]
pub struct ProbedVideo {
    pub meta: VideoMeta,
    pub info: MediaInfo,
}

/// ⑧ 一次 ffprobe 读取列表所需的全部信息（显示字段 + 压制参数）。
pub fn probe_video_full(probe: &Path, path: &Path) -> Option<ProbedVideo> {
    let value = ffmpeg::probe_json(probe, path)?;
    let meta = parse_video_meta(&value, path)?;
    let info = parse_media_info(&value);
    Some(ProbedVideo { meta, info })
}

/// 并行读取多个视频（列表页用，4 线程是 Python 版验证过的并发度）。
/// 每完成一个回调 `(已完成数, 路径, 结果)`；结果按完成顺序到达，不保证输入顺序。
pub fn probe_videos_parallel<F>(probe: &Path, paths: &[PathBuf], workers: usize, mut on_done: F)
where
    F: FnMut(usize, &Path, Option<ProbedVideo>) + Send,
{
    let total = paths.len();
    if total == 0 {
        return;
    }
    let workers = workers.clamp(1, 8).min(total);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::atomic::AtomicUsize::new(0);
    let callback = Mutex::new(&mut on_done);
    thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let done = &done;
            let callback = &callback;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= total {
                        break;
                    }
                    let path = &paths[index];
                    let result = probe_video_full(probe, path);
                    let finished =
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if let Ok(mut callback) = callback.lock() {
                        (*callback)(finished, path.as_path(), result);
                    }
                }
            });
        }
    });
}

/// 与 Python 版 default_quality 一致：AV1 QSV=34/其余=36；HEVC QSV=24/其余=29。
/// 软件编码器沿用同一编码格式的质量值（libx265 属 HEVC，svt/aom/rav1e 属 AV1）。
pub fn default_quality(encoder: &str, codec: &str) -> i64 {
    let av1 = codec == "av1"
        || encoder.starts_with("av1_")
        || matches!(encoder, "libsvtav1" | "libaom-av1" | "librav1e");
    if av1 {
        if encoder == "av1_qsv" { 34 } else { 36 }
    } else if encoder == "hevc_qsv" {
        24
    } else {
        29
    }
}

/// 按编码器决定输出像素格式：640p 一律 8bit 4:2:0；高清/自定义保留位深，
/// 硬件编码器只用 4:2:0；保留杜比视界时固定 10bit 4:2:0。
fn select_pix_fmt(info: &MediaInfo, mode: Mode, encoder: &str, keep_dv: bool) -> String {
    if keep_dv && info.dovi {
        return "yuv420p10le".to_string();
    }
    if mode == Mode::P640 {
        return if encoder.ends_with("_qsv") { "nv12" } else { "yuv420p" }.to_string();
    }
    let ten_bit = info.bit_depth > 8;
    if encoder.ends_with("_qsv") {
        return if ten_bit { "p010le" } else { "nv12" }.to_string();
    }
    if encoder.ends_with("_nvenc") {
        return if ten_bit { "p010le" } else { "yuv420p" }.to_string();
    }
    let chroma = if info.chroma == 0 { 420 } else { info.chroma };
    let mut value = format!("yuv{chroma}p");
    if ten_bit {
        value.push_str("10le");
    }
    value
}

fn video_args(
    encoder: &str,
    codec_index: i64,
    quality: i64,
    preset: &str,
    pix_fmt: &str,
    emit_pix_fmt: bool,
) -> Vec<String> {
    let quality = quality.clamp(0, 63);
    let preset = preset.to_string();
    let ten_bit = pix_fmt.contains("10");
    let mut args = vec!["-c:v".to_string(), encoder.to_string()];
    if encoder.ends_with("_nvenc") {
        args.extend([
            "-preset".to_string(),
            preset.to_string(),
            "-rc".to_string(),
            "vbr".to_string(),
            "-cq".to_string(),
            quality.to_string(),
            "-b:v".to_string(),
            "0".to_string(),
        ]);
        if codec_index != 1 {
            args.extend([
                "-profile:v".to_string(),
                if ten_bit { "main10" } else { "main" }.to_string(),
            ]);
        }
        if emit_pix_fmt {
            args.extend(["-pix_fmt".to_string(), pix_fmt.to_string()]);
        }
    } else if encoder.ends_with("_qsv") {
        args.extend([
            "-preset".to_string(),
            preset.to_string(),
            "-global_quality".to_string(),
            quality.to_string(),
        ]);
        if codec_index != 1 {
            args.extend([
                "-profile:v".to_string(),
                if ten_bit { "main10" } else { "main" }.to_string(),
            ]);
        }
        args.extend(["-pix_fmt".to_string(), pix_fmt.to_string()]);
    } else if encoder == "libsvtav1" {
        args.extend([
            "-preset".to_string(),
            preset.to_string(),
            "-crf".to_string(),
            quality.to_string(),
            "-pix_fmt".to_string(),
            pix_fmt.to_string(),
        ]);
    } else if encoder == "libaom-av1" {
        args.extend([
            "-cpu-used".to_string(),
            preset.to_string(),
            "-crf".to_string(),
            quality.to_string(),
            "-b:v".to_string(),
            "0".to_string(),
            "-pix_fmt".to_string(),
            pix_fmt.to_string(),
        ]);
    } else if encoder == "librav1e" {
        args.extend([
            "-speed".to_string(),
            preset.to_string(),
            "-qp".to_string(),
            quality.to_string(),
            "-pix_fmt".to_string(),
            pix_fmt.to_string(),
        ]);
    } else {
        args.extend([
            "-preset".to_string(),
            preset.to_string(),
            "-crf".to_string(),
            quality.to_string(),
            "-pix_fmt".to_string(),
            pix_fmt.to_string(),
        ]);
    }
    args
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
    if fsops::path_exists(&target) {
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
            if !fsops::path_exists(&candidate) {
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
    preset: &str,
    dest: &Path,
    subtitle: Option<&Subtitle>,
    keep_dv: bool,
    no_hwaccel: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        if options.show_console { "warning".into() } else { "error".into() },
    ];
    if options.show_console {
        args.push("-stats".into());
    }
    if options.mode == Mode::Remux {
        args.extend(["-i".to_string(), options.source.to_string_lossy().to_string()]);
        args.extend(["-map", "0", "-c", "copy", "-movflags", "+faststart", "-f", "mp4"]
            .iter()
            .map(|item| item.to_string()));
        if info.dovi {
            args.extend(["-strict", "unofficial", "-tag:v", "hvc1"].iter().map(|item| item.to_string()));
        }
        args.push(dest.to_string_lossy().to_string());
        return args;
    }
    let encoder = encoder.unwrap_or("libx265");
    let mut pix_fmt = select_pix_fmt(info, options.mode, encoder, keep_dv);
    // NVENC 链路统一用 NV12：解码加速时 NVDEC 输出就是 nv12，可省一次 CPU 格式拷贝。
    if encoder.ends_with("_nvenc") && pix_fmt == "yuv420p" {
        pix_fmt = "nv12".to_string();
    }
    let mut filters: Vec<String> = Vec::new();
    if let Some(filter) = rotation_filter(info.rotation) {
        filters.push(filter.to_string());
    }
    // NVENC 无 CPU 滤镜时走显存直通（解码帧直接留在显卡里）。
    if encoder.ends_with("_nvenc") && !no_hwaccel {
        args.extend(["-hwaccel", "cuda"].iter().map(|item| item.to_string()));
        if filters.is_empty() {
            args.extend(["-hwaccel_output_format", "cuda"].iter().map(|item| item.to_string()));
        }
    }
    if info.rotation != 0 {
        args.extend(["-display_rotation", "0"].iter().map(|item| item.to_string()));
    }
    args.push("-i".into());
    args.push(options.source.to_string_lossy().to_string());
    args.extend(["-map", "0:v:0"].iter().map(|item| item.to_string()));
    if !info.audio_codecs.is_empty() {
        args.extend(["-map", "0:a?"].iter().map(|item| item.to_string()));
    }
    // 字幕按「旋转 + 缩放之后」的最终画幅排版
    let mut out_width = info.width;
    let mut out_height = info.height;
    if options.mode == Mode::P640 {
        if let Some((width, height)) = target_size(info.width, info.height, 640) {
            filters.push(format!("scale={width}:{height}:flags=bicubic"));
            out_width = width;
            out_height = height;
        }
    }
    if let Some(subtitle) = subtitle {
        filters.push(format!(
            "subtitles=filename={}:force_style='{}'",
            subtitle.name,
            sub_style(out_width, out_height, subtitle.playres)
        ));
    }
    if !filters.is_empty() {
        args.push("-vf".into());
        args.push(filters.join(","));
    }
    // 显存直通时不要再让 ffmpeg 转回内存像素格式。
    let passthrough_gpu = !no_hwaccel && encoder.ends_with("_nvenc") && filters.is_empty();
    let emit_pix_fmt = !passthrough_gpu && (!encoder.ends_with("_nvenc") || pix_fmt.contains("10"));
    args.extend(video_args(encoder, options.codec_index, quality, preset, &pix_fmt, emit_pix_fmt));
    if keep_dv && encoder == "libx265" {
        let vbv = dv_vbv_kbps(out_width, out_height);
        args.extend(
            [
                "-dolbyvision".to_string(),
                "1".to_string(),
                "-x265-params".to_string(),
                format!("hrd=1:vbv-maxrate={vbv}:vbv-bufsize={}", vbv * 2),
            ],
        );
    }
    // 只有真正输出 10bit 时才写 HDR 色彩标签，避免 SDR 被误标。
    if info.hdr && pix_fmt.contains("10") {
        args.extend([
            "-color_primaries".to_string(),
            if info.color_primaries.is_empty() || info.color_primaries == "unknown" {
                "bt2020".to_string()
            } else {
                info.color_primaries.clone()
            },
            "-color_trc".to_string(),
            if info.color_trc.is_empty() || info.color_trc == "unknown" {
                "smpte2084".to_string()
            } else {
                info.color_trc.clone()
            },
            "-colorspace".to_string(),
            if info.color_space.is_empty() || info.color_space == "unknown" {
                "bt2020nc".to_string()
            } else {
                info.color_space.clone()
            },
        ]);
    }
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
        if keep_dv && info.dovi {
            args.extend(["-strict", "unofficial"].iter().map(|item| item.to_string()));
        }
        args.extend(["-tag:v", "hvc1"].iter().map(|item| item.to_string()));
    }
    args.extend(["-movflags", "+faststart", "-f", "mp4"].iter().map(|item| item.to_string()));
    args.push(dest.to_string_lossy().to_string());
    let _ = ffmpeg_path;
    args
}

/// ⑧ 待处理列表使用：判断是否为本页支持的视频文件。
pub fn is_video_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp4" | "mkv" | "mov" | "avi" | "ts" | "flv" | "wmv" | "webm" | "m4v" | "mpg"
            | "mpeg" | "m2ts" | "mts" | "3gp" | "rmvb" | "rm" | "vob" | "f4v"
            | "asf" | "ogv"
    )
}

fn collect_videos(source: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    collect_videos_with_progress(source, recursive, |_| {})
}

/// 与 `collect_videos` 相同，但每访问一个目录项回调累计数，便于界面显示读取进度。
pub fn collect_videos_with_progress(
    source: &Path,
    recursive: bool,
    mut on_progress: impl FnMut(usize),
) -> Result<Vec<PathBuf>, String> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(format!("路径不存在：{}", source.display()));
    }
    let mut scanned = 0usize;
    let mut result = Vec::new();
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            scanned += 1;
            on_progress(scanned);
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
                if is_video_file(&path) {
                    // 过滤自己生成的旧成品（*.crf24.mp4 / *.640p_crf24.mp4），避免重复压制。
                    let stem = path
                        .file_stem()
                        .map(|value| value.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let stripped = strip_quality_suffix(&stem);
                    if stripped != stem {
                        continue;
                    }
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
    run_inner(options, files, false, &HashMap::new(), log, None, None)
}

/// ⑧ 待处理列表：显式给出的视频文件；输出留空时成品写在各自源文件旁边。
pub fn run_explicit(
    options: Options,
    files: &[PathBuf],
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    run_inner(options, files.to_vec(), true, &HashMap::new(), log, None, None)
}

/// 同 `run_explicit`，额外回调每个文件的 ffmpeg 进度。
/// `cached` 是列表页已经探测好的参数，命中时不再重复跑 ffprobe。
pub fn run_explicit_with_progress(
    options: Options,
    files: &[PathBuf],
    cached: &HashMap<PathBuf, MediaInfo>,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(ProgressUpdate),
) -> Result<Summary, String> {
    run_inner(options, files.to_vec(), true, cached, log, Some(progress), None)
}

/// 同 `run_explicit_with_progress`，并支持用户中途停止：
/// 已启动的 ffmpeg 会被杀掉，排队中的文件不再开始；返回的 `Summary.stopped`
/// 记录未完成（含中途被杀）的文件数。
pub fn run_explicit_with_progress_stop(
    options: Options,
    files: &[PathBuf],
    cached: &HashMap<PathBuf, MediaInfo>,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(ProgressUpdate),
    stop: &AtomicBool,
) -> Result<Summary, String> {
    run_inner(options, files.to_vec(), true, cached, log, Some(progress), Some(stop))
}

fn stop_requested(stop: Option<&AtomicBool>) -> bool {
    stop.map(|flag| flag.load(Ordering::SeqCst))
        .unwrap_or(false)
}

fn run_inner(
    options: Options,
    files: Vec<PathBuf>,
    per_file_output: bool,
    cached: &HashMap<PathBuf, MediaInfo>,
    log: &mut impl FnMut(String, u8),
    mut progress: Option<&mut dyn FnMut(ProgressUpdate)>,
    stop: Option<&AtomicBool>,
) -> Result<Summary, String> {
    if files.is_empty() {
        log("未找到可压制的视频文件。".into(), 0);
        return Ok(Summary::default());
    }
    if stop_requested(stop) {
        log("已停止：尚未开始压制。".into(), 1);
        return Ok(Summary {
            stopped: files.len(),
            ..Summary::default()
        });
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
    let libx265_dolby = if options.keep_dv && options.mode != Mode::Remux {
        supports_libx265_dolby(&ffmpeg_path)
    } else {
        false
    };
    // 固定输出目录：显式输出优先；列表模式未指定输出时逐文件写在源文件旁。
    let fixed_out = if !options.output.as_os_str().is_empty() {
        Some(options.output.clone())
    } else if per_file_output {
        None
    } else if options.source.is_file() {
        Some(options.source.parent().unwrap_or(Path::new(".")).to_path_buf())
    } else {
        Some(options.source.clone())
    };
    if let Some(dir) = &fixed_out {
        fs::create_dir_all(dir).map_err(|error| format!("创建输出目录失败：{error}"))?;
    }

    let workers = options.concurrency.clamp(1, 16).min(files.len().max(1));
    let preset = if options.mode == Mode::Remux {
        "-".to_string()
    } else {
        options.preset.clone()
    };
    log(
        format!(
            "模式：{}，编码：{}，编码器：{}，质量：{}，preset：{}，并发：{}，输出：{}",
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
                match options.mode {
                    Mode::Hd => "18".to_string(),
                    Mode::Custom => options.quality.clamp(0, 63).to_string(),
                    _ => default_quality(encoder_name.as_deref().unwrap_or(""), codec_key).to_string(),
                }
            },
            preset,
            workers,
            fixed_out
                .as_ref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "各源文件所在目录".to_string())
        ),
        0,
    );
    if options.keep_dv {
        if libx265_dolby {
            log("杜比视界：检测到支持 -dolbyvision 的 libx265，遇到 DV 片源会强制软件保留 RPU。".into(), 0);
        } else {
            log("杜比视界：当前 ffmpeg 的 libx265 不支持 -dolbyvision，保持硬件/普通编码。".into(), 2);
        }
    }
    if !matches!(options.mode, Mode::P640 | Mode::Remux)
        && encoder_name
            .as_deref()
            .is_some_and(|name| name.ends_with("_nvenc"))
    {
        log(
            "显存直通：NVENC 且无 CPU 滤镜（旋转 / 缩放 / 硬烧字幕）时启用，解码帧留在显存。"
                .into(),
            0,
        );
    }
    if options.move_success || options.move_error || options.move_grown {
        log(
            format!(
                "归档：成功→{}，失败→{}，变大→{}",
                if options.move_success { "success/" } else { "-" },
                if options.move_error { "error/" } else { "-" },
                if options.move_grown { "oversize/" } else { "-" }
            ),
            0,
        );
    }

    let summary = Mutex::new(Summary::default());
    let total = files.len();
    let queue = Mutex::new(VecDeque::from(files));
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel::<WorkerEvent>();
        for _ in 0..workers {
            let sender = sender.clone();
            let queue = &queue;
            let summary = &summary;
            let options = &options;
            let ffmpeg_path = &ffmpeg_path;
            let probe = &probe;
            let cached = cached;
            let fixed_out = fixed_out.as_deref();
            let encoder = encoder_name.as_deref();
            let stop = stop;
            scope.spawn(move || {
                loop {
                    if stop_requested(stop) {
                        break;
                    }
                    let source = {
                        let mut pending = queue.lock().unwrap();
                        if stop_requested(stop) {
                            break;
                        }
                        pending.pop_front()
                    };
                    let Some(source) = source else { break };
                    let path = source.clone();
                    let (outcome, status_text) = process_one(
                        options,
                        ffmpeg_path,
                        probe,
                        cached,
                        fixed_out,
                        encoder,
                        libx265_dolby,
                        source,
                        &sender,
                        stop,
                    );
                    let final_percent = match outcome {
                        JobOutcome::Stopped => 0,
                        _ => 100,
                    };
                    let mut totals = summary.lock().unwrap();
                    match outcome {
                        JobOutcome::Success => totals.ok += 1,
                        JobOutcome::Skipped => totals.skipped += 1,
                        JobOutcome::Failed => totals.failed += 1,
                        JobOutcome::Grown => totals.grown += 1,
                        JobOutcome::Stopped => totals.stopped += 1,
                    }
                    drop(totals);
                    let _ = sender.send(WorkerEvent::Final {
                        path,
                        status: status_text,
                        percent: final_percent,
                    });
                }
            });
        }
        drop(sender);
        // 当前线程直接消费事件，直到所有 worker 结束（sender 全部释放）。
        let mut percents: std::collections::HashMap<PathBuf, u8> = std::collections::HashMap::new();
        let mut completed = 0usize;
        while let Ok(event) = receiver.recv() {
            match event {
                WorkerEvent::Log(message, level) => log(message, level),
                WorkerEvent::Progress {
                    path,
                    percent,
                    speed,
                } => {
                    percents.insert(path.clone(), percent);
                    let overall = if total == 0 {
                        0
                    } else {
                        (percents.values().map(|value| *value as usize).sum::<usize>() / total)
                            .min(100) as u8
                    };
                    let status = if speed.is_empty() {
                        format!("压制中 {percent}%")
                    } else {
                        format!("压制中 {percent}% · {speed}")
                    };
                    if let Some(callback) = progress.as_deref_mut() {
                        callback(ProgressUpdate {
                            path,
                            percent,
                            status,
                            overall,
                            done: completed,
                            total,
                        });
                    }
                }
                WorkerEvent::Final {
                    path,
                    status,
                    percent,
                } => {
                    completed += 1;
                    percents.insert(path.clone(), percent);
                    let overall = if total == 0 {
                        0
                    } else {
                        (percents.values().map(|value| *value as usize).sum::<usize>() / total)
                            .min(100) as u8
                    };
                    if let Some(callback) = progress.as_deref_mut() {
                        callback(ProgressUpdate {
                            path,
                            percent,
                            status,
                            overall,
                            done: completed,
                            total,
                        });
                    }
                }
            }
        }
    });
    let mut totals = summary.into_inner().unwrap();
    // 停止时队列里没来得及开始的文件也算「未处理」，由调用方统一提示。
    let processed = totals.ok + totals.failed + totals.skipped + totals.grown;
    totals.stopped = total.saturating_sub(processed);
    if totals.stopped > 0 {
        log(
            format!(
                "已停止：完成 {} 个（失败 {}，跳过 {}，变大 {}），未处理 {} 个。",
                totals.ok, totals.failed, totals.skipped, totals.grown, totals.stopped
            ),
            1,
        );
    }
    Ok(totals)
}

enum JobOutcome {
    Success,
    Skipped,
    Failed,
    Grown,
    Stopped,
}

#[allow(clippy::too_many_arguments)]
fn process_one(
    options: &Options,
    ffmpeg_path: &Path,
    probe: &Path,
    cached: &HashMap<PathBuf, MediaInfo>,
    fixed_out: Option<&Path>,
    encoder_name: Option<&str>,
    libx265_dolby: bool,
    source: PathBuf,
    sender: &mpsc::Sender<WorkerEvent>,
    stop: Option<&AtomicBool>,
) -> (JobOutcome, String) {
    let log = |message: String, level: u8| {
        let _ = sender.send(WorkerEvent::Log(message, level));
    };
    if stop_requested(stop) {
        return (JobOutcome::Stopped, "已停止".to_string());
    }
    let out_dir = match fixed_out {
        Some(dir) => dir.to_path_buf(),
        None => source.parent().unwrap_or(Path::new(".")).to_path_buf(),
    };
    if let Err(error) = fs::create_dir_all(&out_dir) {
        log(format!("✘ 创建输出目录失败：{error}"), 2);
        return (JobOutcome::Failed, "创建输出目录失败".to_string());
    }
    let label = source.display().to_string();
    let codec_key = if options.codec_index == 1 { "av1" } else { "hevc" };
    let quality = match options.mode {
        Mode::Hd => 18,
        Mode::Custom => options.quality.clamp(0, 63),
        _ => default_quality(encoder_name.unwrap_or(""), codec_key),
    };
    let keep_dv = options.keep_dv
        && libx265_dolby
        && options.codec_index == 0
        && options.mode != Mode::Remux
        && encoder_name.is_some();
    // 与 Python 一致：同名成品不覆盖，自动加 _1/_2 后缀继续压制。
    let wanted = out_dir.join(output_name(&source, quality, options.mode));
    let dest = fsops::unique_path(&wanted);
    if dest != wanted {
        log(
            format!("成品同名，改用 {} 继续压制", dest.file_name().unwrap_or_default().to_string_lossy()),
            0,
        );
    }
    // 列表页已经读过参数就直接复用；没读过（或缓存被清）才现场跑一次 ffprobe。
    let info = cached
        .get(&source)
        .cloned()
        .unwrap_or_else(|| probe_media(probe, &source));
    if options.mode != Mode::Remux && (info.width == 0 || info.height == 0) {
        log(format!("✘ 读不出视频尺寸，跳过　{label}"), 2);
        return (JobOutcome::Failed, "无法读取视频信息".to_string());
    }
    if options.mode == Mode::P640 && info.width > 0 && info.width.max(info.height) <= 640 {
        log(format!("跳过·已 ≤640p　{label}"), 0);
        return (JobOutcome::Skipped, "跳过（已 ≤640p）".to_string());
    }
    if stop_requested(stop) {
        return (JobOutcome::Stopped, "已停止".to_string());
    }
    // 杜比视界只能由 libx265 写回 RPU；其它编码器会丢元数据，此时退回普通编码。
    let use_dv = keep_dv && info.dovi;
    let encoder = if use_dv { Some("libx265") } else { encoder_name };
    if keep_dv && info.dovi && !use_dv {
        log("  片源是杜比视界，但当前编码器无法保留 RPU，按普通 HDR 压制".to_string(), 2);
    }
    if use_dv {
        log("  检测到杜比视界，强制 libx265 写回 DV 元数据（会明显变慢）".to_string(), 0);
    }
    let work = std::env::temp_dir().join(format!(
        "ftenc_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos() as u64)
            .unwrap_or(0)
    ));
    let _ = fs::create_dir_all(&work);
    let subtitle = if options.burn_subtitles && options.mode != Mode::Remux {
        let prepared = prepare_subtitle(ffmpeg_path, &source, &info, &work);
        match &prepared {
            Some(sub) => {
                log(format!("  硬烧字幕：{}", sub.label), 0);
                Some(sub.clone())
            }
            None => {
                log("  未找到可硬烧的字幕（内嵌文字轨 / 同名外挂），已跳过".to_string(), 0);
                None
            }
        }
    } else {
        None
    };
    if stop_requested(stop) {
        let _ = fs::remove_dir_all(&work);
        return (JobOutcome::Stopped, "已停止".to_string());
    }
    let _ = sender.send(WorkerEvent::Progress {
        path: source.clone(),
        percent: 0,
        speed: String::new(),
    });
    let args = build_command(
        ffmpeg_path,
        &Options {
            source: source.clone(),
            ..options.clone()
        },
        &info,
        encoder,
        quality,
        &options.preset,
        &dest,
        subtitle.as_ref(),
        use_dv,
        false,
    );
    log(
        format!("开始：{label} → {}", dest.file_name().unwrap_or_default().to_string_lossy()),
        0,
    );
    let cwd = if subtitle.is_some() { Some(work.as_path()) } else { None };
    let mut report = |percent: Option<u8>, speed: String| {
        let _ = sender.send(WorkerEvent::Progress {
            path: source.clone(),
            percent: percent.unwrap_or(0),
            speed,
        });
    };
    let duration = info.duration.max(0.0);
    let run_result = if options.show_console {
        match stop {
            Some(flag) => ffmpeg::run_console_with_progress_stop(
                ffmpeg_path,
                &args,
                cwd,
                duration,
                flag,
                &mut report,
            ),
            None => ffmpeg::run_console_with_progress(ffmpeg_path, &args, cwd, duration, &mut report),
        }
    } else {
        match stop {
            Some(flag) => ffmpeg::run_with_progress_stop(
                ffmpeg_path,
                &args,
                cwd,
                duration,
                flag,
                &mut report,
            ),
            None => ffmpeg::run_with_progress(ffmpeg_path, &args, cwd, duration, &mut report),
        }
    };
    let (code, text) = match run_result {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_dir_all(&work);
            log(format!("✘ {label}：{error}"), 2);
            archive_error(options, &source, &out_dir, &log);
            return (JobOutcome::Failed, "失败".to_string());
        }
    };
    // 与 Python 版一致：NVENC 显存直通协商失败时，退到纯 CPU 解码重试一次。
    let (code, text) = if code != 0
        && code != -2
        && !options.show_console
        && encoder.is_some_and(|name| name.ends_with("_nvenc"))
    {
        let _ = fs::remove_file(&dest);
        log(format!("  硬件解码/显存直通失败，改用 CPU 解码重试：{label}"), 2);
        let _ = sender.send(WorkerEvent::Progress {
            path: source.clone(),
            percent: 0,
            speed: String::new(),
        });
        let retry_args = build_command(
            ffmpeg_path,
            &Options {
                source: source.clone(),
                ..options.clone()
            },
            &info,
            encoder,
            quality,
            &options.preset,
            &dest,
            subtitle.as_ref(),
            use_dv,
            true,
        );
        let retry_result = match stop {
            Some(flag) => ffmpeg::run_with_progress_stop(
                ffmpeg_path,
                &retry_args,
                cwd,
                duration,
                flag,
                &mut report,
            ),
            None => ffmpeg::run_with_progress(ffmpeg_path, &retry_args, cwd, duration, &mut report),
        };
        match retry_result {
            Ok(result) => result,
            Err(error) => {
                let _ = fs::remove_dir_all(&work);
                log(format!("✘ {label}：{error}"), 2);
                archive_error(options, &source, &out_dir, &log);
                return (JobOutcome::Failed, "失败".to_string());
            }
        }
    } else {
        (code, text)
    };
    let _ = fs::remove_dir_all(&work);
    if code == -2 {
        // 用户停止：ffmpeg 已被杀，删掉写了一半的成品，不算失败也不归档源文件。
        let _ = fs::remove_file(&dest);
        log(format!("已停止：{label}"), 1);
        return (JobOutcome::Stopped, "已停止".to_string());
    }
    if code != 0 || !dest.is_file() {
        let _ = fs::remove_file(&dest);
        let detail = text.lines().last().unwrap_or("未知错误").to_string();
        log(format!("✘ {label}：{detail}"), 2);
        archive_error(options, &source, &out_dir, &log);
        return (JobOutcome::Failed, "失败".to_string());
    }
    let before = fs::metadata(&source).map(|meta| meta.len()).unwrap_or(0);
    let after = fs::metadata(&dest).map(|meta| meta.len()).unwrap_or(0);
    if after > before && before > 0 {
        if options.move_grown {
            let oversize = out_dir.join("oversize");
            let _ = move_into(&dest, &oversize);
            let _ = move_into(&source, &oversize);
            log(
                format!(
                    "变大：{label}（{} → {}），源文件与成品已移入 oversize/",
                    human_size(before),
                    human_size(after)
                ),
                2,
            );
        } else {
            log(
                format!(
                    "变大：{label}（{} → {}），保留源文件与成品",
                    human_size(before),
                    human_size(after)
                ),
                2,
            );
        }
        let grew = if before > 0 {
            (after as f64 / before as f64 - 1.0) * 100.0
        } else {
            0.0
        };
        return (JobOutcome::Grown, format!("变大 ↑{grew:.0}%"));
    }
    let ratio = if before > 0 {
        (1.0 - after as f64 / before as f64) * 100.0
    } else {
        0.0
    };
    let saved = before.saturating_sub(after);
    log(
        format!(
            "✔ {label} → {}（{} → {}，省 {ratio:.1}%）",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            human_size(before),
            human_size(after)
        ),
        0,
    );
    if options.move_success {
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
    (JobOutcome::Success, format!("完成 ✓ 省 {ratio:.0}% · -{}", human_size(saved)))
}

fn archive_error(
    options: &Options,
    source: &Path,
    out_dir: &Path,
    log: &impl Fn(String, u8),
) {
    if !options.move_error {
        return;
    }
    // Python 版规则：error/ 里压成功则升级到 error/success，避免重复套目录。
    let already_archived = source
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().eq_ignore_ascii_case("error"))
        .unwrap_or(false);
    let target_dir = if already_archived {
        out_dir.join("error").join("success")
    } else {
        out_dir.join("error")
    };
    if let Ok(path) = move_into(source, &target_dir) {
        log(
            format!("  失败源文件已移到 {}", path.display()),
            0,
        );
    }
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

    /// ⑧ 列表与压制共用同一次 ffprobe JSON，用一段完整样本锁住字段映射。
    fn sample_probe_json() -> serde_json::Value {
        serde_json::json!({
            "streams": [
                {
                    "index": 0,
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "pix_fmt": "yuv420p10le",
                    "avg_frame_rate": "30000/1001",
                    "r_frame_rate": "30000/1001",
                    "color_primaries": "bt2020",
                    "color_transfer": "smpte2084",
                    "color_space": "bt2020nc",
                    "side_data_list": [
                        {"side_data_type": "DOVI configuration record"},
                        {"side_data_type": "Display Matrix", "rotation": -90.0}
                    ]
                },
                {"index": 1, "codec_type": "audio", "codec_name": "eac3", "channels": 6},
                {
                    "index": 2,
                    "codec_type": "subtitle",
                    "codec_name": "subrip",
                    "tags": {"language": "chi"},
                    "disposition": {"default": 1, "forced": 0}
                }
            ],
            "format": {"duration": "120.500000"}
        })
    }

    #[test]
    fn parses_media_info_from_probe_json() {
        let info = parse_media_info(&sample_probe_json());
        assert_eq!(info.width, 3840);
        assert_eq!(info.height, 2160);
        assert_eq!(info.duration, 120.5);
        assert_eq!(info.rotation, -90);
        assert!(info.dovi);
        assert_eq!(info.bit_depth, 10);
        assert_eq!(info.chroma, 420);
        assert!(info.hdr);
        assert_eq!(info.color_primaries, "bt2020");
        assert_eq!(info.color_trc, "smpte2084");
        assert_eq!(info.audio_codecs, vec!["eac3".to_string()]);
        assert_eq!(info.subs.len(), 1);
        assert_eq!(info.subs[0].codec, "subrip");
        assert_eq!(info.subs[0].lang, "chi");
        assert!(info.subs[0].default);
        assert!(!info.subs[0].forced);
    }

    #[test]
    fn parses_video_meta_from_probe_json() {
        let meta =
            parse_video_meta(&sample_probe_json(), Path::new("no_such_file.mp4")).unwrap();
        assert_eq!(meta.resolution, "3840x2160");
        assert_eq!(meta.fps_text, "30");
        assert_eq!(meta.codec_text, "hevc 10bit 420");
        assert_eq!(meta.duration_text, "2:01");
        assert_eq!(meta.subtitle_text, "1条 chi");
    }

    #[test]
    fn normalizes_rotation_angles() {
        let stream = |value: f64| serde_json::json!({"side_data_list": [{"rotation": value}]});
        assert_eq!(ffmpeg::stream_rotation(&stream(270.0)), -90);
        assert_eq!(ffmpeg::stream_rotation(&stream(-270.0)), 90);
        assert_eq!(ffmpeg::stream_rotation(&stream(90.0)), 90);
        assert_eq!(ffmpeg::stream_rotation(&stream(180.0)), 180);
        assert_eq!(ffmpeg::stream_rotation(&stream(0.0)), 0);
    }

    #[test]
    #[ignore]
    fn bench_probe_speed() {
        use std::time::Instant;
        let list = std::env::var("FT_PROBE_BENCH").unwrap_or_default();
        let paths: Vec<PathBuf> = list
            .split(';')
            .filter(|item| !item.is_empty())
            .map(PathBuf::from)
            .collect();
        if paths.is_empty() {
            println!("FT_PROBE_BENCH 为空，跳过基准");
            return;
        }
        let Some((_, Some(probe))) = ffmpeg::locate() else {
            println!("未找到 ffprobe，跳过基准");
            return;
        };
        let start = Instant::now();
        for path in &paths {
            let result = probe_video_full(&probe, path);
            let name = path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            match result {
                Some(probed) => println!(
                    "{name}: {} | {} | {} | {}fps | dur={:.2} | dovi={} | audio={:?} | subs={}",
                    probed.meta.resolution,
                    probed.meta.codec_text,
                    probed.meta.subtitle_text,
                    probed.meta.fps_text,
                    probed.info.duration,
                    probed.info.dovi,
                    probed.info.audio_codecs,
                    probed.info.subs.len()
                ),
                None => println!("{name}: 读取失败"),
            }
        }
        let serial = start.elapsed();
        let start = Instant::now();
        probe_videos_parallel(&probe, &paths, 4, |_, _, _| {});
        let parallel = start.elapsed();
        let count = paths.len() as f64;
        println!(
            "串行 {:.0} 个：{:.0}ms（{:.1}ms/个）",
            count,
            serial.as_secs_f64() * 1000.0,
            serial.as_secs_f64() * 1000.0 / count
        );
        println!(
            "4 线程 {:.0} 个：{:.0}ms（{:.1}ms/个）",
            count,
            parallel.as_secs_f64() * 1000.0,
            parallel.as_secs_f64() * 1000.0 / count
        );
    }

    #[test]
    fn picks_chinese_subtitle_first() {
        let track = |codec: &str, lang: &str, title: &str, forced: bool, default: bool| SubTrack {
            index: 0,
            codec: codec.into(),
            lang: lang.into(),
            title: title.into(),
            forced,
            default,
        };
        let subs = vec![
            track("subrip", "eng", "", false, true),
            track("subrip", "chi", "", false, false),
            track("subrip", "chi", "", true, false),
        ];
        assert_eq!(pick_subtitle(&subs).map(|item| item.lang.as_str()), Some("chi"));
        // 位图字幕不能硬烧，直接忽略
        let bitmap = vec![track("hdmv_pgs_subtitle", "chi", "", false, true)];
        assert!(pick_subtitle(&bitmap).is_none());
        // 全是 forced 时退回第一条
        let forced = vec![
            track("ass", "eng", "", true, false),
            track("ass", "chi", "", true, false),
        ];
        assert_eq!(pick_subtitle(&forced).map(|item| item.forced), Some(true));
    }

    #[test]
    fn av1_software_preset_uses_actual_svt_range() {
        // AV1 硬件不可用时，界面直接给 libsvtav1 的 0…13，不做任何名称映射。
        let values = preset_values(Some("libsvtav1"));
        assert_eq!(values.len(), 14);
        assert_eq!(values.first().map(String::as_str), Some("0"));
        assert_eq!(values.last().map(String::as_str), Some("13"));
        assert_eq!(default_preset(Some("libsvtav1"), 1), "8");
        // NVENC 只接受 p1…p7，界面也只给这 7 个。
        assert_eq!(
            preset_values(Some("av1_nvenc")).join(","),
            "p1,p2,p3,p4,p5,p6,p7"
        );
    }

    #[test]
    fn high_quality_mode_defaults_to_hevc_p4_on_nvenc() {
        // 高清模式走编码器默认 preset：NVENC HEVC 即 p4，其它编码器按各自体系映射。
        assert_eq!(default_preset(Some("hevc_nvenc"), 0), "p4");
        assert_eq!(default_preset(Some("hevc_qsv"), 0), "medium");
        assert_eq!(default_preset(Some("libx265"), 0), "medium");
        assert_eq!(default_preset(Some("av1_nvenc"), 1), "p1");
    }

    #[test]
    fn stop_before_start_marks_every_file_unprocessed() {
        let stop = AtomicBool::new(true);
        let files = vec![
            PathBuf::from("D:/x/a.mp4"),
            PathBuf::from("D:/x/b.mp4"),
        ];
        let options = Options {
            source: files[0].clone(),
            output: PathBuf::new(),
            mode: Mode::Hd,
            codec_index: 0,
            quality: 18,
            preset: "p4".into(),
            concurrency: 2,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: true,
            burn_subtitles: false,
            show_console: false,
        };
        let mut lines = Vec::new();
        let mut updates = Vec::new();
        let summary = run_explicit_with_progress_stop(
            options,
            &files,
            &HashMap::new(),
            &mut |message, _| lines.push(message),
            &mut |update| updates.push(update),
            &stop,
        )
        .unwrap();
        assert_eq!(summary.stopped, 2);
        assert!(updates.is_empty());
        assert!(lines.iter().any(|line| line.contains("尚未开始")));
    }

    #[test]
    fn stopping_mid_encode_removes_partial_output() {
        let Some((ffmpeg, _)) = ffmpeg::locate() else { return; };
        let has_libx265 = ffmpeg::run(
            &ffmpeg,
            &["-hide_banner".into(), "-encoders".into()],
        )
        .map(|(_, text)| {
            text.lines().any(|line| {
                line.split_whitespace().nth(1) == Some("libx265")
            })
        })
        .unwrap_or(false);
        if !has_libx265 {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "ft-encode-stop-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&root);
        let source = root.join("long.mp4");
        let args: Vec<String> = [
            "-hide_banner",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=30",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
        ]
        .iter()
        .map(|item| item.to_string())
        .chain([source.to_string_lossy().to_string()])
        .collect();
        if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let out = root.join("out");
        let options = Options {
            source: source.clone(),
            output: out.clone(),
            mode: Mode::Hd,
            codec_index: 0,
            quality: 18,
            preset: "medium".into(),
            concurrency: 1,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: true,
            burn_subtitles: false,
            show_console: false,
        };
        let mut info = MediaInfo::default();
        info.width = 640;
        info.height = 360;
        info.duration = 30.0;
        let cached = HashMap::from([(source.clone(), info)]);
        let stop = AtomicBool::new(false);
        let (sender, _receiver) = mpsc::channel::<WorkerEvent>();
        let outcome = std::thread::scope(|scope| {
            let flag = &stop;
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                flag.store(true, Ordering::SeqCst);
            });
            process_one(
                &options,
                &ffmpeg,
                Path::new("ffprobe"),
                &cached,
                Some(out.as_path()),
                Some("libx265"),
                false,
                source.clone(),
                &sender,
                Some(&stop),
            )
            .0
        });
        assert!(matches!(outcome, JobOutcome::Stopped));
        assert!(!out.join("long.crf18.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_pixel_format() {
        assert_eq!(parse_pix_fmt("yuv420p10le"), (420, 10));
        assert_eq!(parse_pix_fmt("yuv422p"), (422, 8));
        assert_eq!(parse_pix_fmt("nv12"), (420, 8));
        assert_eq!(parse_pix_fmt("p010le"), (420, 10));
        assert_eq!(parse_pix_fmt("yuv444p12le"), (444, 12));
    }

    #[test]
    fn finds_same_name_external_subtitle() {
        let dir = std::env::temp_dir().join(format!(
            "ft-sub-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("a.mp4"), b"x").unwrap();
        fs::write(dir.join("a.srt"), b"s").unwrap();
        fs::write(dir.join("b.srt"), b"s").unwrap();
        let found = find_external_subtitle(&dir.join("a.mp4")).unwrap();
        assert_eq!(found.file_name().unwrap(), "a.srt");
        // 语言后缀优先
        fs::write(dir.join("a.zh.srt"), b"s").unwrap();
        let found = find_external_subtitle(&dir.join("a.mp4")).unwrap();
        assert_eq!(found.file_name().unwrap(), "a.zh.srt");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn builds_remux_command_with_copy() {
        let options = Options {
            source: PathBuf::from("D:/x/a.mkv"),
            output: PathBuf::new(),
            mode: Mode::Remux,
            codec_index: 0,
            quality: 0,
            preset: "medium".into(),
            concurrency: 4,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: false,
            burn_subtitles: false,
            show_console: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &MediaInfo::default(),
            None,
            0,
            "medium",
            Path::new("D:/x/a.mp4"),
            None,
            false,
            false,
        );
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-c" && pair[1] == "copy"));
        assert!(!args.contains(&"-c:v".to_string()));
    }
    #[test]
    fn nvenc_uses_gpu_decode_and_preset() {
        let mut info = MediaInfo::default();
        info.width = 1920;
        info.height = 1080;
        info.bit_depth = 8;
        info.chroma = 420;
        let options = Options {
            source: PathBuf::from("D:/x/a.mkv"),
            output: PathBuf::new(),
            mode: Mode::Custom,
            codec_index: 0,
            quality: 24,
            preset: "p4".into(),
            concurrency: 4,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: false,
            burn_subtitles: false,
            show_console: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &info,
            Some("hevc_nvenc"),
            24,
            "p4",
            Path::new("D:/x/a.mp4"),
            None,
            false,
            false,
        );
        assert!(args.windows(2).any(|pair| pair[0] == "-hwaccel" && pair[1] == "cuda"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-hwaccel_output_format" && pair[1] == "cuda"));
        assert!(args.windows(2).any(|pair| pair[0] == "-preset" && pair[1] == "p4"));
        assert!(args.windows(2).any(|pair| pair[0] == "-cq" && pair[1] == "24"));
        // 显存直通时不再设置 -pix_fmt，交给 CUDA 帧。
        assert!(!args.contains(&"-pix_fmt".to_string()));
    }

    #[test]
    fn software_av1_passes_selected_numeric_preset() {
        let mut info = MediaInfo::default();
        info.width = 640;
        info.height = 480;
        info.bit_depth = 8;
        info.chroma = 420;
        let options = Options {
            source: PathBuf::from("D:/x/a.mkv"),
            output: PathBuf::new(),
            mode: Mode::Custom,
            codec_index: 0,
            quality: 30,
            preset: "13".into(),
            concurrency: 4,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: false,
            burn_subtitles: false,
            show_console: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &info,
            Some("libsvtav1"),
            30,
            "13",
            Path::new("D:/x/a.mp4"),
            None,
            false,
            false,
        );
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-preset" && pair[1] == "13"));
        assert!(!args.windows(2).any(|pair| pair[0] == "-preset" && pair[1] == "p1"));
    }

    #[test]
    fn qsv_keeps_10bit_p010_and_preset() {
        let mut info = MediaInfo::default();
        info.width = 1920;
        info.height = 1080;
        info.bit_depth = 10;
        info.chroma = 420;
        let options = Options {
            source: PathBuf::from("D:/x/a.mkv"),
            output: PathBuf::new(),
            mode: Mode::Custom,
            codec_index: 1,
            quality: 34,
            preset: "fast".into(),
            concurrency: 2,
            keep_dv: false,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: false,
            burn_subtitles: false,
            show_console: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &info,
            Some("av1_qsv"),
            34,
            "fast",
            Path::new("D:/x/a.mp4"),
            None,
            false,
            false,
        );
        assert!(args.windows(2).any(|pair| pair[0] == "-preset" && pair[1] == "fast"));
        assert!(args.windows(2).any(|pair| pair[0] == "-pix_fmt" && pair[1] == "p010le"));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-global_quality" && pair[1] == "34"));
    }

    #[test]
    fn dolby_vision_keeps_rpu_with_libx265() {
        let mut info = MediaInfo::default();
        info.width = 3840;
        info.height = 2160;
        info.bit_depth = 10;
        info.chroma = 420;
        info.dovi = true;
        let options = Options {
            source: PathBuf::from("D:/x/dv.mkv"),
            output: PathBuf::new(),
            mode: Mode::Hd,
            codec_index: 0,
            quality: 18,
            preset: "medium".into(),
            concurrency: 1,
            keep_dv: true,
            move_success: false,
            move_error: false,
            move_grown: false,
            recursive: false,
            burn_subtitles: false,
            show_console: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &info,
            Some("libx265"),
            18,
            "medium",
            Path::new("D:/x/dv.mp4"),
            None,
            true,
            false,
        );
        assert!(args.contains(&"-dolbyvision".to_string()));
        assert!(args.windows(2).any(|pair| pair[0] == "-pix_fmt" && pair[1] == "yuv420p10le"));
        assert!(args.windows(2).any(|pair| pair[0] == "-strict" && pair[1] == "unofficial"));
        assert!(args.windows(2).any(|pair| pair[0] == "-tag:v" && pair[1] == "hvc1"));
        assert!(args.iter().any(|arg| arg.contains("dolbyvision")) || args.iter().any(|arg| arg == "-dolbyvision"));
    }

    #[test]
    fn explicit_batch_reencodes_with_concurrency() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "ft-encode-batch-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&root);
        let mut clips = Vec::new();
        for index in 0..2 {
            let sample = root.join(format!("clip{index}.mkv"));
            let args: Vec<String> = [
                "-hide_banner", "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440",
                "-t", "0.4", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
            ]
            .iter()
            .map(|item| item.to_string())
            .chain([sample.to_string_lossy().to_string()])
            .collect();
            if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
                let _ = fs::remove_dir_all(&root);
                return;
            }
            clips.push(sample);
        }
        let out = root.join("out");
        let mut lines = Vec::new();
        let summary = run_explicit(
            Options {
                source: clips[0].clone(),
                output: out.clone(),
                mode: Mode::Custom,
                codec_index: 0,
                quality: 30,
                preset: "medium".into(),
                concurrency: 2,
                keep_dv: false,
                move_success: false,
                move_error: false,
                move_grown: false,
                recursive: false,
                burn_subtitles: false,
                show_console: false,
            },
            &clips,
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        assert_eq!(summary.ok + summary.grown, 2, "lines: {lines:?}");
        assert!(!lines.iter().any(|line| line.contains("✘")), "lines: {lines:?}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_files_move_into_error_when_enabled() {
        let Some((_ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-encode-error-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        let bad = dir.join("bad.mp4");
        fs::write(&bad, b"not a video").unwrap();
        let mut lines = Vec::new();
        let summary = run_explicit(
            Options {
                source: bad.clone(),
                output: dir.join("out"),
                mode: Mode::Remux,
                codec_index: 0,
                quality: 0,
                preset: "medium".into(),
                concurrency: 2,
                keep_dv: false,
                move_success: false,
                move_error: true,
                move_grown: false,
                recursive: false,
                burn_subtitles: false,
                show_console: false,
            },
            &[bad.clone()],
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        assert_eq!(summary.failed, 1, "lines: {lines:?}");
        assert!(!bad.exists(), "source should be moved, lines: {lines:?}");
        assert!(dir.join("out").join("error").join("bad.mp4").is_file(), "lines: {lines:?}");
        let _ = fs::remove_dir_all(dir);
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
                preset: "medium".into(),
                concurrency: 4,
                keep_dv: false,
                move_success: false,
                move_error: false,
                move_grown: false,
                recursive: false,
                burn_subtitles: false,
                show_console: false,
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

    #[test]
    fn explicit_files_write_beside_each_source() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "ft-encode-explicit-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir1 = root.join("one");
        let dir2 = root.join("two");
        let _ = fs::create_dir_all(&dir1);
        let _ = fs::create_dir_all(&dir2);
        let mut clips = Vec::new();
        for dir in [&dir1, &dir2] {
            let sample = dir.join("clip.mkv");
            let args: Vec<String> = [
                "-hide_banner", "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440",
                "-t", "0.4", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
            ]
            .iter()
            .map(|item| item.to_string())
            .chain([sample.to_string_lossy().to_string()])
            .collect();
            if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
                let _ = fs::remove_dir_all(&root);
                return;
            }
            clips.push(sample);
        }
        let mut lines = Vec::new();
        let summary = run_explicit(
            Options {
                source: dir1.clone(),
                output: PathBuf::new(),
                mode: Mode::Remux,
                codec_index: 0,
                quality: 0,
                preset: "medium".into(),
                concurrency: 4,
                keep_dv: false,
                move_success: false,
                move_error: false,
                move_grown: false,
                recursive: false,
                burn_subtitles: false,
                show_console: false,
            },
            &clips,
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        assert_eq!(summary.ok + summary.grown, 2, "lines: {lines:?}");
        for dir in [&dir1, &dir2] {
            assert!(
                dir.join("clip.mp4").is_file() || dir.join("oversize").join("clip.mp4").is_file(),
                "{} missing output, lines: {lines:?}",
                dir.display()
            );
        }
        assert!(lines.iter().any(|line| line.contains("各源文件所在目录")));
        let _ = fs::remove_dir_all(root);
    }

}
