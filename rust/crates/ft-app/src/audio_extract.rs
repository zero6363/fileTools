//! ⑩ 音轨提取：`ffmpeg -c:a copy` 原样抽出第一条音轨，不转码。
//!
//! 与 Python 版一致的关键点：
//! - 「跳过已有外置音轨」默认开启：输出位置已存在同名音频（任意音频扩展名）→ 跳过，判定放在 ffprobe 之前；
//!   关闭时重新提取并覆盖旧音频（同一批内仍避免互相覆盖）；
//! - 按音轨编码选容器：aac/alac → m4a、mp3、flac、opus → opus、vorbis → ogg，其余 mka；
//! - 先写 `~ae_<hex>.part` 再改名，绝不直写正式名；
//! - 临时文件必须显式 `-f <muxer>`（`.part` 推不出格式）；
//! - 支持按「常用提取目录」批量提取：每个目录独立设置递归 / 保持目录 / 跳过已有，不存在的路径自动跳过；
//! - 单次提取与常用目录均可开启「移动到tts」：先把视频与 wav 移入各自所在文件夹的 tts/（不存在则创建），
//!   再对移入 tts/ 的视频提取音频；同名不覆盖，视频被占用则忽略，不记失败。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ffmpeg;
use crate::fsops;

const AUDIO_EXTS: &[&str] = &[
    ".m4a", ".mp3", ".flac", ".opus", ".ogg", ".mka", ".aac", ".wav", ".wma", ".ac3", ".eac3",
    ".dts", ".mp2", ".ape",
];

#[derive(Clone, Debug)]
pub struct Options {
    pub source: PathBuf,
    pub dest: PathBuf,
    /// 视频后缀，空格/逗号分隔
    pub exts: String,
    /// auto / mka
    pub container: String,
    pub recursive: bool,
    pub keep_structure: bool,
    /// 输出目录留空时，直接输出到每个视频所在目录。
    pub per_video_dir: bool,
    /// 并发线程数（1–16）
    pub threads: usize,
    /// 输出位置已有同名音频时跳过；false = 重新提取并覆盖旧音频。
    pub skip_existing: bool,
    /// 先把视频与 wav 移入各自所在文件夹的 tts/，再提取音频。
    pub move_to_tts: bool,
}

/// 常用提取目录里的一个目录任务：开关独立于其他目录。
#[derive(Clone, Debug)]
pub struct BatchTask {
    pub source: PathBuf,
    pub recursive: bool,
    pub keep_structure: bool,
    pub skip_existing: bool,
    /// 先把视频与 wav 移入各自所在文件夹的 tts/，再提取音频。
    pub move_to_tts: bool,
}

/// 批量提取（一键提取 / 预约提取）共用参数 + 逐目录任务。
#[derive(Clone, Debug)]
pub struct BatchOptions {
    pub dest: PathBuf,
    pub exts: String,
    pub container: String,
    /// 输出目录留空时，每个视频输出到各自所在目录。
    pub per_video_dir: bool,
    pub threads: usize,
    pub tasks: Vec<BatchTask>,
}

#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub ok: usize,
    pub skip: usize,
    pub noaudio: usize,
    pub fail: usize,
    /// 「移动到tts」已移动的文件数（视频 + wav）
    pub moved: usize,
    /// 「移动到tts」因目标已存在（不覆盖）或文件被占用而忽略的次数
    pub move_ignored: usize,
}

#[derive(Debug, Default, Clone)]
pub struct BatchSummary {
    pub summary: Summary,
    /// 路径存在且已扫描的目录数（含未找到视频的目录）
    pub ran_dirs: usize,
    /// 路径不存在 / 不是目录而自动跳过的目录数
    pub skipped_dirs: usize,
}

fn normalize_exts(text: &str) -> HashSet<String> {
    text.replace(['，', '、', '；', ',', ';'], " ")
        .split_whitespace()
        .map(|item| {
            let item = item.trim_start_matches('*').trim_start_matches('.');
            item.to_lowercase()
        })
        .filter(|item| !item.is_empty())
        .collect()
}

fn choose_ext(codec: &str, container: &str) -> &'static str {
    if container.eq_ignore_ascii_case("mka") {
        return ".mka";
    }
    match codec {
        "aac" | "alac" => ".m4a",
        "mp3" => ".mp3",
        "flac" => ".flac",
        "opus" => ".opus",
        "vorbis" => ".ogg",
        _ => ".mka",
    }
}

fn muxer_for(ext: &str) -> &'static str {
    match ext {
        ".m4a" => "ipod",
        ".mp3" => "mp3",
        ".flac" => "flac",
        ".opus" => "opus",
        ".ogg" => "ogg",
        _ => "matroska",
    }
}

/// 收集 (文件, 相对子目录) 并按自然顺序排序。
/// `skip_dir`：不进入名称等于该值的子目录（用于避免把 tts/ 内的文件再移进 tts/tts/）。
fn scan(
    root: &Path,
    exts: &HashSet<String>,
    recursive: bool,
    skip_dir: Option<&str>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut found: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut stack = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((dir, rel)) = stack.pop() {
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
                if recursive {
                    let skip = skip_dir.is_some_and(|name| {
                        entry.file_name().to_string_lossy().eq_ignore_ascii_case(name)
                    });
                    if !skip {
                        stack.push((path, rel.join(entry.file_name())));
                    }
                }
            } else if metadata.is_file() {
                let ext = path
                    .extension()
                    .map(|value| value.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if exts.contains(&ext) {
                    found.push((path, rel.clone()));
                }
            }
        }
    }
    found.sort_by(|a, b| {
        let left = a.1.join(a.0.file_name().unwrap_or_default());
        let right = b.1.join(b.0.file_name().unwrap_or_default());
        fsops::natural_cmp(&left.to_string_lossy(), &right.to_string_lossy())
    });
    found
}

struct NameCache {
    data: HashMap<PathBuf, HashSet<String>>,
    /// 本批次里已经产出的 (输出目录, 主名)，避免同批多个视频写同一个正式名互相覆盖。
    created: HashSet<(PathBuf, String)>,
}

impl NameCache {
    fn new() -> Self {
        Self {
            data: HashMap::new(),
            created: HashSet::new(),
        }
    }

    fn has_any(&mut self, folder: &Path, base: &str) -> bool {
        let names = self
            .data
            .entry(folder.to_path_buf())
            .or_insert_with(|| {
                fs::read_dir(folder)
                    .map(|entries| {
                        entries
                            .flatten()
                            .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
                            .collect()
                    })
                    .unwrap_or_default()
            });
        let low = base.to_lowercase();
        AUDIO_EXTS.iter().any(|ext| names.contains(&format!("{low}{ext}")))
    }

    fn should_skip(&mut self, folder: &Path, base: &str, skip_existing: bool) -> bool {
        let key = (folder.to_path_buf(), base.to_lowercase());
        if self.created.contains(&key) {
            return true;
        }
        if skip_existing {
            return self.has_any(folder, base);
        }
        false
    }

    fn add(&mut self, folder: &Path, name: &str, base: &str) {
        self.data
            .entry(folder.to_path_buf())
            .or_default()
            .insert(name.to_lowercase());
        self.created
            .insert((folder.to_path_buf(), base.to_lowercase()));
    }
}

fn sweep_parts(folder: &Path, seen: &mut HashSet<PathBuf>) {
    if !seen.insert(folder.to_path_buf()) {
        return;
    }
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("~ae_") || !name.ends_with(".part") {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| now.duration_since(time).ok())
            .map(|age| age.as_secs() > 3600)
            .unwrap_or(false);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn temp_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("~ae_{:x}{:x}.part", nanos as u64, seq)
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn extract_one(
    ffmpeg_path: &Path,
    probe: Option<&Path>,
    src: &Path,
    folder: &Path,
    container: &str,
    skip_existing: bool,
    cache: &mut NameCache,
    swept: &mut HashSet<PathBuf>,
) -> (Result<String, String>, &'static str) {
    let name = src
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let base = src
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "audio".to_string());

    if cache.should_skip(folder, &base, skip_existing) {
        return (Ok(name), "skip");
    }

    let tracks = probe.and_then(|probe| ffmpeg::probe_audio_tracks(probe, src));
    if let Some(list) = &tracks {
        if list.is_empty() {
            return (Ok(name), "noaudio");
        }
    }
    let codec = tracks
        .as_ref()
        .and_then(|list| list.first())
        .map(|(codec, _)| codec.clone())
        .unwrap_or_default();
    let ext = choose_ext(&codec, container);
    if let Err(error) = fs::create_dir_all(folder) {
        return (Err(format!("建不了输出目录 {}：{error}", folder.display())), "fail");
    }
    sweep_parts(folder, swept);

    let dest = folder.join(format!("{base}{ext}"));
    let temp = folder.join(temp_name());
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        src.to_string_lossy().to_string(),
        "-map".into(),
        "0:a:0?".into(),
        "-c:a".into(),
        "copy".into(),
        "-map_metadata".into(),
        "0".into(),
        "-f".into(),
        muxer_for(ext).into(),
        temp.to_string_lossy().to_string(),
    ];
    let (code, text) = match ffmpeg::run(ffmpeg_path, &args) {
        Ok(result) => result,
        Err(error) => return (Err(error), "fail"),
    };
    let produced = temp
        .metadata()
        .map(|meta| meta.len() > 0)
        .unwrap_or(false);
    if code == 0 && !produced {
        let _ = fs::remove_file(&temp);
        return (Ok(name), "noaudio");
    }
    if code == 0 {
        match fs::rename(&temp, &dest) {
            Ok(()) => {
                cache.add(folder, &format!("{base}{ext}"), &base);
                let size = dest
                    .metadata()
                    .map(|meta| meta.len() as f64 / 1_048_576.0)
                    .unwrap_or(0.0);
                let size_text = if size >= 0.1 {
                    format!("{size:.1} MB")
                } else {
                    format!("{:.0} KB", size * 1024.0)
                };
                let extra = tracks
                    .as_ref()
                    .filter(|list| list.len() > 1)
                    .map(|list| format!("（另有 {} 条音轨未取）", list.len() - 1))
                    .unwrap_or_default();
                return (
                    Ok(format!(
                        "{name} → {}{size_text}{extra}",
                        dest.file_name().unwrap_or_default().to_string_lossy()
                    )),
                    "ok",
                );
            }
            Err(error) => {
                let _ = fs::remove_file(&temp);
                if skip_existing && fsops::path_exists(&dest) {
                    return (Ok(name), "skip");
                }
                return (Err(format!("改名失败 {name}：{error}")), "fail");
            }
        }
    }
    let _ = fs::remove_file(&temp);
    if text.contains("does not contain any stream") || text.contains("Output file is empty") {
        return (Ok(name), "noaudio");
    }
    let detail = text
        .lines()
        .last()
        .map(|line| line.trim().to_string())
        .unwrap_or_else(|| format!("返回码 {code}"));
    (Err(format!("{name}：{}", truncate(&detail, 300))), "fail")
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

struct Job {
    src: PathBuf,
    folder: PathBuf,
    container: String,
    skip_existing: bool,
}

/// 执行已经展开好的文件任务列表；单目录提取与多目录批量提取共用。
fn execute_jobs(
    jobs: Vec<Job>,
    threads: usize,
    ffmpeg_path: &Path,
    probe: Option<&Path>,
    log: &mut (impl FnMut(String, u8) + Send),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Summary {
    if jobs.is_empty() {
        return Summary::default();
    }
    let summary = Arc::new(Mutex::new(Summary::default()));
    let log = Arc::new(Mutex::new(log));
    let next = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let total = jobs.len();
    let threads = threads.clamp(1, 16).min(total.max(1));
    let jobs = Arc::new(jobs);

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let jobs = Arc::clone(&jobs);
            let summary = Arc::clone(&summary);
            let log = Arc::clone(&log);
            let next = Arc::clone(&next);
            let done = Arc::clone(&done);
            scope.spawn(move || {
                let mut cache = NameCache::new();
                let mut swept = HashSet::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let (result, kind) = extract_one(
                        ffmpeg_path,
                        probe,
                        &job.src,
                        &job.folder,
                        &job.container,
                        job.skip_existing,
                        &mut cache,
                        &mut swept,
                    );
                    let mut stats = summary.lock().unwrap();
                    let mut emit = log.lock().unwrap();
                    match kind {
                        "ok" => stats.ok += 1,
                        "skip" => stats.skip += 1,
                        "noaudio" => stats.noaudio += 1,
                        _ => stats.fail += 1,
                    }
                    match result {
                        Ok(message) => {
                            let prefix = match kind {
                                "skip" => "跳过·已存在　",
                                "noaudio" => "跳过·无音轨　",
                                _ => "✔ ",
                            };
                            (*emit)(format!("{prefix}{message}"), 0);
                        }
                        Err(message) => (*emit)(format!("✘ {message}"), 2),
                    }
                    drop(emit);
                    drop(stats);
                    let completed = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress(completed, total);
                }
            });
        }
    });

    let summary = summary.lock().unwrap().clone();
    summary
}

const TTS_DIR: &str = "tts";

/// Windows 上文件被其它进程占用时的常见错误码：
/// 5 = ACCESS_DENIED，32 = SHARING_VIOLATION，33 = LOCK_VIOLATION。
fn is_file_locked(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// 跨卷改名错误码：Windows 17 = ERROR_NOT_SAME_DEVICE，Unix 18 = EXDEV。
fn is_cross_device(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(17 | 18))
}

/// 把单个文件移入目标目录，绝不覆盖同名文件。
/// Ok(true) = 已移动；Ok(false) = 目标已存在；Err = 移动失败（含文件被占用）。
fn move_no_overwrite(src: &Path, dst: &Path) -> Result<bool, std::io::Error> {
    if fs::symlink_metadata(dst).is_ok() {
        return Ok(false);
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dst) {
        Ok(()) => return Ok(true),
        Err(error) => {
            if fs::symlink_metadata(dst).is_ok() {
                return Ok(false);
            }
            if !is_cross_device(&error) {
                return Err(error);
            }
        }
    }
    // 跨卷：先复制到 .part，校验字节数后改名，最后删除源文件。
    let part = dst.with_file_name(temp_name());
    let src_len = fs::metadata(src).map(|meta| meta.len())?;
    let copied = match fs::copy(src, &part) {
        Ok(size) => size,
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
    };
    if copied != src_len {
        let _ = fs::remove_file(&part);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "复制后大小不一致",
        ));
    }
    if fs::rename(&part, dst).is_err() {
        let _ = fs::remove_file(&part);
        return Ok(false);
    }
    fs::remove_file(src)?;
    Ok(true)
}

/// 开启「移动到tts」的目录：先把视频与 wav 移入各自所在文件夹的 tts/，
/// 再返回移入 tts/ 的视频提取任务。目标已存在或文件被占用时忽略，不覆盖、不记失败。
fn prepare_tts_moves(
    files: Vec<(PathBuf, PathBuf)>,
    container: &str,
    log: &mut (impl FnMut(String, u8) + Send),
    moved: &mut usize,
    move_ignored: &mut usize,
) -> Vec<Job> {
    let mut jobs = Vec::new();
    for (src, _rel) in files {
        let name = src
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = src
            .extension()
            .map(|value| value.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let Some(parent) = src.parent() else {
            continue;
        };
        let tts_dir = parent.join(TTS_DIR);
        let dst = tts_dir.join(&name);
        match move_no_overwrite(&src, &dst) {
            Ok(true) => {
                *moved += 1;
                log(format!("→ 移动到 tts：{name}"), 0);
                // wav 只需归档，不重复提取音轨；视频移入 tts 后在 tts 内提取音频。
                if ext != "wav" {
                    jobs.push(Job {
                        src: dst,
                        folder: tts_dir,
                        container: container.to_string(),
                        skip_existing: true,
                    });
                }
            }
            Ok(false) => {
                *move_ignored += 1;
                log(format!("跳过·tts 已有同名文件，不覆盖：{name}"), 0);
            }
            Err(error) if is_file_locked(&error) => {
                *move_ignored += 1;
                log(format!("忽略·文件被占用：{name}"), 0);
            }
            Err(error) => {
                *move_ignored += 1;
                log(
                    format!(
                        "⚠ 忽略·移动到 tts 失败：{name}：{}",
                        truncate(&error.to_string(), 200)
                    ),
                    2,
                );
            }
        }
    }
    jobs
}

pub fn run(
    options: Options,
    log: &mut (impl FnMut(String, u8) + Send),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Summary, String> {
    if !options.source.is_dir() {
        return Err(format!("源目录不存在：{}", options.source.display()));
    }
    let exts = normalize_exts(&options.exts);
    if exts.is_empty() {
        return Err("视频格式为空，请至少填写一种。".into());
    }
    let (ffmpeg_path, probe) = ffmpeg::locate().ok_or(
        "未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录（或 bin\\ffmpeg 子目录）。",
    )?;
    if probe.is_none() {
        log("警告：未找到 ffprobe，将跳过「无音轨」预判，直接交给 ffmpeg。".into(), 2);
    }
    let scan_exts = if options.move_to_tts {
        let mut combined = exts.clone();
        combined.insert("wav".into());
        combined
    } else {
        exts
    };
    let files = scan(
        &options.source,
        &scan_exts,
        options.recursive,
        options.move_to_tts.then_some(TTS_DIR),
    );
    if files.is_empty() {
        log("未找到匹配的文件。".into(), 0);
        return Ok(Summary::default());
    }

    let mut summary = Summary::default();
    let jobs: Vec<Job> = if options.move_to_tts {
        log(
            format!("移动到tts：扫描到 {} 个视频 / wav 文件", files.len()),
            0,
        );
        prepare_tts_moves(
            files,
            &options.container,
            &mut *log,
            &mut summary.moved,
            &mut summary.move_ignored,
        )
    } else {
        if !options.per_video_dir {
            fs::create_dir_all(&options.dest)
                .map_err(|error| format!("创建输出目录失败：{error}"))?;
        }
        log(format!("共找到 {} 个视频文件，开始提取音轨…", files.len()), 0);
        files
            .into_iter()
            .map(|(src, rel)| {
                let folder = if options.per_video_dir {
                    src.parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| options.dest.clone())
                } else if options.keep_structure && !rel.as_os_str().is_empty() {
                    options.dest.join(rel)
                } else {
                    options.dest.clone()
                };
                Job {
                    src,
                    folder,
                    container: options.container.clone(),
                    skip_existing: options.skip_existing,
                }
            })
            .collect()
    };
    if jobs.is_empty() {
        log("没有可提取音频的视频文件。".into(), 0);
        return Ok(summary);
    }
    let part = execute_jobs(
        jobs,
        options.threads,
        &ffmpeg_path,
        probe.as_deref(),
        log,
        progress,
    );
    summary.ok += part.ok;
    summary.skip += part.skip;
    summary.noaudio += part.noaudio;
    summary.fail += part.fail;
    Ok(summary)
}

/// 按常用提取目录批量提取：每个目录单独应用递归 / 保持目录 / 跳过已有设置，
/// 路径不存在或不是目录时记录警告并继续处理其余目录。
pub fn run_batch(
    batch: BatchOptions,
    log: &mut (impl FnMut(String, u8) + Send),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BatchSummary, String> {
    let exts = normalize_exts(&batch.exts);
    if exts.is_empty() {
        return Err("视频格式为空，请至少填写一种。".into());
    }
    // 「移动到tts」的目录输出到各自 tts/，不依赖全局输出目录。
    let needs_dest = batch.tasks.iter().any(|task| !task.move_to_tts);
    if !batch.per_video_dir && needs_dest && batch.dest.as_os_str().is_empty() {
        return Err("输出目录为空。".into());
    }
    let (ffmpeg_path, probe) = ffmpeg::locate().ok_or(
        "未找到 ffmpeg。把 ffmpeg.exe 和 ffprobe.exe 放进程序目录（或 bin\\ffmpeg 子目录）。",
    )?;
    if probe.is_none() {
        log("警告：未找到 ffprobe，将跳过「无音轨」预判，直接交给 ffmpeg。".into(), 2);
    }

    let mut jobs: Vec<Job> = Vec::new();
    let mut ran_dirs = 0usize;
    let mut skipped_dirs = 0usize;
    let mut summary = Summary::default();
    let mut has_plain_jobs = false;
    for task in &batch.tasks {
        if !task.source.is_dir() {
            skipped_dirs += 1;
            log(
                format!("⚠ 跳过目录（不存在或不是目录）：{}", task.source.display()),
                2,
            );
            continue;
        }
        ran_dirs += 1;
        log(format!("【目录】{}", task.source.display()), 0);
        let scan_exts = if task.move_to_tts {
            let mut combined = exts.clone();
            combined.insert("wav".into());
            combined
        } else {
            exts.clone()
        };
        let files = scan(
            &task.source,
            &scan_exts,
            task.recursive,
            task.move_to_tts.then_some(TTS_DIR),
        );
        if files.is_empty() {
            log("  未找到匹配的文件。".into(), 0);
            continue;
        }
        if task.move_to_tts {
            log(
                format!("  移动到tts：扫描到 {} 个视频 / wav 文件", files.len()),
                0,
            );
            jobs.extend(prepare_tts_moves(
                files,
                &batch.container,
                &mut *log,
                &mut summary.moved,
                &mut summary.move_ignored,
            ));
            continue;
        }
        log(format!("  {} 个视频", files.len()), 0);
        has_plain_jobs = true;
        for (src, rel) in files {
            let folder = if batch.per_video_dir {
                src.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| task.source.clone())
            } else if task.keep_structure && !rel.as_os_str().is_empty() {
                batch.dest.join(rel)
            } else {
                batch.dest.clone()
            };
            jobs.push(Job {
                src,
                folder,
                container: batch.container.clone(),
                skip_existing: task.skip_existing,
            });
        }
    }
    if jobs.is_empty() {
        log("没有可处理的视频文件。".into(), 0);
        return Ok(BatchSummary {
            summary,
            ran_dirs,
            skipped_dirs,
        });
    }
    if !batch.per_video_dir && has_plain_jobs {
        fs::create_dir_all(&batch.dest)
            .map_err(|error| format!("创建输出目录失败：{error}"))?;
    }
    log(
        format!(
            "共 {} 个有效目录、{} 个视频文件，开始提取音轨…",
            ran_dirs,
            jobs.len()
        ),
        0,
    );
    let part = execute_jobs(
        jobs,
        batch.threads,
        &ffmpeg_path,
        probe.as_deref(),
        log,
        progress,
    );
    summary.ok += part.ok;
    summary.skip += part.skip;
    summary.noaudio += part.noaudio;
    summary.fail += part.fail;
    Ok(BatchSummary {
        summary,
        ran_dirs,
        skipped_dirs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options_for(source: PathBuf, dest: PathBuf, skip_existing: bool) -> Options {
        Options {
            source,
            dest,
            exts: "mp4".into(),
            container: "auto".into(),
            recursive: false,
            keep_structure: true,
            per_video_dir: false,
            threads: 1,
            skip_existing,
            move_to_tts: false,
        }
    }

    #[test]
    fn picks_container_by_codec() {
        assert_eq!(choose_ext("aac", "auto"), ".m4a");
        assert_eq!(choose_ext("alac", "auto"), ".m4a");
        assert_eq!(choose_ext("mp3", "auto"), ".mp3");
        assert_eq!(choose_ext("flac", "auto"), ".flac");
        assert_eq!(choose_ext("opus", "auto"), ".opus");
        assert_eq!(choose_ext("vorbis", "auto"), ".ogg");
        assert_eq!(choose_ext("ac3", "auto"), ".mka");
        assert_eq!(choose_ext("aac", "mka"), ".mka");
    }

    #[test]
    fn maps_muxers_explicitly() {
        assert_eq!(muxer_for(".m4a"), "ipod");
        assert_eq!(muxer_for(".mka"), "matroska");
    }

    #[test]
    fn parses_ext_list() {
        let exts = normalize_exts("ts, flv .MP4；mkv");
        assert!(exts.contains("ts"));
        assert!(exts.contains("flv"));
        assert!(exts.contains("mp4"));
        assert!(exts.contains("mkv"));
    }

    #[test]
    fn extracts_audio_with_real_ffmpeg() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = temp_dir("real");
        let sample = dir.join("clip.mp4");
        if !make_clip(&ffmpeg, &sample) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let out = dir.join("out");
        let mut lines = Vec::new();
        let summary = run(
            options_for(dir.clone(), out.clone(), true),
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(summary.ok, 1, "lines: {lines:?}");
        assert!(out.join("clip.m4a").is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn skip_existing_flag_controls_overwrite() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = temp_dir("skip");
        let sample = dir.join("clip.mp4");
        if !make_clip(&ffmpeg, &sample) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let existing = out.join("clip.m4a");
        fs::write(&existing, b"sentinel").unwrap();

        let mut lines = Vec::new();
        let summary = run(
            options_for(dir.clone(), out.clone(), true),
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(summary.skip, 1, "lines: {lines:?}");
        assert_eq!(summary.ok, 0);
        assert_eq!(fs::read(&existing).unwrap(), b"sentinel");

        let summary = run(
            options_for(dir.clone(), out.clone(), false),
            &mut |_, _| {},
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(summary.ok, 1);
        assert_eq!(summary.skip, 0);
        assert_ne!(fs::read(&existing).unwrap(), b"sentinel");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn batch_skips_missing_dirs_and_uses_per_dir_flags() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = temp_dir("batch");
        let root = dir.join("a");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        if !make_clip(&ffmpeg, &root.join("clip.mp4"))
            || !make_clip(&ffmpeg, &sub.join("nested.mp4"))
        {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let out = dir.join("out");
        let missing = dir.join("missing");
        let mut lines = Vec::new();
        let result = run_batch(
            BatchOptions {
                dest: out.clone(),
                exts: "mp4".into(),
                container: "auto".into(),
                per_video_dir: false,
                threads: 1,
                tasks: vec![
                    BatchTask {
                        source: missing,
                        recursive: true,
                        keep_structure: true,
                        skip_existing: true,
                        move_to_tts: false,
                    },
                    BatchTask {
                        source: root.clone(),
                        recursive: false,
                        keep_structure: false,
                        skip_existing: true,
                        move_to_tts: false,
                    },
                ],
            },
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(result.skipped_dirs, 1, "lines: {lines:?}");
        assert_eq!(result.ran_dirs, 1);
        assert_eq!(result.summary.ok, 1, "lines: {lines:?}");
        assert!(out.join("clip.m4a").is_file());
        assert!(!out.join("nested.m4a").exists());

        let out2 = dir.join("out2");
        let result = run_batch(
            BatchOptions {
                dest: out2.clone(),
                exts: "mp4".into(),
                container: "auto".into(),
                per_video_dir: false,
                threads: 1,
                tasks: vec![BatchTask {
                    source: root.clone(),
                    recursive: true,
                    keep_structure: true,
                    skip_existing: true,
                    move_to_tts: false,
                }],
            },
            &mut |_, _| {},
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(result.summary.ok, 2);
        assert!(out2.join("clip.m4a").is_file());
        assert!(out2.join("sub").join("nested.m4a").is_file());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tts_move_then_extract_and_no_overwrite() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = temp_dir("tts");
        let root = dir.join("root");
        let sub = root.join("sub");
        let tts = root.join("tts");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&tts).unwrap();
        assert!(make_clip(&ffmpeg, &root.join("clip.mp4")));
        assert!(make_clip(&ffmpeg, &sub.join("nested.mp4")));
        fs::write(root.join("voice.wav"), b"RIFF-test").unwrap();
        // tts 中已有同名视频：不得覆盖，源文件也不得被删。
        fs::write(tts.join("clip.mp4"), b"sentinel").unwrap();

        let mut lines = Vec::new();
        let result = run_batch(
            BatchOptions {
                dest: dir.join("out"),
                exts: "mp4".into(),
                container: "auto".into(),
                per_video_dir: false,
                threads: 1,
                tasks: vec![BatchTask {
                    source: root.clone(),
                    recursive: true,
                    keep_structure: false,
                    skip_existing: false,
                    move_to_tts: true,
                }],
            },
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();

        assert_eq!(result.summary.moved, 2, "lines: {lines:?}");
        assert_eq!(result.summary.move_ignored, 1, "lines: {lines:?}");
        assert_eq!(result.summary.ok, 1, "lines: {lines:?}");
        assert_eq!(fs::read(tts.join("clip.mp4")).unwrap(), b"sentinel");
        assert!(root.join("clip.mp4").is_file());
        assert!(!root.join("voice.wav").exists());
        assert_eq!(fs::read(tts.join("voice.wav")).unwrap(), b"RIFF-test");
        assert!(sub.join("tts").join("nested.mp4").is_file());
        assert!(!sub.join("nested.mp4").exists());
        assert!(sub.join("tts").join("nested.m4a").is_file());
        assert!(!tts.join("tts").exists());
        // 全局输出目录不参与「移动到tts」。
        assert!(!dir.join("out").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn single_run_tts_moves_video_and_wav_then_extracts() {
        let Some((ffmpeg, probe)) = ffmpeg::locate() else {
            return;
        };
        if probe.is_none() {
            return;
        }
        let dir = temp_dir("single-tts");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        assert!(make_clip(&ffmpeg, &dir.join("clip.mp4")));
        assert!(make_clip(&ffmpeg, &sub.join("nested.mp4")));
        fs::write(dir.join("voice.wav"), b"RIFF-test").unwrap();

        let mut opts = options_for(dir.clone(), dir.join("out"), false);
        opts.recursive = true;
        opts.move_to_tts = true;
        let mut lines = Vec::new();
        let summary = run(
            opts.clone(),
            &mut |message, _| lines.push(message),
            &|_, _| {},
        )
        .unwrap();
        assert_eq!(summary.moved, 3, "lines: {lines:?}");
        assert_eq!(summary.ok, 2, "lines: {lines:?}");
        assert_eq!(summary.fail, 0, "lines: {lines:?}");
        assert!(dir.join("tts").join("clip.mp4").is_file());
        assert!(dir.join("tts").join("clip.m4a").is_file());
        assert_eq!(fs::read(dir.join("tts").join("voice.wav")).unwrap(), b"RIFF-test");
        assert!(!dir.join("voice.wav").exists());
        assert!(sub.join("tts").join("nested.mp4").is_file());
        assert!(sub.join("tts").join("nested.m4a").is_file());
        assert!(!dir.join("out").exists());
        assert!(!dir.join("tts").join("tts").exists());

        // 关闭了「跳过已有」也不覆盖 tts 内已提取的音频；重复运行不会产生 tts/tts。
        let audio = dir.join("tts").join("clip.m4a");
        fs::write(&audio, b"sentinel").unwrap();
        assert!(make_clip(&ffmpeg, &dir.join("clip2.mp4")));
        let summary = run(opts, &mut |_, _| {}, &|_, _| {}).unwrap();
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.ok, 1);
        assert_eq!(fs::read(&audio).unwrap(), b"sentinel");
        assert!(dir.join("tts").join("clip2.m4a").is_file());
        assert!(!dir.join("tts").join("tts").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tts_move_is_idempotent_and_does_not_overwrite() {
        let dir = temp_dir("tts-idem");
        let tts = dir.join("tts");
        fs::create_dir_all(&tts).unwrap();
        fs::write(tts.join("voice.wav"), b"RIFF").unwrap();
        fs::write(dir.join("voice.wav"), b"NEW").unwrap();
        fs::write(dir.join("clip.mp4"), b"VIDEO").unwrap();
        // wav 大小写扩展名也要识别
        fs::write(dir.join("other.WAV"), b"WAV2").unwrap();

        let mut exts = normalize_exts("mp4");
        exts.insert("wav".into());
        let files = scan(&dir, &exts, true, Some(TTS_DIR));
        let mut lines = Vec::new();
        let mut moved = 0usize;
        let mut ignored = 0usize;
        let jobs = prepare_tts_moves(
            files,
            "auto",
            &mut |message, _| lines.push(message),
            &mut moved,
            &mut ignored,
        );
        assert_eq!(moved, 2, "lines: {lines:?}");
        assert_eq!(ignored, 1, "lines: {lines:?}");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].src, tts.join("clip.mp4"));
        assert_eq!(jobs[0].folder, tts);
        assert!(jobs[0].skip_existing);
        assert_eq!(fs::read(tts.join("voice.wav")).unwrap(), b"RIFF");
        assert_eq!(fs::read(dir.join("voice.wav")).unwrap(), b"NEW");
        assert_eq!(fs::read(tts.join("clip.mp4")).unwrap(), b"VIDEO");
        assert!(!dir.join("clip.mp4").exists());
        assert_eq!(fs::read(tts.join("other.WAV")).unwrap(), b"WAV2");
        assert!(!tts.join("tts").exists());

        // 再跑一遍：tts 内文件不再重复搬移，不会产生 tts/tts
        let files = scan(&dir, &exts, true, Some(TTS_DIR));
        let mut moved2 = 0usize;
        let mut ignored2 = 0usize;
        prepare_tts_moves(
            files,
            "auto",
            &mut |_, _| {},
            &mut moved2,
            &mut ignored2,
        );
        assert_eq!(moved2, 0);
        assert_eq!(ignored2, 1);
        assert!(!tts.join("tts").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn recognizes_locked_file_errors() {
        assert!(is_file_locked(&std::io::Error::from_raw_os_error(32)));
        assert!(is_file_locked(&std::io::Error::from_raw_os_error(5)));
        assert!(!is_file_locked(&std::io::Error::from_raw_os_error(2)));
    }

    #[cfg(windows)]
    #[test]
    fn tts_move_ignores_locked_video() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir("tts-lock");
        let locked = dir.join("locked.mp4");
        let free = dir.join("free.mp4");
        fs::write(&locked, b"VIDEO").unwrap();
        fs::write(&free, b"FREE").unwrap();
        // 独占打开模拟「视频被占用」
        let handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        let mut exts = HashSet::new();
        exts.insert("mp4".into());
        let files = scan(&dir, &exts, false, Some(TTS_DIR));
        let mut lines = Vec::new();
        let mut moved = 0usize;
        let mut ignored = 0usize;
        let jobs = prepare_tts_moves(
            files,
            "auto",
            &mut |message, _| lines.push(message),
            &mut moved,
            &mut ignored,
        );
        drop(handle);

        assert_eq!(moved, 1, "lines: {lines:?}");
        assert_eq!(ignored, 1, "lines: {lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("忽略·文件被占用")),
            "lines: {lines:?}"
        );
        assert!(dir.join("tts").join("free.mp4").is_file());
        assert!(locked.is_file());
        assert!(!dir.join("tts").join("locked.mp4").exists());
        assert_eq!(jobs.len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    fn make_clip(ffmpeg: &Path, target: &Path) -> bool {
        let args: Vec<String> = [
            "-hide_banner",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "0.6",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-shortest",
        ]
        .iter()
        .map(|item| item.to_string())
        .chain([target.to_string_lossy().to_string()])
        .collect();
        matches!(ffmpeg::run(ffmpeg, &args), Ok((0, _)))
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ft-audio-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}