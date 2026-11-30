//! ⑨ 视频合并：FFmpeg concat demuxer + `-c copy`，不转码。
//!
//! 行为与 Python 版一致的地方：
//! - 按文件名自然排序；
//! - 按「硬参数签名」分组：编码/分辨率/像素格式/profile/帧率/像素比/旋转/音轨结构
//!   完全相同的文件进同一组，同参数文件即使被别的文件隔开也能拼到一起；
//! - 单文件组默认不输出（可勾选「单文件组也单独输出」）；
//! - 输出名 `<首个文件名>_合并<suffix>`，同名自动加序号；
//! - 超过 5 分钟的片段标记 `too_long`，仍留在列表里但不参与合并。
//!
//! 与 Python 一样分两步：`plan()` 先分组（可逐组 / 逐片段勾选），
//! `execute()` 再按勾选结果拼接。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ffmpeg;
use crate::fsops;

#[derive(Debug, Clone)]
pub struct Options {
    pub source: PathBuf,
    /// 输出目录；空 = 源目录
    pub output: PathBuf,
    pub recursive: bool,
    /// 合并完成后把源文件移到「已合并」子目录
    pub move_sources: bool,
    /// 只列出分组，不执行
    pub dry_run: bool,
    /// 跳过 5 分钟以上的片段（v2.12 新增，默认开启）
    pub skip_long: bool,
    /// 单文件组也单独输出（Python 默认关；关时单文件组不产出）
    pub single_default: bool,
    /// 添加书签（章节），标题 = 源文件名（仅 mp4 / mkv 支持）
    pub bookmarks: bool,
    /// 自定义「合并后移动源视频到」目录；None = 各自所在目录\已合并
    pub move_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub groups: usize,
    pub merged: usize,
    pub failed: usize,
    pub singles: usize,
    /// 因超过 5 分钟被剔除的片段数
    pub skipped_long: usize,
    /// 因「单文件组不单独输出」而跳过的组数
    pub skipped_single: usize,
    /// 移动成功的源文件数 / 移动失败数
    pub moved: usize,
    pub move_failed: usize,
    /// 走了「重整后重试」的组数
    pub retried: usize,
}

/// Python v2.12：超过这个时长的片段默认不参与合并。
pub const LONG_VIDEO_SEC: f64 = 300.0;

/// v2.12：严格大于 5 分钟才算超长，正好 5:00 的片段仍然参与合并。
fn exceeds_long_limit(duration: f64) -> bool {
    duration > LONG_VIDEO_SEC
}

/// 列表里显示的时长：`m:ss` / `h:mm:ss`
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "—".to_string();
    }
    let total = seconds.round() as u64;
    let (hours, minutes, secs) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// 列表里显示的大小
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct Signature {
    codec: String,
    width: u32,
    height: u32,
    pix_fmt: String,
    profile: String,
    frame_rate: String,
    sar: String,
    rotation: i64,
    audio: Vec<(String, String)>,
}

/// 组标识：既是分桶键的文本形式，也是跨次重建时恢复用户勾选的 key。
fn signature_key(sig: &Signature) -> String {
    let audio = sig
        .audio
        .iter()
        .map(|(codec, channels)| format!("{codec}/{channels}"))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{}|{}x{}|{}|{}|{}|{}|{}|{}",
        sig.codec, sig.width, sig.height, sig.pix_fmt, sig.profile, sig.frame_rate, sig.sar,
        sig.rotation, audio
    )
}

fn signature_label(sig: &Signature) -> String {
    let audio = if sig.audio.is_empty() {
        "无音轨".to_string()
    } else {
        let codecs: Vec<&str> = sig.audio.iter().map(|(codec, _)| codec.as_str()).collect();
        format!("{} 条音轨 · {}", sig.audio.len(), codecs.join("/"))
    };
    format!(
        "{}×{} · {} · {}fps · {}",
        sig.width, sig.height, sig.codec, sig.frame_rate, audio
    )
}

#[derive(Debug, Clone)]
struct Item {
    path: PathBuf,
    signature: Signature,
    duration: f64,
    size: u64,
}

fn probe_item(probe: &Path, path: &Path) -> Option<Item> {
    let text = ffmpeg::probe_fields(
        probe,
        path,
        "stream=codec_name,width,height,pix_fmt,profile,r_frame_rate,sample_aspect_ratio:stream_tags=rotate",
        Some("v:0"),
    )?;
    let codec = ffmpeg::field_value(&text, "codec_name").unwrap_or_default();
    if codec.is_empty() {
        return None;
    }
    let number = |key: &str| {
        ffmpeg::field_value(&text, key)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let rotation = ffmpeg::field_value(&text, "rotate")
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| value.round() as i64)
        .unwrap_or(0);
    let audio = ffmpeg::probe_audio_tracks(probe, path)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let duration = ffmpeg::probe_fields(probe, path, "format=duration", None)
        .and_then(|text| ffmpeg::field_value(&text, "duration"))
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0);
    let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    Some(Item {
        path: path.to_path_buf(),
        signature: Signature {
            codec,
            width: number("width"),
            height: number("height"),
            pix_fmt: ffmpeg::field_value(&text, "pix_fmt").unwrap_or_default(),
            profile: ffmpeg::field_value(&text, "profile").unwrap_or_default(),
            frame_rate: ffmpeg::field_value(&text, "r_frame_rate").unwrap_or_default(),
            sar: ffmpeg::field_value(&text, "sample_aspect_ratio").unwrap_or_default(),
            rotation,
            audio,
        },
        duration,
        size,
    })
}

fn collect_videos(source: &Path, recursive: bool) -> Result<Vec<PathBuf>, String> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(format!("路径不存在：{}", source.display()));
    }
    let mut files = Vec::new();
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
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if recursive && name != "已合并" && name != "success" {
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
                    files.push(path);
                }
            }
        }
    }
    files.sort_by(|a, b| crate::fsops::natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    Ok(files)
}

// ============================================================
// 分组计划（供 UI 逐组勾选）
// ============================================================

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub path: PathBuf,
    pub duration: f64,
    pub size: u64,
    /// 超过 5 分钟且当前勾选了「跳过 5 分钟以上视频」
    pub too_long: bool,
    /// 是否参与合并
    pub include: bool,
}

#[derive(Debug, Clone)]
pub struct PlanGroup {
    pub key: String,
    pub label: String,
    /// 组是否勾选（勾选且组内有参与片段才会输出）
    pub merge: bool,
    pub items: Vec<PlanItem>,
    sig: Signature,
}

impl PlanGroup {
    /// 该组实际要拼接的片段
    pub fn included(&self) -> Vec<&PlanItem> {
        self.items.iter().filter(|item| item.include).collect()
    }

    pub fn included_count(&self) -> usize {
        self.items.iter().filter(|item| item.include).count()
    }

    pub fn runnable(&self) -> bool {
        self.merge && self.included_count() > 0
    }
}

#[derive(Debug, Default, Clone)]
pub struct Plan {
    pub groups: Vec<PlanGroup>,
    /// 读不到视频参数的文件数
    pub unreadable: usize,
    /// 超过 5 分钟被剔除的片段数
    pub skipped_long: usize,
}

impl Plan {
    pub fn runnable_groups(&self) -> usize {
        self.groups.iter().filter(|group| group.runnable()).count()
    }

    pub fn total_items(&self) -> usize {
        self.groups.iter().map(|group| group.items.len()).sum()
    }

    /// 点击组行：整组开 / 关。关掉时组内片段全部取消参与。
    pub fn toggle_group(&mut self, index: usize) -> bool {
        let Some(group) = self.groups.get_mut(index) else {
            return false;
        };
        if group.items.iter().all(|item| item.too_long) {
            return false;
        }
        group.merge = !group.merge;
        if group.merge {
            for item in group.items.iter_mut() {
                item.include = !item.too_long;
            }
        } else {
            for item in group.items.iter_mut() {
                item.include = false;
            }
        }
        true
    }

    /// 点击片段行：切换参与状态；单片段组同步切换整组勾选。
    pub fn toggle_item(&mut self, group_index: usize, item_index: usize) -> bool {
        let Some(group) = self.groups.get_mut(group_index) else {
            return false;
        };
        let single = group.items.len() == 1;
        let Some(item) = group.items.get_mut(item_index) else {
            return false;
        };
        if item.too_long {
            return false;
        }
        if single {
            let want = !group.merge;
            group.merge = want;
            group.items[0].include = want;
            return true;
        }
        item.include = !item.include;
        let any = group.items.iter().any(|entry| entry.include);
        if any {
            group.merge = true;
        } else {
            group.merge = false;
        }
        true
    }

    /// 全选 / 全不选。全选时跳过只有 1 个可用片段的组（与 Python 一致）。
    pub fn set_all(&mut self, flag: bool) {
        for group in self.groups.iter_mut() {
            let eligible = group.items.iter().filter(|item| !item.too_long).count();
            if flag && eligible < 2 {
                continue;
            }
            group.merge = flag;
            for item in group.items.iter_mut() {
                item.include = flag && !item.too_long;
            }
        }
    }

    /// 勾选 / 取消「单文件组也单独输出」：只改单片段组。
    pub fn apply_single_default(&mut self, flag: bool) {
        for group in self.groups.iter_mut() {
            if group.items.len() != 1 {
                continue;
            }
            let item = &mut group.items[0];
            if item.too_long {
                group.merge = false;
                continue;
            }
            group.merge = flag;
            if flag {
                item.include = true;
            }
        }
    }

    /// 收集当前用户的组级偏好，重建计划时恢复。
    pub fn prefs(&self) -> HashMap<String, bool> {
        self.groups
            .iter()
            .map(|group| (group.key.clone(), group.merge))
            .collect()
    }

    fn item_states(&self) -> HashMap<PathBuf, bool> {
        self.groups
            .iter()
            .flat_map(|group| group.items.iter())
            .map(|item| (item.path.clone(), item.include))
            .collect()
    }
}

/// 扫描并分组。`prefs` 用于重建时恢复组勾选；`prev` 用于恢复片段级勾选。
pub fn plan(
    options: &Options,
    prefs: &HashMap<String, bool>,
    prev: Option<&Plan>,
    log: &mut impl FnMut(String, u8),
) -> Result<Plan, String> {
    let files = collect_videos(&options.source, options.recursive)?;
    if files.is_empty() {
        log("未找到视频文件。".into(), 0);
        return Ok(Plan::default());
    }
    let (_, probe) = ffmpeg::locate().ok_or("未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录。")?;
    let probe = probe.ok_or("未找到 ffprobe，无法读取视频参数。")?;
    let carried = prev.map(Plan::item_states).unwrap_or_default();

    let mut buckets: HashMap<String, (Signature, Vec<PlanItem>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut unreadable = 0usize;
    let mut skipped_long = 0usize;
    for path in files {
        match probe_item(&probe, &path) {
            Some(item) => {
                let too_long = options.skip_long && exceeds_long_limit(item.duration);
                if too_long {
                    skipped_long += 1;
                }
                let key = signature_key(&item.signature);
                let entry = buckets.entry(key.clone()).or_insert_with(|| {
                    order.push(key.clone());
                    (item.signature.clone(), Vec::new())
                });
                entry.1.push(PlanItem {
                    path: item.path,
                    duration: item.duration,
                    size: item.size,
                    too_long,
                    include: false,
                });
            }
            None => {
                unreadable += 1;
                log(
                    format!(
                        "无法读取参数，跳过：{}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ),
                    2,
                );
            }
        }
    }
    if order.is_empty() {
        if skipped_long == 0 {
            return Err("所有文件都无法读取视频参数。".into());
        }
        log(
            format!("{skipped_long} 个片段都超过 5 分钟，已按选项全部跳过。"),
            1,
        );
        return Ok(Plan {
            groups: Vec::new(),
            unreadable,
            skipped_long,
        });
    }

    let mut groups = Vec::with_capacity(order.len());
    for key in order {
        let Some((sig, items)) = buckets.remove(&key) else {
            continue;
        };
        let all_long = items.iter().all(|item| item.too_long);
        let mut merge = if all_long {
            false
        } else {
            prefs
                .get(&key)
                .copied()
                .unwrap_or(items.len() >= 2 || options.single_default)
        };
        // 手动取消过组勾选的，重建时尊重用户；默认值来自 prefs。
        if all_long {
            merge = false;
        }
        let label = signature_label(&sig);
        let mut items = items;
        for item in items.iter_mut() {
            item.include = match carried.get(&item.path) {
                Some(previous) => *previous && !item.too_long && merge,
                None => merge && !item.too_long,
            };
        }
        // 组内一个参与片段都没有时按组勾选状态补齐，避免「勾着组却不输出」。
        if merge && !items.iter().any(|item| item.include) {
            for item in items.iter_mut() {
                item.include = !item.too_long;
            }
        }
        groups.push(PlanGroup {
            key,
            label,
            merge,
            items,
            sig,
        });
    }

    let plan = Plan {
        groups,
        unreadable,
        skipped_long,
    };
    log(
        format!(
            "共 {} 个可读文件，分为 {} 组（参数完全一致的才同组）{}",
            plan.total_items(),
            plan.groups.len(),
            if unreadable > 0 {
                format!("，{unreadable} 个无法读取")
            } else {
                String::new()
            }
        ),
        0,
    );
    if skipped_long > 0 {
        log(
            format!("已按选项标记 {skipped_long} 个超过 5 分钟的片段（不参与合并）。"),
            0,
        );
    }
    Ok(plan)
}

// ============================================================
// 执行
// ============================================================

fn suffix_for(items: &[&PlanItem], sig: &Signature) -> &'static str {
    let codec = sig.codec.as_str();
    let audio_ok = sig
        .audio
        .iter()
        .all(|(codec, _)| matches!(codec.as_str(), "aac" | "mp3" | "ac3" | "eac3" | "alac" | "mp2"));
    let extensions: Vec<String> = items
        .iter()
        .map(|item| {
            item.path
                .extension()
                .map(|value| value.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        })
        .collect();
    let ext_ok = |list: &[&str]| extensions.iter().all(|ext| list.contains(&ext.as_str()));
    if matches!(codec, "h264" | "hevc" | "av1" | "mpeg4" | "vp9") && audio_ok && ext_ok(&["mp4", "m4v", "mov"]) {
        return ".mp4";
    }
    if matches!(codec, "vp8" | "vp9" | "av1") && ext_ok(&["webm"]) {
        return ".webm";
    }
    if ext_ok(&["ts", "m2ts", "mts"]) {
        return ".ts";
    }
    ".mkv"
}

fn unique_path(path: &Path) -> PathBuf {
    if !fsops::path_exists(&path) {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new("."));
    for index in 1..10_000 {
        let candidate = if ext.is_empty() {
            parent.join(format!("{stem}_{index}"))
        } else {
            parent.join(format!("{stem}_{index}.{ext}"))
        };
        if !fsops::path_exists(&candidate) {
            return candidate;
        }
    }
    path.to_path_buf()
}

fn output_path(items: &[&PlanItem], sig: &Signature, out_dir: &Path) -> PathBuf {
    let stem = items[0]
        .path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "merge".to_string());
    let stem: String = stem.chars().take(120).collect();
    unique_path(&out_dir.join(format!("{stem}_合并{}", suffix_for(items, sig))))
}

fn write_concat_list(paths: &[PathBuf], list: &Path) -> Result<(), String> {
    let mut text = String::from("ffconcat version 1.0\n");
    for path in paths {
        let absolute = if path.is_absolute() {
            path.clone()
        } else {
            std::env::current_dir()
                .map_err(|error| format!("获取当前目录失败：{error}"))?
                .join(path)
        };
        let value = absolute.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        text.push_str(&format!("file '{value}'\n"));
    }
    fs::write(list, text).map_err(|error| format!("写 concat 列表失败：{error}"))
}

fn container_family(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "mp4" | "m4v" | "mov" => "mp4",
        "mkv" => "mkv",
        "ts" | "m2ts" | "mts" => "ts",
        "webm" => "webm",
        "avi" => "avi",
        "flv" => "flv",
        "wmv" | "asf" => "asf",
        _ => "other",
    }
}

fn ffmeta_escape(name: &str) -> String {
    name.replace('\\', "\\\\")
        .replace('\r', " ")
        .replace('\n', " ")
}

/// 按实际参与合并的片段写 ffmetadata 章节，标题 = 源文件名（与 Python 逐行一致）。
fn write_chapters(path: &Path, items: &[&PlanItem]) -> Result<usize, String> {
    let total: f64 = items.iter().map(|item| item.duration.max(0.0)).sum();
    let total_ms = ((total * 1000.0).round() as i64).max(1);
    let mut lines: Vec<String> = vec![";FFMETADATA1".to_string()];
    let mut cursor = 0i64;
    for (index, item) in items.iter().enumerate() {
        let end = if index == items.len() - 1 {
            total_ms
        } else {
            cursor + ((item.duration.max(0.0) * 1000.0).round() as i64).max(1)
        };
        let end = end.max(cursor + 1);
        let title = item
            .path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        lines.push("[CHAPTER]".into());
        lines.push("TIMEBASE=1/1000".into());
        lines.push(format!("START={cursor}"));
        lines.push(format!("END={end}"));
        lines.push(format!("title={}", ffmeta_escape(&title)));
        lines.push(String::new());
        cursor = end;
    }
    fs::write(path, lines.join("\n")).map_err(|error| error.to_string())?;
    Ok(items.len())
}

fn probe_media_duration(ffprobe: &Path, path: &Path) -> f64 {
    ffmpeg::probe_fields(ffprobe, path, "format=duration", None)
        .and_then(|text| ffmpeg::field_value(&text, "duration"))
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// 成品明显短于源总时长时返回描述（0.75 倍 + 2 秒双阈值）。
fn short_output(ffprobe: &Path, path: &Path, expected: f64) -> Option<String> {
    if expected <= 2.0 {
        return None;
    }
    let actual = probe_media_duration(ffprobe, path);
    if actual > 0.0 && actual < expected * 0.75 && expected - actual > 2.0 {
        Some(format!("成品时长异常：{actual:.1}s，源总时长约 {expected:.1}s"))
    } else {
        None
    }
}

/// 读取成品章节数；失败返回 -1。
fn count_chapters(ffprobe: &Path, path: &Path) -> i64 {
    let args: Vec<String> = [
        "-v",
        "error",
        "-show_chapters",
        "-of",
        "json",
    ]
    .iter()
    .map(|value| value.to_string())
    .chain([path.to_string_lossy().to_string()])
    .collect();
    match ffmpeg::run(ffprobe, &args) {
        Ok((code, text)) if code == 0 => serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("chapters")
                    .and_then(|chapters| chapters.as_array())
                    .map(|chapters| chapters.len() as i64)
            })
            .unwrap_or(0),
        _ => -1,
    }
}

/// 把单个片段重新封装成只含目标轨的 mkv（copy，不转码）。
fn normalize_one(ffmpeg_path: &Path, src: &Path, dst: &Path) -> Result<(), String> {
    let args: Vec<String> = [
        "-hide_banner", "-y", "-nostdin", "-loglevel", "error",
    ]
    .iter()
    .map(|value| value.to_string())
    .chain(["-i".to_string(), src.to_string_lossy().to_string()])
    .chain(["-map".to_string(), "0:v:0".to_string()])
    .chain(["-map".to_string(), "0:a?".to_string()])
    .chain(
        ["-c", "copy", "-avoid_negative_ts", "make_zero", "-f", "matroska"]
            .iter()
            .map(|value| value.to_string()),
    )
    .chain([dst.to_string_lossy().to_string()])
    .collect();
    let (code, text) = ffmpeg::run(ffmpeg_path, &args)?;
    if code != 0 || !dst.is_file() {
        let message = text
            .lines()
            .last()
            .unwrap_or("ffmpeg 返回非 0")
            .to_string();
        return Err(message);
    }
    Ok(())
}

fn muxer_for(dest: &Path) -> &'static str {
    destination_format(
        dest.extension()
            .and_then(|value| value.to_str())
            .unwrap_or(""),
    )
}

/// 合并一个组；返回 (成品路径, 是否走过重整重试)。
#[allow(clippy::too_many_arguments)]
fn merge_group(
    ffmpeg_path: &Path,
    ffprobe: &Path,
    items: &[&PlanItem],
    sig: &Signature,
    out_dir: &Path,
    options: &Options,
    log: &mut impl FnMut(String, u8),
) -> Result<(PathBuf, bool), String> {
    let dest = output_path(items, sig, out_dir);
    let total_dur: f64 = items.iter().map(|item| item.duration.max(0.0)).sum();
    let work = std::env::temp_dir().join(format!(
        "vmerge_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos() as u64)
            .unwrap_or(0)
    ));
    fs::create_dir_all(&work).map_err(|error| format!("创建临时目录失败：{error}"))?;
    let outcome = (|| -> Result<(PathBuf, bool), String> {
        let suffix = suffix_for(items, sig);
        let muxer = muxer_for(&dest);
        let mut chapter_meta: Option<PathBuf> = None;
        if options.bookmarks {
            if matches!(suffix, ".mp4" | ".mkv") {
                let meta = work.join("chapters.txt");
                match write_chapters(&meta, items) {
                    Ok(count) => {
                        log(format!("  书签：{count} 个章节（标题=源文件名）"), 0);
                        chapter_meta = Some(meta);
                    }
                    Err(error) => log(format!("  ⚠ 书签写入失败，已跳过：{error}"), 1),
                }
            } else {
                log(format!("  书签：输出容器 {suffix} 不支持章节，已跳过"), 0);
            }
        }

        let list_path = work.join("concat.txt");
        let build_args = |input: Vec<String>| -> Vec<String> {
            let mut args: Vec<String> = [
                "-hide_banner",
                "-y",
                "-nostdin",
                "-loglevel",
                "error",
            ]
            .iter()
            .map(|value| value.to_string())
            .collect();
            args.extend(input);
            if let Some(meta) = &chapter_meta {
                args.extend(["-f".to_string(), "ffmetadata".to_string()]);
                args.push("-i".to_string());
                args.push(meta.to_string_lossy().to_string());
            }
            args.extend(["-map".to_string(), "0:v:0".to_string()]);
            args.extend(["-map".to_string(), "0:a?".to_string()]);
            if chapter_meta.is_some() {
                args.extend(["-map_chapters".to_string(), "1".to_string()]);
            }
            args.extend(
                ["-c", "copy", "-avoid_negative_ts", "make_zero", "-f"]
                    .iter()
                    .map(|value| value.to_string()),
            );
            args.push(muxer.to_string());
            args.push(dest.to_string_lossy().to_string());
            args
        };
        let run_once = |args: &[String]| -> Result<(), String> {
            let (code, text) = ffmpeg::run(ffmpeg_path, args)?;
            let size = fs::metadata(&dest).map(|meta| meta.len()).unwrap_or(0);
            if code == 0 && size > 0 {
                Ok(())
            } else {
                let _ = fs::remove_file(&dest);
                Err(text
                    .lines()
                    .last()
                    .unwrap_or("ffmpeg 返回非 0")
                    .to_string())
            }
        };
        let verify_chapters = |log: &mut dyn FnMut(String, u8)| {
            if chapter_meta.is_none() {
                return;
            }
            let count = count_chapters(ffprobe, &dest);
            if count < 0 {
                log("  书签校验：无法读取成品章节".into(), 0);
            } else if count == 0 {
                log("  ⚠ 书签校验：成品里没有读到章节".into(), 1);
            } else {
                log(format!("  书签校验：{count} 个章节"), 0);
            }
        };

        if items.len() == 1 {
            let input = vec![
                "-i".to_string(),
                items[0].path.to_string_lossy().to_string(),
            ];
            run_once(&build_args(input)).map_err(|error| format!("重新封装失败：{error}"))?;
            verify_chapters(log);
            return Ok((dest.clone(), false));
        }

        let families: std::collections::HashSet<&str> =
            items.iter().map(|item| container_family(&item.path)).collect();
        let mixed = families.len() > 1;
        let mut first_error = String::new();
        if !mixed {
            let paths: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
            write_concat_list(&paths, &list_path)?;
            let input = vec![
                "-f".to_string(),
                "concat".to_string(),
                "-safe".to_string(),
                "0".to_string(),
                "-i".to_string(),
                list_path.to_string_lossy().to_string(),
            ];
            match run_once(&build_args(input)) {
                Ok(()) => match short_output(ffprobe, &dest, total_dur) {
                    Some(bad) => {
                        log(format!("  直接拼接{bad}"), 1);
                        let _ = fs::remove_file(&dest);
                        first_error = bad;
                    }
                    None => {
                        verify_chapters(log);
                        return Ok((dest.clone(), false));
                    }
                },
                Err(error) => first_error = error,
            }
            log(
                format!("  直接拼接失败（{first_error}），正在自动整理各段时间戳后重试…"),
                1,
            );
        } else {
            log(
                "  组内容器不一致，先统一重整为 MKV 再拼接（仍是 copy，不转码）…".into(),
                0,
            );
        }

        let mut normalized: Vec<PathBuf> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let name = item
                .path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            log(
                format!("  重整 {}/{}：{name}", index + 1, items.len()),
                0,
            );
            let target = work.join(format!("n{:02}.mkv", index + 1));
            normalize_one(ffmpeg_path, &item.path, &target)
                .map_err(|error| format!("整理片段失败（{name}）：{error}"))?;
            normalized.push(target);
        }
        let norm_list = work.join("concat_norm.txt");
        write_concat_list(&normalized, &norm_list)?;
        let input = vec![
            "-f".to_string(),
            "concat".to_string(),
            "-safe".to_string(),
            "0".to_string(),
            "-i".to_string(),
            norm_list.to_string_lossy().to_string(),
        ];
        run_once(&build_args(input)).map_err(|error| format!("重整后仍失败：{error}"))?;
        if let Some(bad) = short_output(ffprobe, &dest, total_dur) {
            let _ = fs::remove_file(&dest);
            return Err(format!("重整后{bad}"));
        }
        verify_chapters(log);
        if !first_error.is_empty() {
            log("  已通过「整理时间戳后重试」完成".into(), 0);
        }
        Ok((dest.clone(), true))
    })();
    let _ = fs::remove_dir_all(&work);
    outcome
}

fn destination_format(ext: &str) -> &'static str {
    match ext {
        "mp4" | "m4v" | "mov" => "mp4",
        "webm" => "webm",
        "ts" => "mpegts",
        _ => "matroska",
    }
}

fn output_dir(options: &Options) -> PathBuf {
    if options.output.as_os_str().is_empty() {
        if options.source.is_file() {
            options
                .source
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf()
        } else {
            options.source.clone()
        }
    } else {
        options.output.clone()
    }
}

// ------------------------- 磁盘空间预检 -------------------------

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        directory: *const u16,
        free_to_caller: *mut u64,
        total_bytes: *mut u64,
        total_free: *mut u64,
    ) -> i32;
}

/// 目标盘剩余空间（取最近的已存在父目录）。
fn free_space(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut probe = path.to_path_buf();
        while !fsops::path_exists(&probe) {
            if !probe.pop() {
                return None;
            }
        }
        let mut wide: Vec<u16> = probe.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 { Some(free) } else { None }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn volume_key(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        return text.chars().take(2).collect::<String>().to_lowercase();
    }
    if let Some(rest) = text.strip_prefix("\\\\") {
        let mut parts = rest.split('\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        return format!("\\\\{server}\\{share}").to_lowercase();
    }
    text.to_lowercase()
}

#[derive(Debug, Clone)]
pub struct SpaceReport {
    pub target: PathBuf,
    pub need: u64,
    pub free: Option<u64>,
    pub ok: bool,
}

/// 预估成品大小并检查各个输出盘；返回值第二项是最大单组临时副本大小。
pub fn check_space(plan: &Plan, options: &Options) -> (Vec<SpaceReport>, u64) {
    let out_dir = output_dir(options);
    let mut volumes: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut max_group_need = 0u64;
    for group in &plan.groups {
        if !group.runnable() {
            continue;
        }
        let target = if out_dir.as_os_str().is_empty() {
            group
                .items
                .first()
                .and_then(|item| item.path.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| out_dir.clone())
        } else {
            out_dir.clone()
        };
        let raw: u64 = group.included().iter().map(|item| item.size).sum();
        let need = (raw as f64 * 1.03) as u64 + 1024 * 1024;
        max_group_need = max_group_need.max(need);
        let key = volume_key(&target);
        match volumes.iter_mut().find(|(name, _, _)| *name == key) {
            Some(entry) => entry.2 += need,
            None => volumes.push((key, target, need)),
        }
    }
    let reports = volumes
        .into_iter()
        .map(|(_, target, need)| {
            let free = free_space(&target);
            let ok = match free {
                None => true,
                Some(free) => free >= need + 512 * 1024 * 1024,
            };
            SpaceReport {
                target,
                need,
                free,
                ok,
            }
        })
        .collect();
    (reports, max_group_need)
}

// ------------------------- 源文件移动 -------------------------

fn default_merged_folder(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    if dir
        .file_name()
        .map(|name| name.to_string_lossy() == "已合并")
        .unwrap_or(false)
    {
        dir
    } else {
        dir.join("已合并")
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => a
            .to_string_lossy()
            .to_lowercase()
            .trim_end_matches('\\')
            .to_string()
            == b.to_string_lossy()
                .to_lowercase()
                .trim_end_matches('\\')
                .to_string(),
    }
}

fn move_to(src: &Path, target: &Path) -> Result<(), String> {
    if let Ok(()) = fs::rename(src, target) {
        return Ok(());
    }
    // 跨盘 rename 会失败，退回「复制 + 删除」
    fs::copy(src, target).map_err(|error| error.to_string())?;
    fs::remove_file(src).map_err(|error| error.to_string())
}

/// 合并成功后只移动这一组实际参与合并的源视频。
fn move_group_sources(
    items: &[&PlanItem],
    options: &Options,
    log: &mut impl FnMut(String, u8),
) -> (usize, usize) {
    if !options.move_sources {
        return (0, 0);
    }
    let mut moved = 0usize;
    let mut failed = 0usize;
    for item in items {
        let name = item
            .path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        if !item.path.is_file() {
            log(format!("  ⚠ 源视频不存在，跳过移动：{name}"), 1);
            continue;
        }
        let dest_dir = options
            .move_dir
            .clone()
            .unwrap_or_else(|| default_merged_folder(&item.path));
        let src_dir = item.path.parent().unwrap_or(Path::new(".")).to_path_buf();
        if same_folder(&src_dir, &dest_dir) {
            log(format!("  源视频已在目标目录，跳过：{name}"), 0);
            continue;
        }
        if let Err(error) = fs::create_dir_all(&dest_dir) {
            failed += 1;
            log(
                format!("  ⚠ 创建移动目录失败：{}（{error}）", dest_dir.display()),
                1,
            );
            continue;
        }
        let target = unique_path(&dest_dir.join(&name));
        match move_to(&item.path, &target) {
            Ok(()) => {
                moved += 1;
                log(
                    format!("  移动源视频：{name} → {}", target.display()),
                    0,
                );
            }
            Err(error) => {
                failed += 1;
                log(format!("  ⚠ 移动源视频失败：{name}（{error}）"), 1);
            }
        }
    }
    (moved, failed)
}

/// 按计划里已勾选的组执行合并。
pub fn execute(
    plan: &Plan,
    options: &Options,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    if plan.groups.is_empty() {
        return Err("没有可合并的分组（请先扫描分组）。".into());
    }
    if plan.runnable_groups() == 0 {
        return Err("没有选中任何要合并的分组。".into());
    }
    let (ffmpeg_path, probe) =
        ffmpeg::locate().ok_or("未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录。")?;
    let probe = probe.ok_or("未找到 ffprobe，无法读取视频参数。")?;
    let out_dir = output_dir(options);
    fs::create_dir_all(&out_dir).map_err(|error| format!("创建输出目录失败：{error}"))?;

    let (reports, max_group_need) = check_space(plan, options);
    for report in &reports {
        match report.free {
            Some(free) => log(
                format!(
                    "[空间] 输出目标={} | 预计成品≈{}（含3%余量） | 可用={}{}",
                    report.target.display(),
                    format_size(report.need),
                    format_size(free),
                    if report.ok { "" } else { "  ⚠ 空间可能不足" }
                ),
                if report.ok { 0 } else { 1 },
            ),
            None => log(
                format!(
                    "[空间] 输出目标={} | 无法读取剩余空间，跳过预检",
                    report.target.display()
                ),
                0,
            ),
        }
    }
    if max_group_need > 0 {
        if let Some(free) = free_space(&std::env::temp_dir()) {
            let short = (max_group_need + 512 * 1024 * 1024).saturating_sub(free);
            if short > 0 {
                log(
                    format!(
                        "[空间] 临时目录可用 {}，重整重试可能需要 {}（不足 {}）",
                        format_size(free),
                        format_size(max_group_need),
                        format_size(short)
                    ),
                    1,
                );
            }
        }
    }

    log("========== 本次执行计划 ==========".into(), 0);
    for (index, group) in plan.groups.iter().enumerate() {
        let included = group.included();
        if group.merge && !included.is_empty() {
            log(
                format!(
                    "[执行] 组{} | 参与 {}/{} | {} | 输出目录={}",
                    index + 1,
                    included.len(),
                    group.items.len(),
                    group.label,
                    out_dir.display()
                ),
                0,
            );
            for item in &included {
                log(format!("    + {}", item.path.display()), 0);
            }
        } else {
            let long_n = group.items.iter().filter(|item| item.too_long).count();
            let reason = if long_n == group.items.len() {
                "片段均超过 5 分钟".to_string()
            } else if long_n > 0 {
                format!("跳过 {long_n} 个超 5 分钟片段")
            } else if !group.merge {
                "组未勾选".to_string()
            } else {
                "组内没有参与片段".to_string()
            };
            log(
                format!(
                    "[跳过] 组{} | {} | {} 个文件",
                    index + 1,
                    reason,
                    group.items.len()
                ),
                0,
            );
        }
    }
    log("=================================".into(), 0);

    let mut summary = Summary {
        groups: plan.groups.len(),
        skipped_long: plan.skipped_long,
        ..Summary::default()
    };
    for (index, group) in plan.groups.iter().enumerate() {
        if !group.runnable() {
            if group.items.len() == 1 && !options.single_default {
                summary.skipped_single += 1;
            }
            continue;
        }
        let included = group.included();
        if options.dry_run {
            continue;
        }
        match merge_group(
            &ffmpeg_path,
            &probe,
            &included,
            &group.sig,
            &out_dir,
            options,
            log,
        ) {
            Ok((_, retried)) => {
                summary.merged += 1;
                if retried {
                    summary.retried += 1;
                }
                if included.len() == 1 {
                    summary.singles += 1;
                }
                let (moved, failed) = move_group_sources(&included, options, log);
                summary.moved += moved;
                summary.move_failed += failed;
            }
            Err(error) => {
                summary.failed += 1;
                log(format!("  ✘ 组{} 合并失败：{error}", index + 1), 2);
            }
        }
    }
    if summary.moved > 0 {
        log(format!("已移动 {0} 个源文件到归档目录。", summary.moved), 0);
    }
    Ok(summary)
}

/// 一次性执行（CLI / 无界面模式用）：扫描后按默认勾选直接合并。
pub fn run(options: Options, log: &mut impl FnMut(String, u8)) -> Result<Summary, String> {
    let plan = plan(&options, &HashMap::new(), None, log)?;
    if plan.groups.is_empty() {
        if plan.skipped_long > 0 {
            return Ok(Summary {
                skipped_long: plan.skipped_long,
                ..Summary::default()
            });
        }
        return Ok(Summary::default());
    }
    // 全是单文件组且没勾「单独输出」时不算失败，只是什么都不产出。
    if plan.runnable_groups() == 0 {
        let skipped_single = plan
            .groups
            .iter()
            .filter(|group| group.items.len() == 1)
            .count();
        log(
            "所有分组都是单文件组；未勾选「单文件组也单独输出」，本次不产出文件。".into(),
            0,
        );
        return Ok(Summary {
            groups: plan.groups.len(),
            skipped_long: plan.skipped_long,
            skipped_single,
            ..Summary::default()
        });
    }
    execute(&plan, &options, log)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, codec: &str, ext: &str) -> (&'static str, Signature, PlanItem) {
        let sig = Signature {
            codec: codec.into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            profile: "High".into(),
            frame_rate: "30/1".into(),
            sar: "1:1".into(),
            rotation: 0,
            audio: vec![("aac".into(), "2".into())],
        };
        (
            "k",
            sig,
            PlanItem {
                path: PathBuf::from(format!("D:/x/{name}.{ext}")),
                duration: 10.0,
                size: 1024,
                too_long: false,
                include: true,
            },
        )
    }

    fn group(items: Vec<PlanItem>, merge: bool) -> PlanGroup {
        let (key, sig, _) = item("a", "h264", "mp4");
        PlanGroup {
            key: key.into(),
            label: signature_label(&sig),
            merge,
            items,
            sig,
        }
    }

    #[test]
    fn picks_mp4_only_when_container_and_codecs_fit() {
        let (_, sig, a) = item("a", "h264", "mp4");
        assert_eq!(suffix_for(&[&a], &sig), ".mp4");
        let (_, sig, a) = item("a", "h264", "mkv");
        assert_eq!(suffix_for(&[&a], &sig), ".mkv");
        let (_, sig, a) = item("a", "hevc", "mov");
        assert_eq!(suffix_for(&[&a], &sig), ".mp4");
        let (_, sig, a) = item("a", "vp9", "webm");
        assert_eq!(suffix_for(&[&a], &sig), ".webm");
    }

    #[test]
    fn output_name_uses_first_stem_and_suffix() {
        let dir = std::env::temp_dir();
        let (_, sig, a) = item("a", "h264", "mp4");
        let path = output_path(&[&a], &sig, &dir);
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("a_合并"));
        assert_eq!(path.extension().unwrap(), "mp4");
    }

    #[test]
    fn concat_list_escapes_quotes() {
        let dir = std::env::temp_dir().join("ft-merge-test");
        let _ = fs::create_dir_all(&dir);
        let list = dir.join("c.txt");
        write_concat_list(&[PathBuf::from("D:/x/it's.mp4")], &list).unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.contains("ffconcat version 1.0"));
        assert!(text.contains("it'\\''s.mp4"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn toggle_group_sets_and_clears_items() {
        let mut plan = Plan {
            groups: vec![group(
                vec![
                    item("a", "h264", "mp4").2,
                    item("b", "h264", "mp4").2,
                ],
                true,
            )],
            ..Plan::default()
        };
        plan.groups[0].items[0].include = true;
        plan.groups[0].items[1].include = true;
        assert!(plan.toggle_group(0));
        assert!(!plan.groups[0].merge);
        assert_eq!(plan.groups[0].included_count(), 0);
        assert!(plan.toggle_group(0));
        assert_eq!(plan.groups[0].included_count(), 2);
    }

    #[test]
    fn toggle_item_turns_group_off_when_nothing_left() {
        let mut plan = Plan {
            groups: vec![group(
                vec![
                    item("a", "h264", "mp4").2,
                    item("b", "h264", "mp4").2,
                ],
                true,
            )],
            ..Plan::default()
        };
        plan.groups[0].items[0].include = true;
        plan.groups[0].items[1].include = true;
        assert!(plan.toggle_item(0, 0));
        assert!(plan.groups[0].merge);
        assert!(plan.toggle_item(0, 1));
        assert!(!plan.groups[0].merge);
        assert_eq!(plan.groups[0].included_count(), 0);
    }

    #[test]
    fn single_item_group_toggle_syncs_group() {
        let mut plan = Plan {
            groups: vec![group(vec![item("a", "h264", "mp4").2], false)],
            ..Plan::default()
        };
        plan.groups[0].items[0].include = false;
        assert!(plan.toggle_item(0, 0));
        assert!(plan.groups[0].merge);
        assert!(plan.groups[0].items[0].include);
        assert!(plan.toggle_item(0, 0));
        assert!(!plan.groups[0].merge);
    }

    #[test]
    fn too_long_items_cannot_be_selected() {
        let mut long = item("a", "h264", "mp4").2;
        long.too_long = true;
        long.include = false;
        let mut plan = Plan {
            groups: vec![group(
                vec![long, item("b", "h264", "mp4").2, item("c", "h264", "mp4").2],
                false,
            )],
            ..Plan::default()
        };
        assert!(!plan.toggle_item(0, 0));
        assert!(!plan.groups[0].items[0].include);
        plan.set_all(true);
        assert!(plan.groups[0].merge);
        assert!(!plan.groups[0].items[0].include);
        assert!(plan.groups[0].items[1].include);
        assert!(plan.groups[0].items[2].include);
    }

    #[test]
    fn set_all_skips_group_with_single_eligible_item() {
        let mut long = item("a", "h264", "mp4").2;
        long.too_long = true;
        long.include = false;
        let mut plan = Plan {
            groups: vec![group(vec![long, item("b", "h264", "mp4").2], false)],
            ..Plan::default()
        };
        plan.set_all(true);
        // 只剩 1 个可用片段：与 Python 一样不算「可合并组」
        assert!(!plan.groups[0].merge);
    }

    #[test]
    fn set_all_skips_single_item_groups() {
        let mut plan = Plan {
            groups: vec![
                group(vec![item("a", "h264", "mp4").2], false),
                group(
                    vec![item("b", "h264", "mp4").2, item("c", "h264", "mp4").2],
                    false,
                ),
            ],
            ..Plan::default()
        };
        plan.set_all(true);
        assert!(!plan.groups[0].merge);
        assert!(plan.groups[1].merge);
        plan.set_all(false);
        assert!(!plan.groups[1].merge);
        assert_eq!(plan.groups[1].included_count(), 0);
    }

    #[test]
    fn apply_single_default_only_touches_single_groups() {
        let mut plan = Plan {
            groups: vec![
                group(vec![item("a", "h264", "mp4").2], false),
                group(
                    vec![item("b", "h264", "mp4").2, item("c", "h264", "mp4").2],
                    false,
                ),
            ],
            ..Plan::default()
        };
        plan.apply_single_default(true);
        assert!(plan.groups[0].merge);
        assert!(plan.groups[0].items[0].include);
        assert!(!plan.groups[1].merge);
    }

    #[test]
    fn executes_only_selected_groups() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-merge-sel-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        for name in ["a.mp4", "b.mp4"] {
            let args: Vec<String> = [
                "-hide_banner", "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440",
                "-t", "0.6", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
            ]
            .iter()
            .map(|item| item.to_string())
            .chain([dir.join(name).to_string_lossy().to_string()])
            .collect();
            if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
                let _ = fs::remove_dir_all(&dir);
                return;
            }
        }
        let out = dir.join("out");
        let options = Options {
            source: dir.clone(),
            output: out.clone(),
            recursive: false,
            move_sources: false,
            dry_run: false,
            skip_long: false,
            single_default: true,
            bookmarks: false,
            move_dir: None,
        };
        let mut lines = Vec::new();
        let plan = plan(&options, &HashMap::new(), None, &mut |message, _| lines.push(message))
            .unwrap();
        assert_eq!(plan.groups.len(), 1, "lines: {lines:?}");
        assert_eq!(plan.groups[0].included_count(), 2);
        // 取消其中一段后仍应输出（单段重新封装）
        let mut plan = plan;
        plan.toggle_item(0, 1);
        let summary = execute(&plan, &options, &mut |message, _| lines.push(message)).unwrap();
        assert_eq!(summary.merged, 1);
        assert_eq!(summary.singles, 1);
        assert!(out.join("a_合并.mp4").is_file(), "lines: {lines:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn merges_same_parameter_clips_with_real_ffmpeg() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-merge-real-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        for name in ["a.mp4", "b.mp4"] {
            let args: Vec<String> = [
                "-hide_banner", "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15",
                "-f", "lavfi", "-i", "sine=frequency=440",
                "-t", "0.6", "-c:v", "mpeg4", "-c:a", "aac", "-shortest",
            ]
            .iter()
            .map(|item| item.to_string())
            .chain([dir.join(name).to_string_lossy().to_string()])
            .collect();
            if !matches!(ffmpeg::run(&ffmpeg, &args), Ok((0, _))) {
                let _ = fs::remove_dir_all(&dir);
                return;
            }
        }
        let out = dir.join("out");
        let mut lines = Vec::new();
        let summary = run(
            Options {
                source: dir.clone(),
                output: out.clone(),
                recursive: false,
                move_sources: false,
                dry_run: false,
                skip_long: false,
                single_default: true,
                bookmarks: false,
                move_dir: None,
            },
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        assert_eq!(summary.groups, 1, "lines: {lines:?}");
        assert_eq!(summary.merged, 1);
        let merged = out.join("a_合并.mp4");
        assert!(merged.is_file(), "lines: {lines:?}");
        assert!(merged.metadata().unwrap().len() > 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn long_videos_are_skipped_only_when_over_five_minutes() {
        assert!(exceeds_long_limit(300.1));
        assert!(exceeds_long_limit(301.0));
        assert!(!exceeds_long_limit(300.0));
        assert!(!exceeds_long_limit(299.9));
        assert_eq!(LONG_VIDEO_SEC, 300.0);
    }
}
