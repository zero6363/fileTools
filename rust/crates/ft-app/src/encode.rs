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
    /// 硬烧字幕（内嵌文字轨优先，没有再用同名外挂字幕）
    pub burn_subtitles: bool,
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
    subs: Vec<SubTrack>,
    /// 杜比视界（DOVI configuration record）
    dovi: bool,
    /// 位深（8 / 10 …）与色度（420 / 422 / 444）
    bit_depth: u32,
    chroma: u32,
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

fn probe_subtitles(probe: &Path, path: &Path) -> Vec<SubTrack> {
    let args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "s",
        "-show_entries",
        "stream=index,codec_name:stream_tags=language,title:stream_disposition=forced,default",
        "-of",
        "json",
    ]
    .iter()
    .map(|value| value.to_string())
    .chain([path.to_string_lossy().to_string()])
    .collect();
    let Ok((0, text)) = ffmpeg::run(probe, &args) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    value
        .get("streams")
        .and_then(|streams| streams.as_array())
        .map(|streams| {
            streams
                .iter()
                .map(|stream| SubTrack {
                    index: stream
                        .get("index")
                        .and_then(|value| value.as_i64())
                        .unwrap_or(0),
                    codec: stream
                        .get("codec_name")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                    lang: json_track_text(stream, "tags", "language").to_lowercase(),
                    title: json_track_text(stream, "tags", "title"),
                    forced: json_track_bool(stream, "disposition", "forced"),
                    default: json_track_bool(stream, "disposition", "default"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn probe_dovi(probe: &Path, path: &Path) -> bool {
    let args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream_side_data=side_data_type",
        "-of",
        "json",
    ]
    .iter()
    .map(|value| value.to_string())
    .chain([path.to_string_lossy().to_string()])
    .collect();
    match ffmpeg::run(probe, &args) {
        Ok((0, text)) => text.to_uppercase().contains("DOVI"),
        _ => false,
    }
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
    info.subs = probe_subtitles(probe, path);
    info.dovi = probe_dovi(probe, path);
    if let Some(text) = ffmpeg::probe_fields(probe, path, "stream=pix_fmt", Some("v:0")) {
        if let Some(value) = ffmpeg::field_value(&text, "pix_fmt") {
            let (chroma, depth) = parse_pix_fmt(&value);
            info.chroma = chroma;
            info.bit_depth = depth;
        }
    }
    info
}

/// 与 Python 版 default_quality 一致：AV1 QSV=34/其余=36；HEVC QSV=24/其余=29。
/// 软件编码器沿用同一编码格式的质量值（libx265 属 HEVC，svt/aom/rav1e 属 AV1）。
fn default_quality(encoder: &str, codec: &str) -> i64 {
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
    dest: &Path,
    subtitle: Option<&Subtitle>,
    keep_dv: bool,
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
    args.extend(video_args(encoder, quality));
    if keep_dv && encoder == "libx265" {
        let vbv = dv_vbv_kbps(out_width, out_height);
        args.extend(
            [
                "-pix_fmt".to_string(),
                "yuv420p10le".to_string(),
                "-dolbyvision".to_string(),
                "1".to_string(),
                "-x265-params".to_string(),
                format!("hrd=1:vbv-maxrate={vbv}:vbv-bufsize={}", vbv * 2),
            ],
        );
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
                        | "mpeg" | "m2ts" | "mts" | "3gp" | "rmvb" | "rm" | "vob" | "f4v"
                        | "asf" | "ogv"
                ) {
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

    let mut summary = Summary::default();
    for source in files {
        let label = source
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        // 与 Python 一致：同名成品不覆盖，自动加 _1/_2 后缀继续压制。
        let wanted = out_dir.join(output_name(&source, quality, options.mode));
        let dest = fsops::unique_path(&wanted);
        if dest != wanted {
            log(format!("成品同名，改用 {} 继续压制", dest.file_name().unwrap_or_default().to_string_lossy()), 0);
        }
        let info = probe_media(&probe, &source);
        if options.mode != Mode::Remux && (info.width == 0 || info.height == 0) {
            summary.failed += 1;
            log(format!("✘ 读不出视频尺寸，跳过　{label}"), 2);
            continue;
        }
        // 与 Python 一致：640p 模式下最长边已 ≤640 的直接跳过，不做无谓重编码。
        if options.mode == Mode::P640 && info.width > 0 && info.width.max(info.height) <= 640 {
            summary.skipped += 1;
            log(format!("跳过·已 ≤640p　{label}"), 0);
            continue;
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
            let prepared = prepare_subtitle(&ffmpeg_path, &source, &info, &work);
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
        let keep_dv = info.dovi && encoder_name.as_deref() == Some("libx265");
        if keep_dv {
            log("  检测到杜比视界，写回 DV 元数据（libx265 -dolbyvision 1）".to_string(), 0);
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
            subtitle.as_ref(),
            keep_dv,
        );
        log(
            format!("开始：{label} → {}", dest.file_name().unwrap_or_default().to_string_lossy()),
            0,
        );
        let cwd = if subtitle.is_some() { Some(work.as_path()) } else { None };
        let (code, text) = match ffmpeg::run_in(&ffmpeg_path, &args, cwd) {
            Ok(result) => result,
            Err(error) => {
                let _ = fs::remove_dir_all(&work);
                summary.failed += 1;
                log(format!("✘ {label}：{error}"), 2);
                continue;
            }
        };
        let _ = fs::remove_dir_all(&work);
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
            archive_source: false,
            recursive: false,
            burn_subtitles: false,
        };
        let args = build_command(
            Path::new("ffmpeg.exe"),
            &options,
            &MediaInfo::default(),
            None,
            0,
            Path::new("D:/x/a.mp4"),
            None,
            false,
        );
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
                burn_subtitles: false,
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
