//! ⑨ 视频合并：FFmpeg concat demuxer + `-c copy`，不转码。
//!
//! 行为与 Python 版一致的地方：
//! - 按文件名自然排序；
//! - 只按「硬参数签名」分组：编码/分辨率/像素格式/profile/level/帧率/像素比/
//!   场序/旋转/HDR/音轨结构完全相同的文件才进同一组；文件名和所在目录不参与分组；
//! - 单文件组默认不输出（可勾选「单文件组也单独输出」）；
//! - 输出名 `<首个文件名>_合并<suffix>`，同名自动加序号；
//! - 超过 5 分钟的片段标记 `too_long`，仍留在列表里但不参与合并；
//! - 合并成功后只移动成功组中实际参与合并的源文件，失败/跳过组保持原位。
//!
//! 与 Python 一样分两步：`plan()` 先分组（可逐组 / 逐片段勾选），
//! `execute()` 再按勾选结果拼接。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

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
    /// 合并组累计大小超过 1G 时自动分成多个成品（默认开）
    pub split_over_gb: bool,
    /// 添加书签（章节），标题 = 源文件名（仅 mp4 / mkv 支持）
    pub bookmarks: bool,
    /// 自定义「合并后移动源视频到」目录；None = 各自所在目录\已合并
    pub move_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub groups: usize,
    /// 成功合并的组数
    pub merged: usize,
    /// 实际生成的成品文件数（开启 1G 分段时一组可能对应多个成品）
    pub outputs: usize,
    /// 因超过 1G 被拆成多个成品输出的组数
    pub split_groups: usize,
    pub failed: usize,
    pub singles: usize,
    /// 因超过 5 分钟被剔除的片段数
    pub skipped_long: usize,
    /// 因「单文件组不单独输出」而跳过的组数
    pub skipped_single: usize,
    /// 移动成功的源文件数 / 移动失败数
    pub moved: usize,
    pub move_failed: usize,
    /// 本次真正移动成功的源文件（只含成功组里实际参与合并的片段）
    pub moved_paths: Vec<PathBuf>,
    /// 走了「重整后重试」的组数
    pub retried: usize,
}

/// 合并进度：总进度按片段时长加权，组内进度来自 ffmpeg `-progress`。
#[derive(Debug, Clone, Default)]
pub struct MergeProgress {
    pub done_groups: usize,
    pub total_groups: usize,
    pub done_items: usize,
    pub total_items: usize,
    pub percent: i32,
    pub group_index: usize,
    pub group_percent: i32,
    pub speed: String,
}

/// Python v2.12：超过这个时长的片段默认不参与合并。
pub const LONG_VIDEO_SEC: f64 = 300.0;

/// 「合并组超过 1G 就分割」的阈值：每段参与片段的源文件累计大小不超过 1 GiB。
pub const SPLIT_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;

/// 把按顺序排好的参与片段切成若干段：从前往后累加源文件大小，
/// 若加入下一个片段会超过 `limit`，就从该片段开始新的一段。
/// 单片段超过上限时自己单独成段（不会丢弃片段，也不会产生空段）。
fn split_segments<'a>(items: &[&'a PlanItem], limit: u64) -> Vec<Vec<&'a PlanItem>> {
    let mut segments: Vec<Vec<&'a PlanItem>> = Vec::new();
    let mut current: Vec<&'a PlanItem> = Vec::new();
    let mut current_size: u64 = 0;
    for &item in items {
        let size = item.size;
        if !current.is_empty() && current_size.saturating_add(size) > limit {
            segments.push(std::mem::take(&mut current));
            current_size = 0;
        }
        current.push(item);
        current_size = current_size.saturating_add(size);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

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
    level: i32,
    frame_rate: String,
    sar: String,
    field_order: String,
    rotation: i64,
    hdr: bool,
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
        "{}|{}x{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        sig.codec,
        sig.width,
        sig.height,
        sig.pix_fmt,
        sig.profile,
        sig.level,
        sig.frame_rate,
        sig.sar,
        sig.field_order,
        sig.rotation,
        if sig.hdr { "hdr" } else { "sdr" },
        audio
    )
}

fn signature_label(sig: &Signature) -> String {
    let audio = if sig.audio.is_empty() {
        "无音轨".to_string()
    } else {
        let codecs: Vec<String> = sig
            .audio
            .iter()
            .map(|(codec, channels)| {
                if channels.is_empty() || channels == "0" {
                    codec.to_uppercase()
                } else {
                    format!("{} {}ch", codec.to_uppercase(), channels)
                }
            })
            .collect();
        format!("{} 条音轨 · {}", sig.audio.len(), codecs.join("/"))
    };
    let profile = if sig.profile.is_empty() {
        String::new()
    } else if sig.level > 0 {
        format!(" {}(L{})", sig.profile, sig.level)
    } else {
        format!(" {}", sig.profile)
    };
    format!(
        "{}×{} · {}{} · {}fps · {}{}",
        sig.width,
        sig.height,
        sig.codec.to_uppercase(),
        profile,
        fps_text(&sig.frame_rate),
        audio,
        if sig.hdr { " · HDR" } else { "" }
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
    let value = ffmpeg::probe_json(probe, path)?;
    let streams = value.get("streams")?.as_array()?;
    let video = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(|item| item.as_str()) == Some("video"))?;
    let text = |key: &str| {
        video
            .get(key)
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_string()
    };
    let codec = text("codec_name");
    if codec.is_empty() {
        return None;
    }
    let number = |key: &str| {
        video
            .get(key)
            .and_then(|item| item.as_u64())
            .unwrap_or(0) as u32
    };
    let rotation = ffmpeg::stream_rotation(video);
    let audio: Vec<(String, String)> = streams
        .iter()
        .filter(|stream| stream.get("codec_type").and_then(|item| item.as_str()) == Some("audio"))
        .map(|stream| {
            let codec = stream
                .get("codec_name")
                .and_then(|item| item.as_str())
                .unwrap_or("")
                .to_lowercase();
            let channels = stream
                .get("channels")
                .and_then(|item| item.as_u64())
                .map(|value| value.to_string())
                .unwrap_or_default();
            (codec, channels)
        })
        .collect();
    let duration = value
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(|item| item.as_str())
        .and_then(|item| item.parse::<f64>().ok())
        .unwrap_or(0.0);
    let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let color_transfer = text("color_transfer").to_lowercase();
    let field_order = {
        let order = text("field_order");
        if order.is_empty() {
            "unknown".to_string()
        } else {
            order.to_lowercase()
        }
    };
    Some(Item {
        path: path.to_path_buf(),
        signature: Signature {
            codec,
            width: number("width"),
            height: number("height"),
            pix_fmt: text("pix_fmt"),
            profile: text("profile"),
            level: video
                .get("level")
                .and_then(|item| item.as_i64())
                .unwrap_or(-1) as i32,
            frame_rate: text("r_frame_rate"),
            sar: text("sample_aspect_ratio"),
            field_order,
            rotation,
            hdr: matches!(color_transfer.as_str(), "smpte2084" | "arib-std-b67"),
            audio,
        },
        duration,
        size,
    })
}

fn audio_text(sig: &Signature) -> String {
    if sig.audio.is_empty() {
        "无音轨".to_string()
    } else {
        let codecs: Vec<String> = sig
            .audio
            .iter()
            .map(|(codec, channels)| {
                let codec = codec.to_uppercase();
                if channels.is_empty() || channels == "0" {
                    codec
                } else {
                    format!("{codec} {channels}ch")
                }
            })
            .collect();
        codecs.join(" / ")
    }
}

fn fps_text(value: &str) -> String {
    let Some((num, den)) = value.split_once('/') else {
        return if value.is_empty() { "—".into() } else { value.into() };
    };
    let num = num.trim().parse::<f64>().unwrap_or(0.0);
    let den = den.trim().parse::<f64>().unwrap_or(0.0);
    if num <= 0.0 || den <= 0.0 {
        return "—".into();
    }
    let fps = num / den;
    if (fps - fps.round()).abs() < 0.01 {
        format!("{:.0}", fps)
    } else {
        format!("{fps:.2}")
    }
}

fn file_meta(item: Item) -> FileMeta {
    let resolution = if item.signature.width > 0 && item.signature.height > 0 {
        format!("{}×{}", item.signature.width, item.signature.height)
    } else {
        "—".to_string()
    };
    let fps = fps_text(&item.signature.frame_rate);
    FileMeta {
        path: item.path,
        duration: item.duration,
        size: item.size,
        codec: item.signature.codec.to_uppercase(),
        resolution,
        fps,
        audio: audio_text(&item.signature),
        signature: item.signature,
    }
}

/// 逐文件读取参数（4 线程并发，与 Python 版一致）。
/// 每读完一个文件回调一次 (已完成, 总数)，供界面画读取进度。
/// 结果数组保持输入顺序；读失败的文件只计入 unreadable。
pub fn probe_files(
    files: &[PathBuf],
    mut progress: impl FnMut(usize, usize) + Send,
) -> (Vec<FileMeta>, usize) {
    let total = files.len();
    let Some((_, Some(probe))) = ffmpeg::locate() else {
        progress(total, total);
        return (Vec::new(), total);
    };
    if total == 0 {
        return (Vec::new(), 0);
    }
    let slots: Vec<Mutex<Option<FileMeta>>> = (0..total).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let progress = Mutex::new(&mut progress);
    let workers = 4.min(total);
    thread::scope(|scope| {
        for _ in 0..workers {
            let slots = &slots;
            let next = &next;
            let done = &done;
            let progress = &progress;
            let probe = &probe;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= total {
                        break;
                    }
                    if let Some(item) = probe_item(probe, &files[index]) {
                        *slots[index].lock().unwrap() = Some(file_meta(item));
                    }
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Ok(mut callback) = progress.lock() {
                        (*callback)(finished, total);
                    }
                }
            });
        }
    });
    let mut metas = Vec::new();
    for slot in slots {
        if let Some(meta) = slot.into_inner().unwrap() {
            metas.push(meta);
        }
    }
    let unreadable = total - metas.len();
    (metas, unreadable)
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
    /// 列表展示用的参数文本（由探测结果带出）
    pub codec: String,
    pub resolution: String,
    pub fps: String,
    pub audio: String,
}

/// 单个视频的探测结果：拖入列表后先显示这些信息，扫描分组时直接复用。
#[derive(Debug, Clone)]
pub struct FileMeta {
    pub path: PathBuf,
    pub duration: f64,
    pub size: u64,
    pub codec: String,
    pub resolution: String,
    pub fps: String,
    pub audio: String,
    signature: Signature,
}

#[derive(Debug, Clone)]
pub struct PlanGroup {
    pub key: String,
    pub label: String,
    /// 组内兼容性提示（如混合容器、混合音轨布局）。
    pub warnings: Vec<String>,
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
    let (metas, unreadable) = probe_files(&files, |_, _| {});
    if metas.is_empty() {
        if unreadable > 0 {
            log(format!("{unreadable} 个文件无法读取视频参数。"), 2);
            return Err("所有文件都无法读取视频参数。".into());
        }
        return Ok(Plan::default());
    }
    plan_probed(options, &metas, unreadable, prefs, prev, log)
}

fn group_warnings(items: &[PlanItem]) -> Vec<String> {
    let mut families: Vec<&str> = items
        .iter()
        .map(|item| container_family(&item.path))
        .collect();
    families.sort();
    families.dedup();
    let mut extensions: Vec<String> = items
        .iter()
        .filter_map(|item| item.path.extension())
        .map(|value| value.to_string_lossy().to_lowercase())
        .collect();
    extensions.sort();
    extensions.dedup();
    let mut warnings = Vec::new();
    if families.len() > 1 {
        warnings.push(format!(
            "组内容器不一致（{}），成品统一输出 MKV",
            extensions.join("/")
        ));
    }
    warnings
}

/// 用已经探测好的文件信息分组；拖入列表「扫描分组」时不再重复跑 ffprobe。
pub fn plan_probed(
    options: &Options,
    metas: &[FileMeta],
    unreadable: usize,
    prefs: &HashMap<String, bool>,
    prev: Option<&Plan>,
    log: &mut impl FnMut(String, u8),
) -> Result<Plan, String> {
    let carried = prev.map(Plan::item_states).unwrap_or_default();

    let mut buckets: HashMap<String, (Signature, Vec<PlanItem>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut skipped_long = 0usize;
    for meta in metas {
        let too_long = options.skip_long && exceeds_long_limit(meta.duration);
        if too_long {
            skipped_long += 1;
        }
        let signature = signature_key(&meta.signature);
        let key = signature.clone();
        let entry = buckets
            .entry(key.clone())
            .or_insert_with(|| {
                order.push(key.clone());
                (meta.signature.clone(), Vec::new())
            });
        entry.1.push(PlanItem {
            path: meta.path.clone(),
            duration: meta.duration,
            size: meta.size,
            too_long,
            include: false,
            codec: meta.codec.clone(),
            resolution: meta.resolution.clone(),
            fps: meta.fps.clone(),
            audio: meta.audio.clone(),
        });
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
        let warnings = group_warnings(&items);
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
            warnings,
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
            "共 {} 个可读文件，按「硬参数完全一致」分为 {} 组{}",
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
    log(
        "分组口径：只看编码/分辨率/像素格式/profile/level/帧率/像素比/场序/旋转/HDR/音轨结构；文件名和所在目录不参与分组。"
            .into(),
        0,
    );
    for (index, group) in plan.groups.iter().enumerate() {
        let include = group.included_count();
        let all_long = group.items.iter().all(|item| item.too_long);
        log(
            format!(
                "[分组] 组{} | {} 段（参与 {}）| {} | 输出目录={}",
                index + 1,
                group.items.len(),
                include,
                group.label,
                crate::video_merge::group_output_dir(options, group).display()
            ),
            0,
        );
        if all_long {
            log("        该组片段均超过 5 分钟，已跳过。".into(), 1);
        }
        for warning in &group.warnings {
            log(format!("        ⚠ {warning}"), 1);
        }
    }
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
fn normalize_one(
    ffmpeg_path: &Path,
    src: &Path,
    dst: &Path,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<(), String> {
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
    let (code, text) = ffmpeg::run_with_stop(ffmpeg_path, &args, None, stop)?;
    if code == -2 {
        return Err("已停止合并。".into());
    }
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
    stop: &std::sync::atomic::AtomicBool,
    on_progress: &mut dyn FnMut(i32, String),
) -> Result<(PathBuf, bool), String> {
    let dest = output_path(items, sig, out_dir);
    let total_dur: f64 = items.iter().map(|item| item.duration.max(0.0)).sum();
    let mut reported_percent = 0i32;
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
        let mut run_once = |args: &[String]| -> Result<(), String> {
            let (code, text) = ffmpeg::run_with_progress_stop(
                ffmpeg_path,
                args,
                None,
                total_dur,
                stop,
                &mut |percent, speed| {
                    let value = percent
                        .map(i32::from)
                        .unwrap_or(reported_percent)
                        .clamp(reported_percent, 100);
                    reported_percent = value;
                    on_progress(value, speed);
                },
            )?;
            if code == -2 {
                let _ = fs::remove_file(&dest);
                return Err("已停止合并。".into());
            }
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
            normalize_one(ffmpeg_path, &item.path, &target, stop)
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

fn looks_like_video_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|value| value.to_string_lossy().to_lowercase())
            .unwrap_or_default()
            .as_str(),
        "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "ts"
            | "flv"
            | "wmv"
            | "webm"
            | "m4v"
            | "mpg"
            | "mpeg"
            | "m2ts"
            | "mts"
    )
}

/// 用户指定的输出路径若实际是文件（或带视频后缀的路径），自动退回其所在目录。
/// 这样不会在源文件位置创建一个名为 `xxx.flv` 的目录，也就不会让后续扫描把
/// 这个目录当成源视频，最终触发 concat 的 `Illegal byte sequence`。
fn normalize_output(output: &Path) -> Option<PathBuf> {
    if output.as_os_str().is_empty() {
        return None;
    }
    if output.is_dir() {
        return Some(output.to_path_buf());
    }
    if output.is_file() || looks_like_video_path(output) {
        return Some(
            output
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf(),
        );
    }
    Some(output.to_path_buf())
}

/// 每个组的输出目录：未指定输出时跟随该组第一个片段；指定时用统一目录。
/// 组内第一个片段来自该组，避免跨盘/跨节目的组全部写到首个文件所在目录。
pub fn group_output_dir(options: &Options, group: &PlanGroup) -> PathBuf {
    if let Some(output) = normalize_output(&options.output) {
        return output;
    }
    group
        .items
        .first()
        .and_then(|item| item.path.parent().map(Path::to_path_buf))
        .or_else(|| options.source.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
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
    let mut volumes: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut max_group_need = 0u64;
    for group in &plan.groups {
        if !group.runnable() {
            continue;
        }
        let target = group_output_dir(options, group);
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
) -> (usize, usize, Vec<PathBuf>) {
    if !options.move_sources {
        return (0, 0, Vec::new());
    }
    let mut moved = 0usize;
    let mut failed = 0usize;
    let mut moved_paths = Vec::new();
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
                moved_paths.push(item.path.clone());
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
    (moved, failed, moved_paths)
}

/// 按计划里已勾选的组执行合并。
pub fn execute(
    plan: &Plan,
    options: &Options,
    log: &mut impl FnMut(String, u8),
) -> Result<Summary, String> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    execute_with_progress(plan, options, log, &mut |_| {}, &stop)
}

fn group_weight(group: &PlanGroup) -> f64 {
    let duration: f64 = group
        .included()
        .iter()
        .map(|item| item.duration.max(0.0))
        .sum();
    if duration > 0.0 {
        duration
    } else {
        group.included_count().max(1) as f64
    }
}

/// 单段进度权重：优先用段内片段总时长，全为 0 时退化为片段数。
fn items_weight(items: &[&PlanItem]) -> f64 {
    let duration: f64 = items.iter().map(|item| item.duration.max(0.0)).sum();
    if duration > 0.0 {
        duration
    } else {
        items.len().max(1) as f64
    }
}

/// 同 `execute`，额外回报按片段时长加权的总进度与组内进度，并支持停止。
pub fn execute_with_progress(
    plan: &Plan,
    options: &Options,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(MergeProgress),
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Summary, String> {
    execute_inner(plan, options, log, progress, stop, SPLIT_LIMIT_BYTES)
}

/// `split_limit`：1G 分段时每段的累计大小上限（正常为 `SPLIT_LIMIT_BYTES`，测试可传小值）。
fn execute_inner(
    plan: &Plan,
    options: &Options,
    log: &mut impl FnMut(String, u8),
    progress: &mut impl FnMut(MergeProgress),
    stop: &std::sync::atomic::AtomicBool,
    split_limit: u64,
) -> Result<Summary, String> {
    use std::sync::atomic::Ordering;
    if plan.groups.is_empty() {
        return Err("没有可合并的分组（请先扫描分组）。".into());
    }
    if plan.runnable_groups() == 0 {
        return Err("没有选中任何要合并的分组。".into());
    }
    let (ffmpeg_path, probe) =
        ffmpeg::locate().ok_or("未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录。")?;
    let probe = probe.ok_or("未找到 ffprobe，无法读取视频参数。")?;

    if !options.output.as_os_str().is_empty() {
        if let Some(normalized) = normalize_output(&options.output) {
            if normalized != options.output {
                log(
                    format!(
                        "[输出] 指定的是文件路径，已改用所在目录：{}",
                        normalized.display()
                    ),
                    1,
                );
            }
        }
    }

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
    log(
        "移动规则：只移动「成功完成合并」的组里「实际参与合并」的源视频；失败组、跳过组和组内未参与片段都保持原位。"
            .into(),
        0,
    );
    for (index, group) in plan.groups.iter().enumerate() {
        let included = group.included();
        if group.merge && !included.is_empty() {
            let total_duration: f64 = included.iter().map(|item| item.duration.max(0.0)).sum();
            let total_size: u64 = included.iter().map(|item| item.size).sum();
            let split_note = if options.split_over_gb {
                let n = split_segments(&included, split_limit).len();
                if n > 1 {
                    format!(
                        " | 超 1G 自动分段 → {} 段（≤{} /段）",
                        n,
                        format_size(split_limit)
                    )
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            log(
                format!(
                    "[执行] 组{} | 参与 {}/{} | {} | 总时长 {} | 总大小 {}{} | 输出目录={}",
                    index + 1,
                    included.len(),
                    group.items.len(),
                    group.label,
                    format_duration(total_duration),
                    format_size(total_size),
                    split_note,
                    group_output_dir(options, group).display()
                ),
                0,
            );
            for warning in &group.warnings {
                log(format!("    ⚠ {warning}"), 1);
            }
            for item in &included {
                log(
                    format!(
                        "    + {} | {} | {} | {} · {} · {}fps · {}",
                        item.path.display(),
                        format_duration(item.duration),
                        format_size(item.size),
                        item.codec,
                        item.resolution,
                        item.fps,
                        item.audio
                    ),
                    0,
                );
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
                    "[跳过] 组{} | {} | {} 个文件（不移动源文件）",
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
    let runnable_total = plan.groups.iter().filter(|group| group.runnable()).count();
    let total_items: usize = plan
        .groups
        .iter()
        .filter(|group| group.runnable())
        .map(PlanGroup::included_count)
        .sum();
    let total_weight: f64 = plan
        .groups
        .iter()
        .filter(|group| group.runnable())
        .map(group_weight)
        .sum();
    let mut done_groups = 0usize;
    let mut done_items = 0usize;
    let mut done_weight = 0.0f64;
    progress(MergeProgress {
        total_groups: runnable_total,
        total_items,
        ..MergeProgress::default()
    });

    for (index, group) in plan.groups.iter().enumerate() {
        if stop.load(Ordering::SeqCst) {
            log("收到停止请求，正在结束…".into(), 1);
            return Err("已停止合并。".into());
        }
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
        let out_dir = group_output_dir(options, group);
        if let Err(error) = fs::create_dir_all(&out_dir) {
            summary.failed += 1;
            log(
                format!(
                    "  ✘ 组{} 创建输出目录失败（失败组不移动）：{error}",
                    index + 1
                ),
                2,
            );
            done_groups += 1;
            continue;
        }
        let segments: Vec<Vec<&PlanItem>> = if options.split_over_gb {
            split_segments(&included, split_limit)
        } else {
            vec![included.clone()]
        };
        let seg_count = segments.len();
        let weight = group_weight(group);
        let seg_denom: f64 = segments
            .iter()
            .map(|seg| items_weight(seg))
            .sum::<f64>()
            .max(f64::EPSILON);
        let total_weight = total_weight.max(f64::EPSILON);
        let group_started = std::time::Instant::now();
        progress(MergeProgress {
            done_groups,
            total_groups: runnable_total,
            done_items,
            total_items,
            percent: ((done_weight / total_weight) * 100.0).round().clamp(0.0, 99.0) as i32,
            group_index: index + 1,
            group_percent: 0,
            speed: String::new(),
        });
        let mut seg_done_weight = 0.0f64;
        let mut outputs: Vec<(PathBuf, bool)> = Vec::new();
        let mut failure: Option<String> = None;
        for (seg_index, seg_items) in segments.iter().enumerate() {
            if stop.load(Ordering::SeqCst) {
                failure = Some("已停止合并。".into());
                break;
            }
            if seg_count > 1 {
                let seg_size: u64 = seg_items.iter().map(|item| item.size).sum();
                let first_name = seg_items
                    .first()
                    .and_then(|item| item.path.file_name())
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                log(
                    format!(
                        "  [分段] 组{} 第 {}/{} 段：{} 个片段，约 {}，从「{}」开始",
                        index + 1,
                        seg_index + 1,
                        seg_count,
                        seg_items.len(),
                        format_size(seg_size),
                        first_name
                    ),
                    0,
                );
            }
            let seg_base = seg_done_weight;
            let seg_weight = items_weight(seg_items);
            let seg_no = seg_index + 1;
            let result = merge_group(
                &ffmpeg_path,
                &probe,
                seg_items,
                &group.sig,
                &out_dir,
                options,
                log,
                stop,
                &mut |group_percent, speed| {
                    let fraction =
                        (seg_base + seg_weight * group_percent.max(0) as f64 / 100.0) / seg_denom;
                    let fraction = fraction.clamp(0.0, 1.0);
                    let percent = (((done_weight + weight * fraction) / total_weight) * 100.0)
                        .round()
                        .clamp(0.0, 99.0) as i32;
                    let group_percent = if seg_count > 1 {
                        (fraction * 100.0).round().clamp(0.0, 99.0) as i32
                    } else {
                        group_percent
                    };
                    progress(MergeProgress {
                        done_groups,
                        total_groups: runnable_total,
                        done_items,
                        total_items,
                        percent,
                        group_index: index + 1,
                        group_percent,
                        speed,
                    });
                },
            );
            match result {
                Ok((dest, retried)) => {
                    if seg_count > 1 {
                        log(
                            format!(
                                "  ✔ 组{} 第 {}/{} 段完成（累计 {:.1}s）→ {}",
                                index + 1,
                                seg_no,
                                seg_count,
                                group_started.elapsed().as_secs_f64(),
                                dest.display()
                            ),
                            1,
                        );
                    }
                    outputs.push((dest, retried));
                    seg_done_weight += seg_weight;
                }
                Err(error) => {
                    failure = Some(if seg_count > 1 {
                        format!("第 {}/{} 段：{error}", seg_no, seg_count)
                    } else {
                        error
                    });
                    break;
                }
            }
        }
        match failure {
            None => {
                summary.merged += 1;
                summary.outputs += outputs.len();
                if seg_count > 1 {
                    summary.split_groups += 1;
                }
                if outputs.iter().any(|(_, retried)| *retried) {
                    summary.retried += 1;
                }
                if included.len() == 1 {
                    summary.singles += 1;
                }
                if seg_count == 1 {
                    if let Some((dest, _)) = outputs.first() {
                        log(
                            format!(
                                "  ✔ 组{} 合并完成（{:.1}s）→ {}",
                                index + 1,
                                group_started.elapsed().as_secs_f64(),
                                dest.display()
                            ),
                            1,
                        );
                    }
                } else {
                    log(
                        format!(
                            "  ✔ 组{} 合并完成（超 1G 分成 {} 段，共 {:.1}s）",
                            index + 1,
                            seg_count,
                            group_started.elapsed().as_secs_f64()
                        ),
                        1,
                    );
                }
                if options.move_sources {
                    log(
                        format!(
                            "  [移动] 组{} 成功，仅移动参与合并的 {} 个源视频。",
                            index + 1,
                            included.len()
                        ),
                        0,
                    );
                }
                let (moved, failed, moved_paths) =
                    move_group_sources(&included, options, log);
                summary.moved += moved;
                summary.move_failed += failed;
                summary.moved_paths.extend(moved_paths);
            }
            Some(error) => {
                summary.failed += 1;
                if !outputs.is_empty() {
                    log(
                        format!(
                            "  ⚠ 组{} 已生成的前 {} 段保留在输出目录；失败组不移动源文件。",
                            index + 1,
                            outputs.len()
                        ),
                        1,
                    );
                }
                log(
                    format!("  ✘ 组{} 合并失败（失败组不移动源文件）：{error}", index + 1),
                    2,
                );
            }
        }
        done_groups += 1;
        done_items += included.len();
        done_weight += weight;
        progress(MergeProgress {
            done_groups,
            total_groups: runnable_total,
            done_items,
            total_items,
            percent: ((done_weight / total_weight) * 100.0)
                .round()
                .clamp(0.0, 100.0) as i32,
            group_index: index + 1,
            group_percent: 100,
            speed: String::new(),
        });
    }

    if summary.merged > 0 && !options.move_sources {
        log(
            format!(
                "合并完成 {} 组；未勾选「移动源视频」，源文件保持原位。",
                summary.merged
            ),
            0,
        );
    }
    if summary.moved > 0 {
        log(
            format!(
                "已移动 {} 个源文件到归档目录（仅来自成功合并的组）。",
                summary.moved
            ),
            0,
        );
    }
    if summary.failed > 0 {
        log(
            format!(
                "有 {} 组失败；失败组和跳过组的源文件均未移动。",
                summary.failed
            ),
            1,
        );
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

    #[test]
    #[ignore]
    fn bench_probe_files() {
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
        let start = Instant::now();
        let (metas, unreadable) = probe_files(&paths, |_, _| {});
        let elapsed = start.elapsed();
        let count = paths.len() as f64;
        for meta in &metas {
            println!(
                "{} | {} | {} | {}fps | {}",
                meta.path
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_default(),
                meta.resolution,
                meta.codec,
                meta.fps,
                meta.audio
            );
        }
        println!(
            "合并页探测 {} 个：{:.0}ms（{:.1}ms/个），失败 {}",
            metas.len(),
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1000.0 / count,
            unreadable
        );
    }

    fn item(name: &str, codec: &str, ext: &str) -> (&'static str, Signature, PlanItem) {
        let sig = Signature {
            codec: codec.into(),
            width: 1920,
            height: 1080,
            pix_fmt: "yuv420p".into(),
            profile: "High".into(),
            level: 41,
            frame_rate: "30/1".into(),
            sar: "1:1".into(),
            field_order: "progressive".into(),
            rotation: 0,
            hdr: false,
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
                codec: "H264".into(),
                resolution: "1920×1080".into(),
                fps: "30".into(),
                audio: "AAC 2ch".into(),
            },
        )
    }

    fn group(items: Vec<PlanItem>, merge: bool) -> PlanGroup {
        let (key, sig, _) = item("a", "h264", "mp4");
        PlanGroup {
            key: key.into(),
            label: signature_label(&sig),
            warnings: Vec::new(),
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
            split_over_gb: false,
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
                split_over_gb: false,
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

    fn file_meta(path: &str, sig: Signature) -> FileMeta {
        FileMeta {
            path: PathBuf::from(path),
            duration: 8.0,
            size: 1024,
            codec: "H264".into(),
            resolution: "1920×1080".into(),
            fps: "30".into(),
            audio: "AAC 2ch".into(),
            signature: sig,
        }
    }

    fn base_options() -> Options {
        Options {
            source: PathBuf::from("D:/x"),
            output: PathBuf::new(),
            recursive: false,
            move_sources: false,
            dry_run: false,
            skip_long: false,
            single_default: true,
            split_over_gb: false,
            bookmarks: false,
            move_dir: None,
        }
    }

    #[test]
    fn merges_across_dates_when_hard_params_match() {
        let (_, sig, _) = item("a", "h264", "flv");
        let metas = vec![
            file_meta(
                "D:/直播/录制-671850-20251114-130938-502-【G-STAR】late.flv",
                sig.clone(),
            ),
            file_meta(
                "D:/直播/录制-671850-20251114-131009-355-【G-STAR】late.flv",
                sig.clone(),
            ),
            file_meta(
                "D:/直播/录制-671850-20251115-160309-791-【G-STAR】NO PLAN.flv",
                sig.clone(),
            ),
            file_meta(
                "D:/直播/录制-671850-20251115-160310-001-【G-STAR】NO PLAN.flv",
                sig.clone(),
            ),
            file_meta(
                "D:/直播/录制-671850-20251116-090000-001-【G-STAR】late.flv",
                sig,
            ),
        ];
        let options = base_options();
        let mut lines = Vec::new();
        let plan = plan_probed(
            &options,
            &metas,
            0,
            &HashMap::new(),
            None,
            &mut |message, _| lines.push(message),
        )
        .unwrap();
        // 文件名里的日期 / 标题完全不同，但硬参数一致，应归为同一组。
        assert_eq!(plan.groups.len(), 1, "lines: {lines:?}");
        assert_eq!(plan.groups[0].items.len(), 5);
    }

    #[test]
    fn splits_when_hard_compatibility_differs() {
        let (_, sig, _) = item("a", "h264", "mp4");
        let mut hdr = sig.clone();
        hdr.hdr = true;
        let mut interlaced = sig.clone();
        interlaced.field_order = "tt".into();
        let metas = vec![
            file_meta("D:/直播/2025-11-14/录制-1-20251114-130938-502-A.mp4", sig.clone()),
            file_meta("D:/直播/2025-11-14/录制-1-20251114-130939-001-A.mp4", hdr),
            file_meta(
                "D:/直播/2025-11-14/录制-1-20251114-130940-001-A.mp4",
                interlaced,
            ),
        ];
        let plan = plan_probed(
            &base_options(),
            &metas,
            0,
            &HashMap::new(),
            None,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(plan.groups.len(), 3);
    }

    #[test]
    fn mp4_and_mov_share_container_family_without_mixed_warning() {
        let (_, _, mut a) = item("a", "h264", "mp4");
        let (_, _, mut b) = item("b", "h264", "mov");
        a.path = PathBuf::from("D:/直播/录制-1-20251114-130938-502-A.mp4");
        b.path = PathBuf::from("D:/直播/录制-1-20251114-130939-001-A.mov");
        assert!(group_warnings(&[a, b]).is_empty());
    }

    #[test]
    fn output_file_path_is_normalized_to_parent_directory() {
        assert_eq!(normalize_output(Path::new("")), None);
        assert_eq!(
            normalize_output(Path::new("D:/直播/new.flv")),
            Some(PathBuf::from("D:/直播"))
        );
        assert_eq!(
            normalize_output(Path::new("D:/直播/output")),
            Some(PathBuf::from("D:/直播/output"))
        );
    }

    #[test]
    fn failed_group_does_not_move_sources() {
        let Some((_ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-merge-fail-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        let source = dir.join("bad.mp4");
        fs::write(&source, b"not a video").unwrap();
        let (_, sig, mut item) = item("bad", "h264", "mp4");
        item.path = source.clone();
        item.include = true;
        let group = PlanGroup {
            key: "bad".into(),
            label: signature_label(&sig),
            warnings: Vec::new(),
            merge: true,
            items: vec![item],
            sig,
        };
        let plan = Plan {
            groups: vec![group],
            ..Plan::default()
        };
        let options = Options {
            source: source.clone(),
            output: dir.join("out"),
            move_sources: true,
            ..base_options()
        };
        let mut lines = Vec::new();
        let summary = execute(&plan, &options, &mut |message, _| lines.push(message)).unwrap();
        assert_eq!(summary.failed, 1, "lines: {lines:?}");
        assert_eq!(summary.moved, 0, "lines: {lines:?}");
        assert!(source.is_file(), "失败组的源视频不应被移动");
        let _ = fs::remove_dir_all(dir);
    }

    fn sized_item(name: &str, size: u64) -> PlanItem {
        let (_, _, mut item) = item(name, "h264", "mp4");
        item.path = PathBuf::from(format!("D:/x/{name}.mp4"));
        item.size = size;
        item
    }

    #[test]
    fn split_segments_starts_new_segment_at_overflowing_item() {
        // 5 × 30，上限 100：前 3 个累计 90；第 4 个会让累计变 120，于是第 4 个起为第二段。
        let items: Vec<PlanItem> = (0..5)
            .map(|i| sized_item(&format!("f{i}"), 30))
            .collect();
        let refs: Vec<&PlanItem> = items.iter().collect();
        let segments = split_segments(&refs, 100);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].len(), 3);
        assert_eq!(segments[1].len(), 2);
        assert_eq!(segments[1][0].path, PathBuf::from("D:/x/f3.mp4"));

        // 正好等于上限不切段
        let exact: Vec<PlanItem> = vec![sized_item("a", 50), sized_item("b", 50)];
        let refs: Vec<&PlanItem> = exact.iter().collect();
        assert_eq!(split_segments(&refs, 100).len(), 1);

        // 单个片段自身超过上限时单独成段，不与后面的小片段拼在一起
        let big: Vec<PlanItem> = vec![
            sized_item("big", 250),
            sized_item("c", 10),
            sized_item("d", 10),
        ];
        let refs: Vec<&PlanItem> = big.iter().collect();
        let segments = split_segments(&refs, 100);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].len(), 1);
        assert_eq!(segments[0][0].path, PathBuf::from("D:/x/big.mp4"));
        assert_eq!(segments[1].len(), 2);

        // 大小全为 0 时不切段
        let zeros: Vec<PlanItem> = vec![sized_item("z1", 0), sized_item("z2", 0)];
        let refs: Vec<&PlanItem> = zeros.iter().collect();
        assert_eq!(split_segments(&refs, 100).len(), 1);
    }

    #[test]
    fn splits_group_over_limit_into_multiple_outputs() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "ft-merge-split-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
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
            move_sources: true,
            dry_run: false,
            skip_long: false,
            single_default: true,
            split_over_gb: true,
            bookmarks: false,
            move_dir: None,
        };
        let mut lines = Vec::new();
        let plan = plan(&options, &HashMap::new(), None, &mut |message, _| lines.push(message))
            .unwrap();
        assert_eq!(plan.groups.len(), 1, "lines: {lines:?}");
        let included = plan.groups[0].included();
        assert_eq!(included.len(), 3);
        // 上限设为前两个片段之和：a、b 同属第一段，c 会超出，从 c 开始第二段。
        let limit = included[0].size + included[1].size;
        let stop = std::sync::atomic::AtomicBool::new(false);
        let summary = execute_inner(
            &plan,
            &options,
            &mut |message, _| lines.push(message),
            &mut |_| {},
            &stop,
            limit,
        )
        .unwrap();
        assert_eq!(summary.merged, 1, "lines: {lines:?}");
        assert_eq!(summary.split_groups, 1, "lines: {lines:?}");
        assert_eq!(summary.outputs, 2, "lines: {lines:?}");
        assert!(out.join("a_合并.mp4").is_file(), "lines: {lines:?}");
        assert!(out.join("c_合并.mp4").is_file(), "lines: {lines:?}");
        assert!(!out.join("b_合并.mp4").exists(), "lines: {lines:?}");
        // 全部段落都成功后才移动源文件
        assert_eq!(summary.moved, 3, "lines: {lines:?}");
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            assert!(!dir.join(name).exists(), "{name} 应已移动");
        }
        let _ = fs::remove_dir_all(dir);
    }
}
